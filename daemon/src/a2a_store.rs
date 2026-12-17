//! A2A 任务持久化存储：JSON 快照 + 原子写，实现官方 `a2a_server::TaskStore`。

use a2a::*;
use a2a_server::task_store::TaskVersion;
use a2a_server::TaskStore;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;

/// 任务记录：官方 Task 之外附带租户与来源消息指纹，供隔离与去重。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct TaskRecord {
    task: Task,
    tenant: String,
    message_id: String,
    fingerprint: String,
}

/// 消息预留：reserve_message 登记、link_task 绑定到生成的任务 ID。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct TaskLink {
    tenant: String,
    message_id: String,
    fingerprint: String,
}

/// 全量快照。所有字段随每次变更整体原子落盘。
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct Snapshot {
    /// task_id -> 任务记录
    tasks: BTreeMap<String, TaskRecord>,
    /// task_id -> 消息预留
    links: BTreeMap<String, TaskLink>,
    /// context_id -> session_id
    contexts: BTreeMap<String, String>,
    /// Message and context reservations use disjoint key spaces.
    messages: BTreeMap<String, TaskLink>,
    /// Multiple turns can point to the same task.
    message_tasks: BTreeMap<String, String>,
    /// task_id -> 乐观并发版本号
    versions: BTreeMap<String, TaskVersion>,
}

fn message_key(tenant: &str, message_id: &str) -> String {
    serde_json::to_string(&(tenant, message_id)).expect("two strings serialize")
}

fn context_key(context_id: &str) -> String {
    format!("ctx\n{context_id}")
}

/// 持久化 A2A TaskStore。`path` 为 None 时纯内存（测试用）。
#[derive(Clone)]
pub struct A2aStore {
    path: Option<PathBuf>,
    state: Arc<RwLock<Snapshot>>,
}

