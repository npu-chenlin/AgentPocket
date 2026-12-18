//! A2A 任务回调：记录远端任务与原 Kimi 会话的关联，接收 A2A push 事件，
//! 通过 Kimi Web API 的 PUT prompt 接口把结果送回原会话（不直接改会话文件）。

use crate::a2a_ops::{Ops, RealOps};
use crate::a2a_types::{TaskRef, A2A_PORT};
use crate::kimi_web_api::KimiWebApi;
use agentpocket_core::config::atomic_write;
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs::OpenOptions;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

pub const CALLBACK_TTL_SECONDS: i64 = 24 * 60 * 60;
/// 给同步 `wait` 留出标记已消费的窗口，避免刚完成的任务重复回调。
pub const CALLBACK_DELIVERY_GRACE_SECONDS: i64 = 2;
pub const RECONCILE_INTERVAL: Duration = Duration::from_secs(30);
pub const RETRY_INTERVAL: Duration = Duration::from_secs(2);
pub const MAX_RETRY_ATTEMPTS: usize = 300;
const MAX_PROMPT_CHARS: usize = 12_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CallbackRecord {
    pub id: String,
    pub token: String,
    /// 节点名称或 id（RealOps 解析）；附上任务后更新为 TaskRef 的 server。
    pub server: String,
    pub workspace_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_ref: Option<TaskRef>,
    #[serde(default)]
    pub notified: Vec<String>,
    pub created_at: i64,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CallbackFile {
    #[serde(default = "default_schema")]
    schema: u32,
    #[serde(default)]
    records: BTreeMap<String, CallbackRecord>,
}

fn default_schema() -> u32 {
    1
}

impl Default for CallbackFile {
    fn default() -> Self {
        Self {
            schema: default_schema(),
            records: BTreeMap::new(),
        }
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn prune_expired(file: &mut CallbackFile, now: i64) -> bool {
    let before = file.records.len();
    file.records.retain(|_, record| record.expires_at > now);
    before != file.records.len()
}

/// 仅在 Tailnet / 回环内可达 A2A 服务；回调 URL 使用本机 Tailscale IPv4。
pub fn callback_base_url() -> Result<String, String> {
    let host = crate::kimi_web::tailscale_self_ip().ok_or_else(|| {
        "未找到 Tailscale IPv4，无法注册远端 A2A 回调（需要远端可访问本机 48721 端口）".to_string()
    })?;
    Ok(format!("http://{host}:{A2A_PORT}"))
}

pub fn callback_url(base: &str, id: &str) -> String {
    format!(
        "{}/agentpocket/v1/callbacks/{}",
        base.trim_end_matches('/'),
        id
    )
}

#[derive(Clone, Debug)]
pub struct CallbackStore {
    path: PathBuf,
}

impl CallbackStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn lock_path(&self) -> PathBuf {
        let mut raw = self.path.as_os_str().to_os_string();
        raw.push(".lock");
        PathBuf::from(raw)
    }

    fn lock(&self) -> Result<std::fs::File, String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(self.lock_path())
            .map_err(|e| format!("打开回调锁失败：{e}"))?;
        file.lock_exclusive()
            .map_err(|e| format!("锁定回调文件失败：{e}"))?;
        Ok(file)
    }

    fn load_unlocked(&self) -> Result<CallbackFile, String> {
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| format!("解析 {} 失败：{e}", self.path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(CallbackFile::default()),
            Err(error) => Err(format!("读取 {} 失败：{error}", self.path.display())),
        }
    }

    fn save_unlocked(&self, file: &CallbackFile) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(file).map_err(|e| e.to_string())?;
        atomic_write(&self.path, &bytes).map_err(|e| e.to_string())
    }

    fn mutate<R>(
        &self,
        action: impl FnOnce(&mut CallbackFile) -> Result<(R, bool), String>,
    ) -> Result<R, String> {
        let _lock = self.lock()?;
        let mut file = self.load_unlocked()?;
        let now = now_unix();
        let mut dirty = prune_expired(&mut file, now);
        let (result, changed) = action(&mut file)?;
        dirty |= changed;
        if dirty {
            self.save_unlocked(&file)?;
        }
        Ok(result)
    }

    pub fn register(
        &self,
        server: &str,
        workspace_id: &str,
        session_id: &str,
    ) -> Result<CallbackRecord, String> {
        let now = now_unix();
        let record = CallbackRecord {
            id: uuid::Uuid::new_v4().to_string(),
            token: uuid::Uuid::new_v4().to_string(),
            server: server.to_string(),
            workspace_id: workspace_id.to_string(),
            session_id: session_id.to_string(),
            task_ref: None,
            notified: Vec::new(),
            created_at: now,
            expires_at: now + CALLBACK_TTL_SECONDS,
            last_error: None,
        };
        let cloned = record.clone();
        self.mutate(move |file| {
            file.records.insert(record.id.clone(), record);
            Ok(((), true))
        })?;
        Ok(cloned)
    }

    pub fn lookup(&self, id: &str) -> Result<Option<CallbackRecord>, String> {
        self.mutate(|file| Ok((file.records.get(id).cloned(), false)))
    }

    pub fn attach_task(&self, id: &str, task_ref: &TaskRef) -> Result<(), String> {
        self.mutate(|file| {
            let Some(record) = file.records.get_mut(id) else {
                return Ok(((), false));
            };
            let changed = record.task_ref.as_ref() != Some(task_ref)
                || record.server != task_ref.server;
            record.task_ref = Some(task_ref.clone());
            record.server = task_ref.server.clone();
            Ok(((), changed))
        })
    }

    pub fn mark_notified(&self, id: &str, key: &str) -> Result<(), String> {
        self.mutate(|file| {
            let record = match file.records.get_mut(id) {
                Some(record) => record,
                None => return Ok(((), false)),
            };
            let mut changed = record.last_error.take().is_some();
            if !record.notified.iter().any(|value| value == key) {
                record.notified.push(key.to_string());
                changed = true;
            }
            Ok(((), changed))
        })
    }

    pub fn set_error(&self, id: &str, error: &str) -> Result<(), String> {
        self.mutate(|file| {
            let Some(record) = file.records.get_mut(id) else {
                return Ok(((), false));
            };
            let changed = record.last_error.as_deref() != Some(error);
            record.last_error = Some(error.to_string());
            Ok(((), changed))
        })
    }

    pub fn remove(&self, id: &str) -> Result<(), String> {
        self.mutate(|file| Ok(((), file.records.remove(id).is_some())))
    }

    pub fn list(&self) -> Result<Vec<CallbackRecord>, String> {
        self.mutate(|file| Ok((file.records.values().cloned().collect(), false)))
    }

    /// 调用方（wait/get）已同步把结果拿回原会话：标记该状态已消费，并在终态后删除记录，
    /// 避免 daemon 再次通过 PUT prompt 重复回调。
    pub fn suppress_for_task(
        &self,
        session_id: &str,
        task_ref: &TaskRef,
        task: &Value,
    ) -> Result<bool, String> {
        let Some(key) = ready_key(task) else {
            return Ok(false);
        };
        let terminal = task_state(task).is_some_and(is_terminal_state);
        self.mutate(|file| {
            let mut changed = false;
            let mut remove = Vec::new();
            for (id, record) in file.records.iter_mut() {
                if record.session_id != session_id {
                    continue;
                }
                let matches = record
                    .task_ref
                    .as_ref()
                    .is_some_and(|record_ref| {
                        record_ref.task_id == task_ref.task_id
                            && record_ref.workspace_id == task_ref.workspace_id
                    });
                if !matches {
                    continue;
                }
                if !record.notified.iter().any(|value| value == &key) {
                    record.notified.push(key.clone());
                    changed = true;
                }
                if terminal {
                    remove.push(id.clone());
                }
            }
            for id in remove {
                file.records.remove(&id);
                changed = true;
            }
            Ok((changed, changed))
        })
    }
}

