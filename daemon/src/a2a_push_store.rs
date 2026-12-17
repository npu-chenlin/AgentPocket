//! A2A 推送通知配置持久化存储：JSON 快照 + 原子写，实现官方 `a2a_server::PushConfigStore`。

use a2a::*;
use a2a_server::PushConfigStore;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;

/// 每个任务最多登记的推送配置数（与官方 InMemoryPushConfigStore 一致）。
const MAX_PUSH_CONFIGS_PER_TASK: usize = 50;

/// 持久化 A2A PushConfigStore。`path` 为 None 时纯内存（测试用）。
#[derive(Clone)]
pub struct A2aPushStore {
    path: Option<PathBuf>,
    /// task_id -> (config_id -> 配置)
    configs: Arc<RwLock<BTreeMap<String, BTreeMap<String, TaskPushNotificationConfig>>>>,
}

impl A2aPushStore {
    /// 打开（或创建）持久化存储；快照文件损坏时报错而不是静默丢配置。
    pub fn open(path: &Path) -> Result<Self, A2AError> {
        let configs = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| A2AError::internal(format!("parse {}: {e}", path.display())))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(A2AError::internal(format!("read {}: {e}", path.display()))),
        };
        Ok(Self {
            path: Some(path.to_path_buf()),
            configs: Arc::new(RwLock::new(configs)),
        })
    }

    /// 纯内存存储，不落盘（测试用）。
    #[allow(dead_code)]
    pub fn memory() -> Self {
        Self {
            path: None,
            configs: Arc::new(RwLock::new(BTreeMap::new())),
        }
    }

    /// 调用方须持有 configs 写锁：变更与落盘在同一把锁内串行。
    fn persist_locked(
        &self,
        configs: &BTreeMap<String, BTreeMap<String, TaskPushNotificationConfig>>,
    ) -> Result<(), A2AError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let bytes = serde_json::to_vec_pretty(configs)
            .map_err(|e| A2AError::internal(format!("serialize a2a push store: {e}")))?;
        agentpocket_core::config::atomic_write(path, &bytes)
            .map_err(|e| A2AError::internal(format!("persist {}: {e}", path.display())))
    }
}

#[async_trait::async_trait]
impl PushConfigStore for A2aPushStore {
    async fn save(
        &self,
        mut config: TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        if config.task_id.is_empty() {
            return Err(A2AError::invalid_params("push config task_id cannot be empty"));
        }
        if config.url.is_empty() {
            return Err(A2AError::invalid_params("push config URL cannot be empty"));
        }
        if config.id.is_none() {
            config.id = Some(uuid::Uuid::now_v7().to_string());
        }

        let mut configs = self.configs.write().await;
        let task_configs = configs.entry(config.task_id.clone()).or_default();
        let config_id = config.id.clone().unwrap();
        // 上限只挡新增不同 ID；按 ID 替换已有配置在达到上限时仍然允许。
        if !task_configs.contains_key(&config_id) && task_configs.len() >= MAX_PUSH_CONFIGS_PER_TASK
        {
            return Err(A2AError::invalid_params(format!(
                "too many push notification configs for task (max {MAX_PUSH_CONFIGS_PER_TASK})"
            )));
        }
        task_configs.insert(config_id, config.clone());
        self.persist_locked(&configs)?;
        Ok(config)
    }

    async fn get(
        &self,
        task_id: &str,
        config_id: &str,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        let configs = self.configs.read().await;
        configs
            .get(task_id)
            .and_then(|task_configs| task_configs.get(config_id))
            .cloned()
            // 与官方实现一致：配置不存在报 TASK_NOT_FOUND（Spec §3.1.8）。
            .ok_or_else(|| {
                A2AError::new(
                    error_code::TASK_NOT_FOUND,
                    format!("push notification config not found: {config_id}"),
                )
            })
    }

    async fn list(&self, task_id: &str) -> Result<Vec<TaskPushNotificationConfig>, A2AError> {
        let configs = self.configs.read().await;
        Ok(configs
            .get(task_id)
            .map(|task_configs| task_configs.values().cloned().collect())
            .unwrap_or_default())
    }

    async fn delete(&self, task_id: &str, config_id: &str) -> Result<(), A2AError> {
        let mut configs = self.configs.write().await;
        if let Some(task_configs) = configs.get_mut(task_id) {
            task_configs.remove(config_id);
        }
        self.persist_locked(&configs)
    }

    async fn delete_all(&self, task_id: &str) -> Result<(), A2AError> {
        let mut configs = self.configs.write().await;
        configs.remove(task_id);
        self.persist_locked(&configs)
    }
}

#[cfg(test)]
mod tests {
    use super::A2aPushStore;
    use a2a::TaskPushNotificationConfig;
    use a2a_server::PushConfigStore;