impl A2aStore {
    /// 打开（或创建）持久化存储；快照文件损坏时报错而不是静默丢任务。
    pub fn open(path: &Path) -> Result<Self, A2AError> {
        let state: Snapshot = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| A2AError::internal(format!("parse {}: {e}", path.display())))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Snapshot::default(),
            Err(e) => return Err(A2AError::internal(format!("read {}: {e}", path.display()))),
        };
        Ok(Self {
            path: Some(path.to_path_buf()),
            state: Arc::new(RwLock::new(state)),
        })
    }

    /// 纯内存存储，不落盘（测试用）。
    pub fn memory() -> Self {
        Self {
            path: None,
            state: Arc::new(RwLock::new(Snapshot::default())),
        }
    }

    /// 调用方须持有 state 写锁：变更与落盘在同一把锁内串行。
    fn persist_locked(&self, state: &Snapshot) -> Result<(), A2AError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let bytes = serde_json::to_vec_pretty(state)
            .map_err(|e| A2AError::internal(format!("serialize a2a store: {e}")))?;
        agentpocket_core::config::atomic_write(path, &bytes)
            .map_err(|e| A2AError::internal(format!("persist {}: {e}", path.display())))
    }

    pub async fn context_tenant(&self, context_id: &str) -> Option<String> {
        self.state
            .read()
            .await
            .messages
            .get(&context_key(context_id))
            .map(|link| link.tenant.clone())
    }

    /// 消息预留（去重入口）。按 tenant 和 message_id 去重：
    /// 已有键且指纹不同 → INVALID_PARAMS；指纹相同 → 幂等返回已链接任务（若有）。
    /// 同时登记 context 预留，使官方 handler 在任务 ID 生成前即可 create。
    pub async fn reserve_message(
        &self,
        tenant: &str,
        context_id: &str,
        message_id: &str,
        fingerprint: &str,
    ) -> Result<Option<Task>, A2AError> {
        self.reserve_for_send(tenant, context_id, message_id, fingerprint, false)
            .await
    }

    pub async fn reserve_for_send(
        &self,
        tenant: &str,
        context_id: &str,
        message_id: &str,
        fingerprint: &str,
        adopt_session: bool,
    ) -> Result<Option<Task>, A2AError> {
        let mut state = self.state.write().await;
        let dedup_key = message_key(tenant, message_id);
        if state
            .messages
            .get(&context_key(context_id))
            .is_some_and(|owner| owner.tenant != tenant)
        {
            return Err(A2AError::invalid_params(
                "context does not belong to tenant",
            ));
        }
        if let Some(existing) = state.messages.get(&dedup_key) {
            if existing.fingerprint != fingerprint {
                return Err(A2AError::invalid_params(format!(
                    "message {message_id} already reserved with a different fingerprint"
                )));
            }
            if let Some(record) = state
                .message_tasks
                .get(&dedup_key)
                .and_then(|id| state.tasks.get(id))
            {
                return Ok(Some(record.task.clone()));
            }
        }
        let link = TaskLink {
            tenant: tenant.to_string(),
            message_id: message_id.to_string(),
            fingerprint: fingerprint.to_string(),
        };
        if adopt_session {
            state
                .contexts
                .insert(context_id.to_owned(), context_id.to_owned());
        }
        state.messages.insert(dedup_key, link.clone());
        state.messages.insert(context_key(context_id), link);
        self.persist_locked(&state)?;
        Ok(None)
    }

    /// 把生成的任务 ID 绑定到消息预留；若任务已 create 则回填其元数据。
    pub async fn link_task(
        &self,
        task_id: &str,
        tenant: &str,
        context_id: &str,
        message_id: &str,
        fingerprint: &str,
    ) -> Result<(), A2AError> {
        let mut state = self.state.write().await;
        let link = TaskLink {
            tenant: tenant.to_string(),
            message_id: message_id.to_string(),
            fingerprint: fingerprint.to_string(),
        };
        state
            .message_tasks
            .insert(message_key(tenant, message_id), task_id.to_owned());
        state.links.insert(task_id.to_string(), link.clone());
        state
            .messages
            .entry(context_key(context_id))
            .or_insert(link.clone());
        if let Some(record) = state.tasks.get_mut(task_id) {
            record.tenant = link.tenant.clone();
            record.message_id = link.message_id.clone();
            record.fingerprint = link.fingerprint.clone();
        }
        self.persist_locked(&state)
    }

    /// 绑定 context 与本地会话（用于恢复时把任务接回会话）。
    pub async fn bind_session(&self, context_id: &str, session_id: &str) -> Result<(), A2AError> {
        let mut state = self.state.write().await;
        state
            .contexts
            .insert(context_id.to_string(), session_id.to_string());
        self.persist_locked(&state)
    }

    pub async fn task_tenant(&self, task_id: &str) -> Option<String> {
        let state = self.state.read().await;
        if let Some(link) = state.links.get(task_id) {
            return Some(link.tenant.clone());
        }
        let record = state.tasks.get(task_id)?;
        (!record.tenant.is_empty()).then(|| record.tenant.clone())
    }

    pub async fn session_for_context(&self, context_id: &str) -> Option<String> {
        self.state.read().await.contexts.get(context_id).cloned()
    }

    /// 未终态任务（重启恢复时重新挂回执行器）。
    pub async fn unfinished_tasks(&self) -> Vec<Task> {
        self.state
            .read()
            .await
            .tasks
            .values()
            .filter(|record| !record.task.status.state.is_terminal())
            .map(|record| record.task.clone())
            .collect()
    }
}

/// 截断历史到最近 `history_length` 条；None 不动，<=0 清空。
pub(crate) fn apply_history_length(task: &mut Task, history_length: Option<i32>) {
    let Some(requested) = history_length else {
        return;
    };
    let Some(history) = task.history.as_mut() else {
        return;
    };
    if requested <= 0 {
        history.clear();
    } else if history.len() > requested as usize {
        history.drain(..history.len() - requested as usize);
    }
}