fn task_state(task: &Value) -> Option<&str> {
    task.pointer("/status/state").and_then(Value::as_str)
}

pub fn is_terminal_state(state: &str) -> bool {
    matches!(
        state,
        "TASK_STATE_COMPLETED"
            | "TASK_STATE_FAILED"
            | "TASK_STATE_CANCELED"
            | "TASK_STATE_REJECTED"
    )
}

pub fn is_ready_state(state: &str) -> bool {
    is_terminal_state(state) || state == "TASK_STATE_INPUT_REQUIRED"
}

fn extract_interaction_id(task: &Value) -> Option<&str> {
    task.pointer("/status/message/parts")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|part| part.get("data"))
        .find_map(|data| data.get("interaction_id").and_then(Value::as_str))
}

/// 已经需要回调的 task 状态唯一键；终态只回一次，INPUT_REQUIRED 按交互 ID 区分多次审批。
pub fn ready_key(task: &Value) -> Option<String> {
    let task_id = task.get("id").and_then(Value::as_str)?;
    let state = task_state(task)?;
    if !is_ready_state(state) {
        return None;
    }
    let suffix = if state == "TASK_STATE_INPUT_REQUIRED" {
        extract_interaction_id(task)
            .or_else(|| task.pointer("/status/timestamp").and_then(Value::as_str))
            .unwrap_or("")
    } else {
        ""
    };
    Some(format!("{task_id}:{state}:{suffix}"))
}