    fn config(task_id: &str, url: &str) -> TaskPushNotificationConfig {
        TaskPushNotificationConfig {
            task_id: task_id.into(),
            url: url.into(),
            id: None,
            token: None,
            authentication: None,
            tenant: None,
        }
    }

    #[tokio::test]
    async fn push_configs_survive_restart_and_delete_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("push.json");
        let store = A2aPushStore::open(&path).unwrap();
        let saved = store
            .save(TaskPushNotificationConfig {
                task_id: "task-1".into(),
                url: "http://100.64.0.2:9000/hook".into(),
                id: Some("cfg-1".into()),
                token: Some("token-1".into()),
                authentication: None,
                tenant: Some("wd_a".into()),
            })
            .await
            .unwrap();
        assert_eq!(saved.id.as_deref(), Some("cfg-1"));

        let recovered = A2aPushStore::open(&path).unwrap();
        assert_eq!(recovered.list("task-1").await.unwrap().len(), 1);
        recovered.delete("task-1", "cfg-1").await.unwrap();
        recovered.delete("task-1", "cfg-1").await.unwrap();
        assert!(recovered.list("task-1").await.unwrap().is_empty());
        recovered.delete_all("task-1").await.unwrap();
        recovered.delete_all("task-1").await.unwrap();
    }

    #[tokio::test]
    async fn save_generates_uuid_when_id_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("push.json");
        let store = A2aPushStore::open(&path).unwrap();
        let saved = store
            .save(config("task-1", "https://example.com/hook"))
            .await
            .unwrap();
        let id = saved.id.expect("id generated");
        assert!(uuid::Uuid::parse_str(&id).is_ok(), "id is a UUID: {id}");
        // 生成的 ID 可用于取回
        let got = store.get("task-1", &id).await.unwrap();
        assert_eq!(got.url, "https://example.com/hook");
    }

    #[tokio::test]
    async fn save_validates_task_id_and_url() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("push.json");
        let store = A2aPushStore::open(&path).unwrap();
        let err = store.save(config("", "https://example.com")).await.unwrap_err();
        assert_eq!(err.code, a2a::error_code::INVALID_PARAMS);
        let err = store.save(config("task-1", "")).await.unwrap_err();
        assert_eq!(err.code, a2a::error_code::INVALID_PARAMS);
        // 校验失败不落盘
        assert!(store.list("task-1").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn cap_allows_replacement_but_rejects_51st_distinct_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("push.json");
        let store = A2aPushStore::open(&path).unwrap();
        for i in 0..50 {
            let mut c = config("task-1", &format!("https://example.com/hook/{i}"));
            c.id = Some(format!("cfg-{i}"));
            store.save(c).await.unwrap();
        }
        assert_eq!(store.list("task-1").await.unwrap().len(), 50);

        // 达到上限后替换已有 ID：允许
        let mut replacement = config("task-1", "https://example.com/replaced");
        replacement.id = Some("cfg-0".into());
        let saved = store.save(replacement).await.unwrap();
        assert_eq!(saved.url, "https://example.com/replaced");
        assert_eq!(store.list("task-1").await.unwrap().len(), 50);

        // 第 51 个不同 ID：拒绝
        let err = store
            .save(config("task-1", "https://example.com/over-limit"))
            .await
            .unwrap_err();
        assert_eq!(err.code, a2a::error_code::INVALID_PARAMS);
        assert_eq!(store.list("task-1").await.unwrap().len(), 50);

        // 其它任务不受影响
        store
            .save(config("task-2", "https://example.com/hook"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn get_missing_config_returns_task_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("push.json");
        let store = A2aPushStore::open(&path).unwrap();
        let err = store.get("task-1", "cfg-x").await.unwrap_err();
        assert_eq!(err.code, a2a::error_code::TASK_NOT_FOUND);
        store
            .save(config("task-1", "https://example.com/hook"))
            .await
            .unwrap();
        let err = store.get("task-1", "cfg-x").await.unwrap_err();
        assert_eq!(err.code, a2a::error_code::TASK_NOT_FOUND);
    }

    #[tokio::test]
    async fn delete_all_only_affects_target_task() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("push.json");
        let store = A2aPushStore::open(&path).unwrap();
        store
            .save(config("task-1", "https://example.com/a"))
            .await
            .unwrap();
        store
            .save(config("task-2", "https://example.com/b"))
            .await
            .unwrap();
        store.delete_all("task-1").await.unwrap();
        assert!(store.list("task-1").await.unwrap().is_empty());
        assert_eq!(store.list("task-2").await.unwrap().len(), 1);

        // 删除也随快照持久化
        let recovered = A2aPushStore::open(&path).unwrap();
        assert!(recovered.list("task-1").await.unwrap().is_empty());
        assert_eq!(recovered.list("task-2").await.unwrap().len(), 1);
    }
}