/// 稳定游标：`timestamp|task_id`，timestamp 为 RFC3339（缺失则为空串）。
fn encode_cursor(task: &Task) -> String {
    let ts = task
        .status
        .timestamp
        .map(|t| a2a::format_timestamp(&t))
        .unwrap_or_default();
    format!("{ts}|{}", task.id)
}

fn decode_cursor(token: &str) -> Result<(Option<chrono::DateTime<chrono::Utc>>, String), A2AError> {
    let (ts, id) = token
        .rsplit_once('|')
        .ok_or_else(|| A2AError::invalid_params("invalid page token"))?;
    let ts = if ts.is_empty() {
        None
    } else {
        Some(
            chrono::DateTime::parse_from_rfc3339(ts)
                .map_err(|_| A2AError::invalid_params("invalid page token"))?
                .with_timezone(&chrono::Utc),
        )
    };
    Ok((ts, id.to_string()))
}

fn insert_task(state: &mut Snapshot, task: Task) -> Result<(), A2AError> {
    if state.tasks.contains_key(&task.id) {
        return Err(A2AError::invalid_request(format!(
            "task already exists: {}",
            task.id
        )));
    }
    // 元数据优先取已绑定的 link，其次按 context 预留推导——官方
    // DefaultRequestHandler 在 wrapper 得知任务 ID 之前就会调用 create。
    let link = state
        .links
        .get(&task.id)
        .or_else(|| {
            let context = state.messages.get(&context_key(&task.context_id))?;
            // Concurrent sends can share a context. The SDK puts the actual
            // triggering message in the new task's history before create.
            match task.history.as_ref().and_then(|h| h.first()) {
                Some(msg) => state
                    .messages
                    .get(&message_key(&context.tenant, &msg.message_id)),
                None => Some(context),
            }
        })
        .cloned();
    let record = TaskRecord {
        tenant: link.as_ref().map(|l| l.tenant.clone()).unwrap_or_default(),
        message_id: link
            .as_ref()
            .map(|l| l.message_id.clone())
            .unwrap_or_default(),
        fingerprint: link
            .as_ref()
            .map(|l| l.fingerprint.clone())
            .unwrap_or_default(),
        task,
    };
    let id = record.task.id.clone();
    state.tasks.insert(id.clone(), record);
    state.versions.insert(id, 1);
    Ok(())
}

#[async_trait::async_trait]
impl TaskStore for A2aStore {
    async fn create(&self, task: Task) -> Result<TaskVersion, A2AError> {
        let mut state = self.state.write().await;
        insert_task(&mut state, task)?;
        self.persist_locked(&state)?;
        Ok(1)
    }

    async fn accept_execution(
        &self,
        task: &Task,
        req: &SendMessageRequest,
        is_new: bool,
    ) -> Result<(), A2AError> {
        let mut state = self.state.write().await;
        let tenant = req
            .tenant
            .as_deref()
            .ok_or_else(|| A2AError::invalid_params("tenant is required"))?;
        let key = message_key(tenant, &req.message.message_id);
        if !state.messages.contains_key(&key) || state.message_tasks.contains_key(&key) {
            return Err(A2AError::invalid_request(
                "message is not pending execution",
            ));
        }
        // Publish the snapshot and the accepted-message index together. A disk
        // error leaves the in-memory reservation retryable too.
        let mut accepted = state.clone();
        if is_new {
            insert_task(&mut accepted, task.clone())?;
        }
        let current = accepted
            .tasks
            .get(&task.id)
            .filter(|r| r.tenant == tenant)
            .ok_or_else(|| A2AError::task_not_found(&task.id))?;
        if current.task.status.state.is_terminal() {
            return Err(A2AError::invalid_request("task is terminal"));
        }
        accepted.message_tasks.insert(key, task.id.clone());
        self.persist_locked(&accepted)?;
        *state = accepted;
        Ok(())
    }