fn session_accepts_prompt(session: &Value) -> bool {
    let activity = session
        .get("activity")
        .and_then(Value::as_str)
        .unwrap_or("idle");
    let pending = session
        .get("pending_interaction")
        .and_then(Value::as_str)
        .unwrap_or("none");
    activity != "turn" && pending == "none"
}

fn parts_summary(parts: Option<&Value>) -> Option<String> {
    let mut out = Vec::new();
    for part in parts?.as_array()? {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            if !text.is_empty() {
                out.push(text.to_string());
            }
        } else if let Some(data) = part.get("data") {
            if !data.is_null() {
                if let Ok(text) = serde_json::to_string(data) {
                    out.push(text);
                }
            }
        }
    }
    (!out.is_empty()).then(|| out.join("\n"))
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str("\n…（内容已截断，可用 get 查询完整结果）");
    out
}

pub fn render_callback_prompt(task_ref: &TaskRef, task: &Value) -> String {
    let state = task_state(task).unwrap_or("TASK_STATE_UNKNOWN");
    let task_ref_json = serde_json::to_string(task_ref).unwrap_or_default();
    let context_id = task
        .get("contextId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut text = format!(
        "[AgentPocket A2A 回调]\n远端任务状态：{state}\n节点：{}\n工作区：{}\n任务：{}\n上下文：{context_id}\n",
        task_ref.server, task_ref.workspace_id, task_ref.task_id
    );
    if state == "TASK_STATE_INPUT_REQUIRED" {
        text.push_str(
            "\n该任务正在等待审批或回答。请查看下面的完整交互内容并向用户确认（不要自行猜测审批），再通过 `agentpocket a2a respond --task-ref '...' --interaction-id '...' --response '...'` 回复，或在节点 Kimi Web 中处理。\n",
        );
    }
    let mut sections = Vec::new();
    if let Some(status) = parts_summary(task.pointer("/status/message/parts")) {
        sections.push(format!("状态消息：\n{status}"));
    }
    if let Some(artifacts) = task.get("artifacts").and_then(Value::as_array) {
        for artifact in artifacts {
            if let Some(summary) = parts_summary(artifact.get("parts")) {
                let name = artifact
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("result");
                sections.push(format!("结果 {name}：\n{summary}"));
            }
        }
    }
    if !sections.is_empty() {
        text.push('\n');
        text.push_str(&sections.join("\n\n"));
        text.push('\n');
    }
    text.push_str(&format!(
        "\n完整任务内容：agentpocket a2a get --task-ref '{task_ref_json}'\n"
    ));
    if is_terminal_state(state) {
        text.push_str(&format!(
            "如需继续追问：agentpocket a2a reply --task-ref '{task_ref_json}' --prompt \"...\"\n"
        ));
    }
    truncate_chars(&text, MAX_PROMPT_CHARS)
}

fn callback_prompt_id(record_id: &str, key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(record_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("a2a-callback-{hex}")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessOutcome {
    Delivered,
    AlreadyNotified,
    Deferred,
    NotReady,
    Missing,
}

impl ProcessOutcome {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::AlreadyNotified => "already_notified",
            Self::Deferred => "deferred",
            Self::NotReady => "not_ready",
            Self::Missing => "missing",
        }
    }
}

#[derive(Clone)]
pub struct CallbackManager {
    store: CallbackStore,
    config_dir: PathBuf,
    api: KimiWebApi,
    lock: Arc<Mutex<()>>,
    retrying: Arc<Mutex<HashSet<String>>>,
}

impl CallbackManager {
    pub fn new(store_path: PathBuf, config_dir: PathBuf, api: KimiWebApi) -> Self {
        Self {
            store: CallbackStore::new(store_path),
            config_dir,
            api,
            lock: Arc::new(Mutex::new(())),
            retrying: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn store(&self) -> &CallbackStore {
        &self.store
    }

    async fn process_record(
        &self,
        record_id: &str,
        task_hint: Option<TaskRef>,
    ) -> Result<ProcessOutcome, String> {
        let _guard = self.lock.lock().await;
        let Some(record) = self.store.lookup(record_id)? else {
            return Ok(ProcessOutcome::Missing);
        };
        let task_ref = match record.task_ref.clone() {
            Some(task_ref) => task_ref,
            None => {
                let Some(hint) = task_hint else {
                    return Ok(ProcessOutcome::NotReady);
                };
                self.store.attach_task(record_id, &hint)?;
                hint
            }
        };
        let ops = RealOps::load(self.config_dir.clone())?;
        let task = ops
            .call("get_task", json!({"task": task_ref}))
            .await
            .map_err(|error| format!("读取远端任务失败：{error}"))?;
        let Some(key) = ready_key(&task) else {
            return Ok(ProcessOutcome::NotReady);
        };
        if record.notified.iter().any(|value| value == &key) {
            return Ok(ProcessOutcome::AlreadyNotified);
        }
        if now_unix() - record.created_at < CALLBACK_DELIVERY_GRACE_SECONDS {
            return Ok(ProcessOutcome::Deferred);
        }
        let session = match self.api.get_session(&record.session_id).await {
            Ok(session) => session,
            Err(error) => {
                let _ = self.store.set_error(record_id, &error);
                return Err(format!("读取原 Kimi 会话失败：{error}"));
            }
        };
        if !session_accepts_prompt(&session) {
            return Ok(ProcessOutcome::Deferred);
        }
        let prompt_id = callback_prompt_id(&record.id, &key);
        let prompt = render_callback_prompt(&task_ref, &task);
        if let Err(error) = self
            .api
            .put_prompt(&record.session_id, &prompt_id, &prompt)
            .await
        {
            let message = format!("回调原会话失败：{error}");
            let _ = self.store.set_error(record_id, &message);
            return Err(message);
        }
        let state = task_state(&task).unwrap_or_default();
        if is_terminal_state(state) {
            self.store.remove(record_id)?;
        } else {
            self.store.mark_notified(record_id, &key)?;
        }
        println!(
            "[callback] 已回调原会话 {}：任务 {} {}",
            record.session_id, task_ref.task_id, state
        );
        Ok(ProcessOutcome::Delivered)
    }

    fn spawn_retry(&self, record_id: String) {
        let manager = self.clone();
        tokio::spawn(async move {
            if !manager.retrying.lock().await.insert(record_id.clone()) {
                return;
            }
            for _ in 0..MAX_RETRY_ATTEMPTS {
                tokio::time::sleep(RETRY_INTERVAL).await;
                match manager.process_record(&record_id, None).await {
                    Ok(ProcessOutcome::Deferred) => continue,
                    _ => break,
                }
            }
            manager.retrying.lock().await.remove(&record_id);
        });
    }

    pub async fn process_push(
        &self,
        record_id: &str,
        event: &Value,
    ) -> Result<ProcessOutcome, String> {
        let Some((task_id, _state)) = event_ready_status(event) else {
            return Ok(ProcessOutcome::NotReady);
        };
        let Some(record) = self.store.lookup(record_id)? else {
            return Ok(ProcessOutcome::Missing);
        };
        let task_hint = record.task_ref.clone().unwrap_or(TaskRef {
            server: record.server.clone(),
            workspace_id: record.workspace_id.clone(),
            task_id,
        });
        let outcome = self.process_record(record_id, Some(task_hint)).await?;
        if outcome == ProcessOutcome::Deferred {
            self.spawn_retry(record_id.to_string());
        }
        Ok(outcome)
    }

    pub async fn reconcile_once(&self) -> Result<(), String> {
        let records = self.store.list()?;
        for record in records {
            if record.task_ref.is_none() {
                continue;
            }
            match self.process_record(&record.id, None).await {
                Ok(ProcessOutcome::Deferred) => self.spawn_retry(record.id),
                Ok(_) => {}
                Err(error) => eprintln!("[callback] 任务 {} 回调未完成：{error}", record.id),
            }
        }
        Ok(())
    }
}

pub async fn run_reconcile_loop(manager: CallbackManager) {
    loop {
        if let Err(error) = manager.reconcile_once().await {
            eprintln!("[callback] 扫描未交付回调失败：{error}");
        }
        tokio::time::sleep(RECONCILE_INTERVAL).await;
    }
}

fn event_ready_status(event: &Value) -> Option<(String, String)> {
    let update = event.get("statusUpdate")?;
    let state = update.pointer("/status/state")?.as_str()?;
    if !is_ready_state(state) {
        return None;
    }
    let task_id = update.get("taskId")?.as_str()?.to_string();
    Some((task_id, state.to_string()))
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

async fn push_handler(
    State(manager): State<CallbackManager>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(event): Json<Value>,
) -> Response {
    let record = match manager.store().lookup(&id) {
        Ok(Some(record)) => record,
        Ok(None) => {
            return json_response(
                StatusCode::OK,
                json!({"ok": true, "ignored": "unknown"}),
            )
        }
        Err(error) => {
            return json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": error}))
        }
    };
    let token = headers
        .get("a2a-notification-token")
        .and_then(|value| value.to_str().ok());
    if token != Some(record.token.as_str()) {
        return json_response(StatusCode::FORBIDDEN, json!({"error": "invalid token"}));
    }
    match manager.process_push(&id, &event).await {
        Ok(outcome) => json_response(StatusCode::OK, json!({"ok": true, "outcome": outcome.as_str()})),
        Err(error) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"ok": false, "error": error}),
        ),
    }
}