    async fn update(&self, task: Task) -> Result<TaskVersion, A2AError> {
        let mut guard = self.state.write().await;
        let state = &mut *guard;
        let id = task.id.clone();
        if !state.tasks.contains_key(&id) {
            return Err(A2AError::task_not_found(&id));
        }
        let version = state.versions.get(&id).copied().unwrap_or(1) + 1;
        let record = state.tasks.get_mut(&id).unwrap();
        if record.task.status.state.is_terminal() {
            if record.task == task {
                return Ok(version - 1);
            }
            return Err(A2AError::invalid_request(format!(
                "task {id} is in terminal state {:?} and cannot transition to {:?}",
                record.task.status.state, task.status.state
            )));
        }
        record.task = task;
        state.versions.insert(id.clone(), version);
        self.persist_locked(state)?;
        Ok(version)
    }

    async fn get(&self, task_id: &str) -> Result<Option<Task>, A2AError> {
        Ok(self
            .state
            .read()
            .await
            .tasks
            .get(task_id)
            .map(|record| record.task.clone()))
    }

    async fn list(&self, req: &ListTasksRequest) -> Result<ListTasksResponse, A2AError> {
        let cursor = match &req.page_token {
            Some(token) if !token.is_empty() => Some(decode_cursor(token)?),
            _ => None,
        };
        let state = self.state.read().await;
        let mut tasks: Vec<Task> = state
            .tasks
            .values()
            .filter(|record| {
                if let Some(tenant) = &req.tenant {
                    if &record.tenant != tenant {
                        return false;
                    }
                }
                if let Some(context_id) = &req.context_id {
                    if &record.task.context_id != context_id {
                        return false;
                    }
                }
                if let Some(status) = &req.status {
                    if &record.task.status.state != status {
                        return false;
                    }
                }
                if let Some(after) = req.status_timestamp_after {
                    // 与官方实现一致：大于等于边界；无时间戳的任务不满足
                    if record.task.status.timestamp.is_none_or(|ts| ts < after) {
                        return false;
                    }
                }
                true
            })
            .map(|record| record.task.clone())
            .collect();
        tasks.sort_by(|a, b| {
            b.status
                .timestamp
                .cmp(&a.status.timestamp)
                .then_with(|| a.id.cmp(&b.id))
        });

        // total_size 统计游标之前的全部过滤匹配项，各页保持恒定
        let total_size = tasks.len();
        // 游标：排序为时间倒序 + ID 升序，严格跳过游标位（含）之前的项
        if let Some((cursor_ts, cursor_id)) = &cursor {
            tasks.retain(|task| {
                let ts = task.status.timestamp;
                let before_or_at = ts > *cursor_ts || (ts == *cursor_ts && task.id <= *cursor_id);
                !before_or_at
            });
        }
        let page_size = a2a_server::pagination::resolve_page_size(req.page_size);
        let remaining = tasks.len();
        let page: Vec<Task> = tasks.into_iter().take(page_size).collect();
        let next_page_token = if page.len() < remaining {
            page.last().map(encode_cursor).unwrap_or_default()
        } else {
            String::new()
        };
        let page = page
            .into_iter()
            .map(|mut task| {
                apply_history_length(&mut task, req.history_length);
                if req.include_artifacts != Some(true) {
                    task.artifacts = None;
                }
                task
            })
            .collect();

        Ok(ListTasksResponse {
            tasks: page,
            next_page_token,
            page_size: page_size as i32,
            total_size: total_size as i32,
        })
    }

    async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
        // 写锁贯穿「终态检查 → 状态变更 → 版本递增 → 落盘」，消除并发取消竞态。
        let mut guard = self.state.write().await;
        let state = &mut *guard;
        let record = state
            .tasks
            .get_mut(task_id)
            .ok_or_else(|| A2AError::task_not_found(task_id))?;
        if record.task.status.state.is_terminal() {
            return Err(A2AError::task_not_cancelable(task_id));
        }
        record.task.status.state = TaskState::Canceled;
        record.task.status.timestamp = Some(chrono::Utc::now());
        let version = state.versions.get(task_id).copied().unwrap_or(1) + 1;
        state.versions.insert(task_id.to_string(), version);
        let task = record.task.clone();
        self.persist_locked(state)?;
        Ok(task)
    }
}