pub fn router(manager: CallbackManager) -> Router {
    Router::new()
        .route("/agentpocket/v1/callbacks/{id}", post(push_handler))
        .with_state(manager)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(server: &str) -> CallbackRecord {
        CallbackRecord {
            id: "cb-1".into(),
            token: "tok".into(),
            server: server.into(),
            workspace_id: "wd_a".into(),
            session_id: "session-target".into(),
            task_ref: Some(TaskRef {
                server: server.into(),
                workspace_id: "wd_a".into(),
                task_id: "task-1".into(),
            }),
            notified: vec![],
            created_at: now_unix(),
            expires_at: now_unix() + CALLBACK_TTL_SECONDS,
            last_error: None,
        }
    }

    fn task(state: &str, interaction: Option<&str>) -> Value {
        let mut status = json!({"state": state, "timestamp": "2026-12-18T00:00:00Z"});
        if let Some(id) = interaction {
            status["message"] = json!({"parts": [{"data": {"interaction_id": id}}]});
        }
        json!({
            "id": "task-1",
            "contextId": "ctx-1",
            "status": status,
            "artifacts": [{"name": "result", "parts": [{"text": "A2A_OK"}]}]
        })
    }

    #[test]
    fn ready_keys_distinguish_terminal_and_repeated_interactions() {
        assert_eq!(
            ready_key(&task("TASK_STATE_COMPLETED", None)).as_deref(),
            Some("task-1:TASK_STATE_COMPLETED:")
        );
        assert_ne!(
            ready_key(&task("TASK_STATE_INPUT_REQUIRED", Some("approval-1"))),
            ready_key(&task("TASK_STATE_INPUT_REQUIRED", Some("approval-2")))
        );
        assert_eq!(ready_key(&task("TASK_STATE_WORKING", None)), None);
    }

    #[test]
    fn render_prompt_includes_state_result_and_task_ref() {
        let task_ref = TaskRef {
            server: "node-a".into(),
            workspace_id: "wd_a".into(),
            task_id: "task-1".into(),
        };
        let prompt = render_callback_prompt(&task_ref, &task("TASK_STATE_COMPLETED", None));
        assert!(prompt.contains("TASK_STATE_COMPLETED"));
        assert!(prompt.contains("A2A_OK"));
        assert!(prompt.contains("agentpocket a2a get --task-ref"));
        let prompt = render_callback_prompt(
            &task_ref,
            &task("TASK_STATE_INPUT_REQUIRED", Some("approval-1")),
        );
        assert!(prompt.contains("等待审批"));
        assert!(prompt.contains("approval-1"));
    }

    #[test]
    fn callback_prompt_id_is_deterministic_and_valid() {
        let first = callback_prompt_id("record-1", "task-1:TASK_STATE_COMPLETED:");
        let second = callback_prompt_id("record-1", "task-1:TASK_STATE_COMPLETED:");
        let other = callback_prompt_id("record-1", "task-1:TASK_STATE_FAILED:");
        assert_eq!(first, second);
        assert_ne!(first, other);
        assert!(first
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'));
        assert!(first.len() <= 128);
    }

    #[test]
    fn store_register_attach_and_suppress_for_sibling_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = CallbackStore::new(dir.path().join("a2a-callbacks.json"));
        let record = store
            .register("node-a", "wd_a", "session-target")
            .unwrap();
        let task_ref = TaskRef {
            server: "canonical-node".into(),
            workspace_id: "wd_a".into(),
            task_id: "task-1".into(),
        };
        store.attach_task(&record.id, &task_ref).unwrap();
        assert_eq!(store.lookup(&record.id).unwrap().unwrap().server, "canonical-node");
        let completed = task("TASK_STATE_COMPLETED", None);
        assert!(store
            .suppress_for_task("session-other", &task_ref, &completed)
            .unwrap()
            == false);
        assert!(store
            .suppress_for_task("session-target", &task_ref, &completed)
            .unwrap());
        assert!(store.lookup(&record.id).unwrap().is_none());
    }

    #[test]
    fn expired_records_are_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let store = CallbackStore::new(dir.path().join("a2a-callbacks.json"));
        let record = store.register("node-a", "wd_a", "session-target").unwrap();
        let mut file = CallbackFile::default();
        let mut expired = record;
        expired.expires_at = now_unix() - 1;
        file.records.insert(expired.id.clone(), expired);
        store.save_unlocked(&file).unwrap();
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn session_idle_check_blocks_running_and_pending_sessions() {
        assert!(session_accepts_prompt(&json!({})));
        assert!(session_accepts_prompt(&json!({"activity": "idle", "pending_interaction": "none"})));
        assert!(!session_accepts_prompt(
            &json!({"activity": "turn", "pending_interaction": "none"})
        ));
        assert!(!session_accepts_prompt(
            &json!({"activity": "idle", "pending_interaction": "approval"})
        ));
    }

    #[tokio::test]
    async fn push_route_rejects_bad_token_and_ignores_unknown_record() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let manager = CallbackManager::new(
            dir.path().join("a2a-callbacks.json"),
            dir.path().to_path_buf(),
            KimiWebApi::new("http://127.0.0.1:1", None),
        );
        let record = manager
            .store()
            .register("node-a", "wd_a", "session-target")
            .unwrap();
        let app = router(manager);
        let event = json!({"statusUpdate": {
            "taskId": "task-1",
            "status": {"state": "TASK_STATE_COMPLETED"}
        }});
        let request = |uri: &str, token: &str| {
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .header("a2a-notification-token", token)
                .body(Body::from(event.to_string()))
                .unwrap()
        };

        let response = app
            .clone()
            .oneshot(request("/agentpocket/v1/callbacks/missing", "nope"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .oneshot(request(
                &format!("/agentpocket/v1/callbacks/{}", record.id),
                "wrong-token",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}