#[cfg(test)]
mod tests {
    use super::A2aStore;
    use a2a::*;
    use a2a_server::TaskStore;
    use chrono::{DateTime, Duration, Utc};
    use std::collections::BTreeSet;

    fn task(id: &str, context: &str, state: TaskState) -> Task {
        task_at(id, context, state, Utc::now())
    }

    fn task_at(id: &str, context: &str, state: TaskState, ts: DateTime<Utc>) -> Task {
        Task {
            id: id.into(),
            context_id: context.into(),
            status: TaskStatus {
                state,
                message: None,
                timestamp: Some(ts),
            },
            artifacts: None,
            history: Some(vec![]),
            metadata: None,
        }
    }

    fn list_request(tenant: Option<&str>) -> ListTasksRequest {
        ListTasksRequest {
            context_id: None,
            status: None,
            page_size: None,
            page_token: None,
            history_length: None,
            status_timestamp_after: None,
            include_artifacts: None,
            tenant: tenant.map(str::to_string),
        }
    }

    #[test]
    fn snapshot_requires_explicit_message_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");
        std::fs::write(
            &path,
            r#"{"tasks":{},"links":{},"contexts":{},"messages":{},"versions":{}}"#,
        )
        .unwrap();
        assert!(A2aStore::open(&path)
            .err()
            .unwrap()
            .message
            .contains("message_tasks"));
    }

    #[tokio::test]
    async fn restart_recovers_tasks_and_tenant_mappings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a2a.json");
        let store = A2aStore::open(&path).unwrap();
        store
            .reserve_message("wd_a", "ctx-a", "message-1", "sha256:one")
            .await
            .unwrap();
        store
            .link_task("task-1", "wd_a", "ctx-a", "message-1", "sha256:one")
            .await
            .unwrap();
        store.bind_session("ctx-a", "session-a").await.unwrap();
        store
            .create(task("task-1", "ctx-a", TaskState::Working))
            .await
            .unwrap();

        let recovered = A2aStore::open(&path).unwrap();
        assert_eq!(
            recovered.task_tenant("task-1").await.as_deref(),
            Some("wd_a")
        );
        assert_eq!(
            recovered.session_for_context("ctx-a").await.as_deref(),
            Some("session-a")
        );
        assert_eq!(
            recovered.get("task-1").await.unwrap().unwrap().status.state,
            TaskState::Working
        );
        // 版本号随快照恢复，继续递增而不是从 1 重来
        let version = recovered
            .update(task("task-1", "ctx-a", TaskState::Completed))
            .await
            .unwrap();
        assert_eq!(version, 2);
        // 未完成任务恢复后可被扫到（此时已完成，应为空）
        assert!(recovered.unfinished_tasks().await.is_empty());
    }

    #[tokio::test]
    async fn list_scopes_tenant_and_uses_cursor_pagination() {
        let store = A2aStore::memory();
        for (id, tenant) in [("a1", "wd_a"), ("a2", "wd_a"), ("b1", "wd_b")] {
            store
                .link_task(id, tenant, id, id, "sha256:x")
                .await
                .unwrap();
            store
                .create(task(id, id, TaskState::Working))
                .await
                .unwrap();
        }
        let first = store
            .list(&ListTasksRequest {
                tenant: Some("wd_a".into()),
                page_size: Some(1),
                ..list_request(None)
            })
            .await
            .unwrap();
        assert_eq!(first.tasks.len(), 1);
        assert!(!first.next_page_token.is_empty());
        assert_eq!(first.total_size, 2);
        let second = store
            .list(&ListTasksRequest {
                tenant: Some("wd_a".into()),
                page_size: Some(1),
                page_token: Some(first.next_page_token),
                ..list_request(None)
            })
            .await
            .unwrap();
        assert_eq!(second.tasks.len(), 1);
        assert!(second.tasks.iter().all(|task| task.id != "b1"));
        assert!(second.next_page_token.is_empty());
    }

    #[tokio::test]
    async fn list_filters_combine_context_status_and_timestamp() {
        let store = A2aStore::memory();
        let t0 = Utc::now();
        store
            .create(task_at("s1", "ctx-x", TaskState::Working, t0))
            .await
            .unwrap();
        store
            .create(task_at(
                "s2",
                "ctx-x",
                TaskState::Completed,
                t0 + Duration::seconds(1),
            ))
            .await
            .unwrap();
        store
            .create(task_at(
                "s3",
                "ctx-y",
                TaskState::Working,
                t0 + Duration::seconds(2),
            ))
            .await
            .unwrap();

        let combined = store
            .list(&ListTasksRequest {
                context_id: Some("ctx-x".into()),
                status: Some(TaskState::Working),
                ..list_request(None)
            })
            .await
            .unwrap();
        assert_eq!(combined.total_size, 1);
        assert_eq!(combined.tasks[0].id, "s1");

        let after = store
            .list(&ListTasksRequest {
                status_timestamp_after: Some(t0 + Duration::seconds(1)),
                ..list_request(None)
            })
            .await
            .unwrap();
        let ids: BTreeSet<&str> = after.tasks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(after.total_size, 2);
        assert_eq!(ids, BTreeSet::from(["s2", "s3"]));

        // 边界取「大于等于」，与官方 InMemoryTaskStore 一致
        let at_bound = store
            .list(&ListTasksRequest {
                status_timestamp_after: Some(t0),
                ..list_request(None)
            })
            .await
            .unwrap();
        assert_eq!(at_bound.total_size, 3);
        // 时间倒序：最新的 s3 在前
        assert_eq!(at_bound.tasks[0].id, "s3");
    }

    #[tokio::test]
    async fn list_applies_history_length_and_artifact_projection() {
        let store = A2aStore::memory();
        let mut t = task("h1", "ctx-h", TaskState::Working);
        t.history = Some(vec![
            Message::new(Role::User, vec![Part::text("a")]),
            Message::new(Role::User, vec![Part::text("b")]),
            Message::new(Role::User, vec![Part::text("c")]),
        ]);
        t.artifacts = Some(vec![Artifact {
            artifact_id: "art-1".into(),
            name: None,
            description: None,
            parts: vec![Part::text("data")],
            metadata: None,
            extensions: None,
        }]);
        store.create(t).await.unwrap();

        let truncated = store
            .list(&ListTasksRequest {
                history_length: Some(1),
                ..list_request(None)
            })
            .await
            .unwrap();
        let got = &truncated.tasks[0];
        let history = got.history.as_ref().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].text(), Some("c"));
        // 默认不带 artifacts
        assert!(got.artifacts.is_none());

        let with_artifacts = store
            .list(&ListTasksRequest {
                include_artifacts: Some(true),
                ..list_request(None)
            })
            .await
            .unwrap();
        assert_eq!(with_artifacts.tasks[0].artifacts.as_ref().unwrap().len(), 1);

        // 投影不修改存储本体
        let stored = store.get("h1").await.unwrap().unwrap();
        assert_eq!(stored.history.as_ref().unwrap().len(), 3);
        assert!(stored.artifacts.is_some());
    }

    #[tokio::test]
    async fn duplicate_message_fingerprint_checks_and_retry() {
        let store = A2aStore::memory();
        store
            .reserve_message("wd_a", "ctx-d", "msg-1", "sha256:one")
            .await
            .unwrap();

        // 同 tenant 同 message、不同指纹 → INVALID_PARAMS
        let err = store
            .reserve_message("wd_a", "ctx-d", "msg-1", "sha256:two")
            .await
            .unwrap_err();
        assert_eq!(err.code, a2a::error_code::INVALID_PARAMS);

        // 不同 tenant 的同 message_id 互不干扰
        store
            .reserve_message("wd_b", "ctx-d2", "msg-1", "sha256:two")
            .await
            .unwrap();

        // 完全相同的重试：任务尚未生成时返回 None
        assert!(store
            .reserve_message("wd_a", "ctx-d", "msg-1", "sha256:one")
            .await
            .unwrap()
            .is_none());

        store
            .create(task("task-d", "ctx-d", TaskState::Working))
            .await
            .unwrap();
        store
            .link_task("task-d", "wd_a", "ctx-d", "msg-1", "sha256:one")
            .await
            .unwrap();

        // 任务生成后，相同重试返回已有任务（幂等）
        let retry = store
            .reserve_message("wd_a", "ctx-d", "msg-1", "sha256:one")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retry.id, "task-d");
    }

    #[tokio::test]
    async fn create_derives_metadata_from_context_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a2a.json");
        let store = A2aStore::open(&path).unwrap();
        store
            .reserve_message("wd_a", "ctx-r", "msg-r", "sha256:r")
            .await
            .unwrap();
        // 模拟官方 handler：任务 ID 由 handler 生成，wrapper 尚未 link_task
        store
            .create(task("task-r", "ctx-r", TaskState::Working))
            .await
            .unwrap();
        assert_eq!(store.task_tenant("task-r").await.as_deref(), Some("wd_a"));

        let recovered = A2aStore::open(&path).unwrap();
        assert_eq!(
            recovered.task_tenant("task-r").await.as_deref(),
            Some("wd_a")
        );
        let scoped = recovered
            .list(&ListTasksRequest {
                tenant: Some("wd_a".into()),
                ..list_request(None)
            })
            .await
            .unwrap();
        assert_eq!(scoped.tasks.len(), 1);
        let other = recovered
            .list(&ListTasksRequest {
                tenant: Some("wd_b".into()),
                ..list_request(None)
            })
            .await
            .unwrap();
        assert!(other.tasks.is_empty());
        assert_eq!(other.total_size, 0);
    }

    #[tokio::test]
    async fn unfinished_tasks_excludes_terminal_states() {
        let store = A2aStore::memory();
        store
            .create(task("w1", "ctx", TaskState::Working))
            .await
            .unwrap();
        store
            .create(task("s1", "ctx", TaskState::Submitted))
            .await
            .unwrap();
        store
            .create(task("i1", "ctx", TaskState::InputRequired))
            .await
            .unwrap();
        store
            .create(task("c1", "ctx", TaskState::Completed))
            .await
            .unwrap();
        store
            .create(task("x1", "ctx", TaskState::Canceled))
            .await
            .unwrap();
        let unfinished = store.unfinished_tasks().await;
        let ids: BTreeSet<&str> = unfinished.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, BTreeSet::from(["w1", "s1", "i1"]));
    }

    #[tokio::test]
    async fn begin_cancel_is_atomic_and_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a2a.json");
        let store = A2aStore::open(&path).unwrap();
        store
            .create(task("c1", "ctx-c", TaskState::Working))
            .await
            .unwrap();

        let canceled = store.begin_cancel("c1").await.unwrap();
        assert_eq!(canceled.status.state, TaskState::Canceled);
        assert_eq!(
            store.get("c1").await.unwrap().unwrap().status.state,
            TaskState::Canceled
        );

        // 已终态不可再取消
        let err = store.begin_cancel("c1").await.unwrap_err();
        assert_eq!(err.code, a2a::error_code::TASK_NOT_CANCELABLE);
        // 不存在的任务
        let err = store.begin_cancel("missing").await.unwrap_err();
        assert_eq!(err.code, a2a::error_code::TASK_NOT_FOUND);

        let recovered = A2aStore::open(&path).unwrap();
        assert_eq!(
            recovered.get("c1").await.unwrap().unwrap().status.state,
            TaskState::Canceled
        );
    }

    #[tokio::test]
    async fn cursor_pagination_is_stable_across_timestamp_ties() {
        let store = A2aStore::memory();
        let ts = Utc::now();
        for id in ["p1", "p2", "p3", "p4"] {
            store
                .create(task_at(id, "ctx-p", TaskState::Working, ts))
                .await
                .unwrap();
        }
        let mut seen = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let page = store
                .list(&ListTasksRequest {
                    page_size: Some(1),
                    page_token: token.take(),
                    ..list_request(None)
                })
                .await
                .unwrap();
            seen.extend(page.tasks.iter().map(|t| t.id.clone()));
            if page.next_page_token.is_empty() {
                break;
            }
            token = Some(page.next_page_token);
        }
        assert_eq!(seen.len(), 4);
        seen.sort();
        assert_eq!(seen, ["p1", "p2", "p3", "p4"]);
    }

    #[tokio::test]
    async fn invalid_page_token_is_rejected() {
        let store = A2aStore::memory();
        store
            .create(task("t1", "ctx", TaskState::Working))
            .await
            .unwrap();
        let err = store
            .list(&ListTasksRequest {
                page_token: Some("nonsense".into()),
                ..list_request(None)
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, a2a::error_code::INVALID_PARAMS);
    }

    #[tokio::test]
    async fn update_and_cancel_require_existing_task() {
        let store = A2aStore::memory();
        let err = store
            .update(task("ghost", "ctx", TaskState::Working))
            .await
            .unwrap_err();
        assert_eq!(err.code, a2a::error_code::TASK_NOT_FOUND);
    }

    #[tokio::test]
    async fn terminal_state_cannot_be_resurrected_but_reemission_is_allowed() {
        let store = A2aStore::memory();
        store
            .create(task("t1", "ctx", TaskState::Completed))
            .await
            .unwrap();

        // 终态 → 不同状态：拒绝（INVALID_REQUEST），与官方 InMemoryTaskStore 一致
        let err = store
            .update(task("t1", "ctx", TaskState::Working))
            .await
            .unwrap_err();
        assert_eq!(err.code, a2a::error_code::INVALID_REQUEST);
        assert_eq!(
            store.get("t1").await.unwrap().unwrap().status.state,
            TaskState::Completed
        );

        let terminal = store.get("t1").await.unwrap().unwrap();
        assert_eq!(store.update(terminal.clone()).await.unwrap(), 1);
        let mut changed = terminal.clone();
        changed.history = None;
        assert_eq!(
            store.update(changed).await.unwrap_err().code,
            error_code::INVALID_REQUEST
        );
        let mut changed = terminal.clone();
        changed.artifacts = Some(vec![]);
        assert_eq!(
            store.update(changed).await.unwrap_err().code,
            error_code::INVALID_REQUEST
        );
        let mut changed = terminal.clone();
        changed.status.timestamp = None;
        assert_eq!(
            store.update(changed).await.unwrap_err().code,
            error_code::INVALID_REQUEST
        );
        assert_eq!(store.get("t1").await.unwrap(), Some(terminal));
        assert_eq!(
            store.get("t1").await.unwrap().unwrap().status.state,
            TaskState::Completed
        );
    }

    #[tokio::test]
    async fn total_size_counts_all_matches_before_cursor_pagination() {
        let store = A2aStore::memory();
        let t0 = Utc::now();
        for (index, id) in ["n1", "n2", "n3"].iter().enumerate() {
            store
                .create(task_at(
                    id,
                    "ctx-n",
                    TaskState::Working,
                    t0 + Duration::seconds(index as i64),
                ))
                .await
                .unwrap();
        }
        let first = store
            .list(&ListTasksRequest {
                page_size: Some(2),
                ..list_request(None)
            })
            .await
            .unwrap();
        assert_eq!(first.tasks.len(), 2);
        assert_eq!(first.total_size, 3);
        let second = store
            .list(&ListTasksRequest {
                page_size: Some(2),
                page_token: Some(first.next_page_token),
                ..list_request(None)
            })
            .await
            .unwrap();
        assert_eq!(second.tasks.len(), 1);
        assert_eq!(second.total_size, 3);
    }
}
