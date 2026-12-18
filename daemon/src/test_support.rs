//! A2A 组件共用的测试夹具与 Kimi Web 模拟服务（仅测试构建）。
//!
//! 每个夹具拥有一个 Axum 模拟服务、一个 `A2aStore::memory()` 和被测组件。
//! `MockKimi` 用符号名（如 "new-prompt"）声明 prompt/turn，PUT 到达时把
//! daemon 生成的真实 prompt ID 绑定回符号引用，从而支持「关联只认当前
//! prompt/turn」的测试。

#![allow(dead_code)]

use crate::{
    a2a_executor::{KimiExecutor, INTERACTION_RESPONSE_URN},
    a2a_handler::A2aHandler,
    a2a_push_store::A2aPushStore,
    a2a_store::A2aStore,
    a2a_types::Workspace,
    kimi_web_api::KimiWebApi,
};
use a2a::*;
use a2a_server::{
    middleware::ServiceParams, AgentExecutor, DefaultRequestHandler, ExecutorContext,
    RequestHandler,
};
use axum::{
    extract::{Path, State},
    routing::{get, post, put},
    Json, Router,
};
use futures::{
    stream::{self, BoxStream},
    StreamExt,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

/// 收集后的事件序列（执行器流中的错误项已在此展开为 panic）。
pub type Events = Vec<StreamResponse>;

const STABLE_TIMEOUT: Duration = Duration::from_millis(400);
const TERMINAL_TIMEOUT: Duration = Duration::from_secs(5);
const EXECUTOR_POLL_INTERVAL: Duration = Duration::from_millis(15);

// ---------------------------------------------------------------------------
// 事件断言
// ---------------------------------------------------------------------------

pub fn is_submitted(event: &StreamResponse) -> bool {
    matches!(event, StreamResponse::StatusUpdate(e) if e.status.state == TaskState::Submitted)
}

pub fn is_working(event: &StreamResponse) -> bool {
    matches!(event, StreamResponse::StatusUpdate(e) if e.status.state == TaskState::Working)
}

pub fn is_completed(event: &StreamResponse) -> bool {
    matches!(event, StreamResponse::StatusUpdate(e) if e.status.state == TaskState::Completed)
}

pub fn is_failed(event: &StreamResponse) -> bool {
    matches!(event, StreamResponse::StatusUpdate(e) if e.status.state == TaskState::Failed)
}

pub fn is_input_required(event: &StreamResponse) -> bool {
    matches!(event, StreamResponse::StatusUpdate(e) if e.status.state == TaskState::InputRequired)
}

pub fn is_artifact_with_text(text: &str) -> impl Fn(&StreamResponse) -> bool + '_ {
    move |event| {
        matches!(event, StreamResponse::ArtifactUpdate(e)
            if e.artifact.parts.iter().any(|p| p.as_text() == Some(text)))
    }
}

// ---------------------------------------------------------------------------
// 请求构造与通用 helper
// ---------------------------------------------------------------------------

/// 新任务发送请求：return_immediately=Some(true)，其余配置字段全部为 None。
pub fn send_request(tenant: &str, message_id: &str, text: &str) -> SendMessageRequest {
    let mut message = Message::new(Role::User, vec![Part::text(text)]);
    message.message_id = message_id.into();
    SendMessageRequest {
        message,
        tenant: Some(tenant.into()),
        metadata: None,
        configuration: Some(SendMessageConfiguration {
            accepted_output_modes: None,
            task_push_notification_config: None,
            history_length: None,
            return_immediately: Some(true),
        }),
    }
}

pub fn task_id(task: Task) -> String {
    task.id
}

pub fn workspace(id: &str, name: &str) -> Workspace {
    Workspace {
        id: id.into(),
        root: format!("/srv/{name}"),
        name: name.into(),
        kind: "git".into(),
        additional_dirs: vec![],
        session_count: 0,
        last_opened_at: None,
    }
}

// ---------------------------------------------------------------------------
// EchoExecutor：一个文本 Artifact + Completed，记录调用次数
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
pub struct EchoExecutor {
    pub calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl AgentExecutor for EchoExecutor {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let artifact = StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
            task_id: ctx.task_id.clone(),
            context_id: ctx.context_id.clone(),
            artifact: Artifact {
                artifact_id: format!("{}-echo", ctx.task_id),
                name: Some("echo".into()),
                description: None,
                parts: vec![Part::text("echo")],
                metadata: None,
                extensions: None,
            },
            append: None,
            last_chunk: Some(true),
            metadata: None,
        });
        let done = StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
            task_id: ctx.task_id,
            context_id: ctx.context_id,
            status: TaskStatus {
                state: TaskState::Completed,
                message: None,
                timestamp: Some(chrono::Utc::now()),
            },
            metadata: None,
        });
        stream::iter([Ok(artifact), Ok(done)]).boxed()
    }

    fn cancel(
        &self,
        _ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        stream::empty().boxed()
    }
}

// ---------------------------------------------------------------------------
// MockKimi：Axum 版 Kimi Web 模拟服务
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub body: Value,
}

#[derive(Clone)]
struct Acceptance {
    symbolic: String,
    turn_id: Option<String>,
    status: String,
}

#[derive(Clone)]
struct StoredPrompt {
    user_message_id: String,
    status: String,
    turn_id: Option<String>,
    content: Vec<Value>,
}

#[derive(Default)]
struct MockState {
    turns: Vec<Value>,
    prompts: HashMap<String, StoredPrompt>,
    aliases: HashMap<String, String>,
    pending_acceptance: Option<Acceptance>,
    interactions: Vec<Value>,
    models: Vec<String>,
    workspaces: Vec<Value>,
    requests: Vec<RecordedRequest>,
    sessions_created: u64,
    deleted_sessions: std::collections::HashSet<String>,
    cancel_refused: bool,
}

#[derive(Clone)]
pub struct MockKimi {
    state: Arc<Mutex<MockState>>,
    url: String,
}

impl MockKimi {
    pub async fn new() -> Self {
        let kimi = Self {
            state: Arc::new(Mutex::new(MockState {
                models: vec!["kimi-code/k3".to_string()],
                ..MockState::default()
            })),
            url: String::new(),
        };
        let router = Router::new()
            .route(
                "/api/v1/sessions",
                post(
                    |State(k): State<MockKimi>, Json(body): Json<Value>| async move {
                        Json(k.create_session(body))
                    },
                ),
            )
            .route(
                "/api/v1/models",
                get(|State(k): State<MockKimi>| async move { Json(k.models()) }),
            )
            .route(
                "/api/v1/workspaces",
                get(|State(k): State<MockKimi>| async move { Json(k.workspaces()) }),
            )
            .route(
                "/api/v1/sessions/{session}",
                get(
                    |State(k): State<MockKimi>, Path(session): Path<String>| async move {
                        Json(k.get_session(&session))
                    },
                )
                // axum 路径参数匹配整段，`:cancel` 动作后缀按整段捕获后剥掉
                .post(
                    |State(k): State<MockKimi>,
                     Path(session): Path<String>,
                     Json(body): Json<Value>| async move {
                        Json(k.post_session(&session, body))
                    },
                ),
            )
            .route(
                "/api/v1/sessions/{session}/prompts/{prompt}",
                put(
                    |State(k): State<MockKimi>,
                     Path((session, prompt)): Path<(String, String)>,
                     Json(body): Json<Value>| async move {
                        Json(k.accept_prompt(&session, &prompt, body))
                    },
                ),
            )
            .route(
                "/api/v1/sessions/{session}/prompts",
                get(
                    |State(k): State<MockKimi>, Path(session): Path<String>| async move {
                        Json(k.list_prompts(&session))
                    },
                ),
            )
            .route(
                "/api/v1/sessions/{session}/agents/main/turns",
                get(
                    |State(k): State<MockKimi>, Path(session): Path<String>| async move {
                        Json(k.list_turns(&session))
                    },
                ),
            )
            .route(
                "/api/v1/sessions/{session}/interactions",
                get(
                    |State(k): State<MockKimi>, Path(session): Path<String>| async move {
                        Json(k.list_interactions(&session))
                    },
                ),
            )
            .route(
                "/api/v1/sessions/{session}/interactions/{interaction}",
                post(
                    |State(k): State<MockKimi>,
                     Path((session, interaction)): Path<(String, String)>,
                     Json(body): Json<Value>| async move {
                        Json(k.respond_interaction(&session, &interaction, body))
                    },
                ),
            )
            .with_state(kimi.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self { url, ..kimi }
    }

    pub fn url(&self) -> String {
        self.url.clone()
    }

    fn record(&self, method: &str, path: String, body: Value) {
        self.state.lock().unwrap().requests.push(RecordedRequest {
            method: method.to_string(),
            path,
            body,
        });
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.state.lock().unwrap().requests.clone()
    }

    pub fn request_count(&self) -> usize {
        self.state.lock().unwrap().requests.len()
    }

    pub fn set_models(&self, models: &[&str]) {
        self.state.lock().unwrap().models = models.iter().map(|m| m.to_string()).collect();
    }

    /// 声明服务端可见的 workspace 列表（A2A 卡片路由据此动态生成卡片）。
    pub fn set_workspaces(&self, workspaces: Vec<Value>) {
        self.state.lock().unwrap().workspaces = workspaces;
    }

    pub fn enqueue_turn(&self, turn: Value) {
        self.state.lock().unwrap().turns.push(turn);
    }

    /// 下一个 PUT prompt 以给定 turn ID 和状态被接受。
    pub async fn set_prompt_acceptance(&self, symbolic: &str, turn_id: &str, status: &str) {
        self.state.lock().unwrap().pending_acceptance = Some(Acceptance {
            symbolic: symbolic.to_string(),
            turn_id: Some(turn_id.to_string()),
            status: status.to_string(),
        });
    }

    /// 下一个 PUT prompt 被接受但服务端尚未分配 turn ID。
    pub async fn set_prompt_acceptance_without_turn(&self, symbolic: &str, status: &str) {
        self.state.lock().unwrap().pending_acceptance = Some(Acceptance {
            symbolic: symbolic.to_string(),
            turn_id: None,
            status: status.to_string(),
        });
    }

    /// 声明一个已完成的 prompt：接受时分配 turn，且对应 turn 已成功结束。
    pub async fn complete_prompt(&self, symbolic: &str, turn_id: &str, text: &str) {
        self.set_prompt_acceptance(symbolic, turn_id, "running")
            .await;
        self.finish_turn(symbolic, turn_id, text);
    }

    /// 声明某 prompt 的 turn 已成功结束（prompt 须已通过 PUT 或 seed_prompt 存在）。
    pub fn finish_turn(&self, symbolic: &str, turn_id: &str, text: &str) {
        self.enqueue_turn(json!({
            "turn_id": turn_id,
            "outcome": "completed",
            "error": null,
            "items": [
                {"type": "user_message", "item_id": format!("um-{symbolic}"), "prompt_ids": [symbolic]},
                {"type": "assistant_message", "text": text}
            ],
        }));
    }

    pub fn enqueue_interaction(&self, interaction: Value) {
        self.state.lock().unwrap().interactions.push(interaction);
    }

    /// 声明一个待处理的审批交互（已核实的 approval 形状）。
    pub fn pending_approval(&self, interaction_id: &str, tool_name: &str, command: &str) {
        self.enqueue_interaction(json!({
            "interaction_id": interaction_id,
            "agent_id": "main",
            "tool_call_id": format!("tc-{interaction_id}"),
            "kind": "approval",
            "request": {
                "tool_name": tool_name,
                "action": "run",
                "tool_input_display": {"command": command},
                "expires_at": null
            }
        }));
    }

    /// 服务端已保存的 prompt（恢复探测 active/queued 用），不经过 PUT。
    pub fn seed_prompt(&self, prompt_id: &str, text: &str, status: &str) {
        self.state.lock().unwrap().prompts.insert(
            prompt_id.to_string(),
            StoredPrompt {
                user_message_id: format!("um-{prompt_id}"),
                status: status.to_string(),
                turn_id: None,
                content: vec![json!({"type": "text", "text": text})],
            },
        );
    }

    /// 会话被删除：get_session 返回非零错误码。
    pub fn delete_session(&self, session_id: &str) {
        self.state
            .lock()
            .unwrap()
            .deleted_sessions
            .insert(session_id.to_string());
    }

    /// :cancel 返回 cancelled=false（服务端拒绝取消）。
    pub fn refuse_cancel(&self) {
        self.state.lock().unwrap().cancel_refused = true;
    }

    pub fn put_prompt_count(&self) -> usize {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| r.method == "PUT")
            .count()
    }

    pub fn session_count(&self) -> u64 {
        self.state.lock().unwrap().sessions_created
    }

    /// 直接撤下一个待处理交互（模拟客户端在 Kimi 侧自行解决）。
    pub fn resolve_interaction(&self, interaction_id: &str) {
        self.state
            .lock()
            .unwrap()
            .interactions
            .retain(|i| i["interaction_id"].as_str() != Some(interaction_id));
    }

    /// 记录到的交互响应请求体（POST /interactions/{id}）。
    pub fn interaction_response(&self, interaction_id: &str) -> Option<Value> {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .find(|r| {
                r.method == "POST" && r.path.ends_with(&format!("/interactions/{interaction_id}"))
            })
            .map(|r| r.body.clone())
    }

    /// 等待直到 PUT prompt 请求数达到 expected（带超时）。
    pub async fn wait_for_put_prompts(&self, expected: usize) {
        for _ in 0..400 {
            if self.put_prompt_count() >= expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!(
            "expected {expected} PUT prompt requests, got {}",
            self.put_prompt_count()
        );
    }

    /// 更新已提交 prompt 的服务端状态（如 queued → running）。
    /// PUT 尚未到达时等待 alias 绑定出现。
    pub async fn set_prompt_status(&self, symbolic: &str, status: &str) {
        for _ in 0..200 {
            let real = self.state.lock().unwrap().aliases.get(symbolic).cloned();
            if let Some(real) = real {
                if let Some(prompt) = self.state.lock().unwrap().prompts.get_mut(&real) {
                    prompt.status = status.to_string();
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("prompt {symbolic} was never submitted to the mock");
    }

    fn create_session(&self, body: Value) -> Value {
        self.record("POST", "/api/v1/sessions".to_string(), body);
        let mut state = self.state.lock().unwrap();
        state.sessions_created += 1;
        let id = format!("session-{}", state.sessions_created);
        let workspace_id = state.requests.last().unwrap().body["workspace_id"].clone();
        json!({"code": 0, "msg": "ok", "data": {"id": id, "workspace_id": workspace_id}})
    }

    fn get_session(&self, session: &str) -> Value {
        self.record("GET", format!("/api/v1/sessions/{session}"), Value::Null);
        if self
            .state
            .lock()
            .unwrap()
            .deleted_sessions
            .contains(session)
        {
            return json!({"code": 40401, "msg": "session not found", "data": null});
        }
        json!({"code": 0, "msg": "ok", "data": {"id": session, "workspace_id": "wd_test"}})
    }

    fn models(&self) -> Value {
        self.record("GET", "/api/v1/models".to_string(), Value::Null);
        let items: Vec<Value> = self
            .state
            .lock()
            .unwrap()
            .models
            .iter()
            .map(|m| json!({"model": m}))
            .collect();
        json!({"code": 0, "msg": "ok", "data": {"items": items}})
    }

    fn workspaces(&self) -> Value {
        self.record("GET", "/api/v1/workspaces".to_string(), Value::Null);
        let workspaces = self.state.lock().unwrap().workspaces.clone();
        json!({"code": 0, "msg": "ok", "data": {"items": workspaces, "total": workspaces.len()}})
    }

    fn accept_prompt(&self, session: &str, prompt_id: &str, body: Value) -> Value {
        self.record(
            "PUT",
            format!("/api/v1/sessions/{session}/prompts/{prompt_id}"),
            body.clone(),
        );
        let mut state = self.state.lock().unwrap();
        // 与真实服务端一致：已存在的 prompt ID 报 PromptIdConflict，不覆盖
        if state.prompts.contains_key(prompt_id) {
            return json!({"code": 40901, "msg": format!("ErrorPromptIdConflict: prompt {prompt_id} already exists"), "data": null});
        }
        let acceptance = state.pending_acceptance.take().unwrap_or(Acceptance {
            symbolic: prompt_id.to_string(),
            turn_id: None,
            status: "running".to_string(),
        });
        let user_message_id = format!("um-{}", acceptance.symbolic);
        let content = body["content"].as_array().cloned().unwrap_or_default();
        state
            .aliases
            .insert(acceptance.symbolic.clone(), prompt_id.to_string());
        state.prompts.insert(
            prompt_id.to_string(),
            StoredPrompt {
                user_message_id: user_message_id.clone(),
                status: acceptance.status.clone(),
                turn_id: acceptance.turn_id.clone(),
                content,
            },
        );
        json!({"code": 0, "msg": "ok", "data": {
            "prompt_id": prompt_id,
            "user_message_id": user_message_id,
            "status": acceptance.status,
            "accepted_as": "new",
            "turn_id": acceptance.turn_id,
        }})
    }

    fn list_prompts(&self, session: &str) -> Value {
        self.record(
            "GET",
            format!("/api/v1/sessions/{session}/prompts"),
            Value::Null,
        );
        let state = self.state.lock().unwrap();
        // 已核实 API：active（可空）+ queued 数组，均带 prompt_id 与状态
        let mut active = Value::Null;
        let mut queued = Vec::new();
        for (id, prompt) in &state.prompts {
            let entry = json!({
                "prompt_id": id,
                "status": prompt.status,
                "content": prompt.content,
                "user_message_id": prompt.user_message_id,
                "turn_id": prompt.turn_id,
            });
            if prompt.status == "queued" {
                queued.push(entry);
            } else if active.is_null() {
                active = entry;
            }
        }
        json!({"code": 0, "msg": "ok", "data": {"active": active, "queued": queued}})
    }

    fn list_turns(&self, session: &str) -> Value {
        self.record(
            "GET",
            format!("/api/v1/sessions/{session}/agents/main/turns"),
            Value::Null,
        );
        let state = self.state.lock().unwrap();
        // 已核实 API：data.turns；符号 prompt 引用在读时解析为真实 ID
        let mut turns = state.turns.clone();
        for turn in &mut turns {
            if let Some(items) = turn["items"].as_array_mut() {
                for item in items {
                    if item["type"].as_str() != Some("user_message") {
                        continue;
                    }
                    if let Some(prompt_ids) = item["prompt_ids"].as_array_mut() {
                        for prompt_id in prompt_ids {
                            if let Some(real) =
                                prompt_id.as_str().and_then(|p| state.aliases.get(p))
                            {
                                *prompt_id = json!(real);
                            }
                        }
                    }
                }
            }
        }
        json!({"code": 0, "msg": "ok", "data": {"turns": turns}})
    }

    fn list_interactions(&self, session: &str) -> Value {
        self.record(
            "GET",
            format!("/api/v1/sessions/{session}/interactions"),
            Value::Null,
        );
        let interactions = self.state.lock().unwrap().interactions.clone();
        json!({"code": 0, "msg": "ok", "data": {"items": interactions}})
    }

    fn respond_interaction(&self, session: &str, interaction: &str, body: Value) -> Value {
        self.record(
            "POST",
            format!("/api/v1/sessions/{session}/interactions/{interaction}"),
            body,
        );
        let mut state = self.state.lock().unwrap();
        let before = state.interactions.len();
        state
            .interactions
            .retain(|i| i["interaction_id"].as_str() != Some(interaction));
        if state.interactions.len() == before {
            return json!({"code": 40401, "msg": "interaction not found", "data": null});
        }
        json!({"code": 0, "msg": "ok", "data": {"outcome": "resolved"}})
    }

    fn post_session(&self, session: &str, body: Value) -> Value {
        if let Some(session_id) = session.strip_suffix(":cancel") {
            self.record(
                "POST",
                format!("/api/v1/sessions/{session_id}:cancel"),
                body,
            );
            let cancelled = !self.state.lock().unwrap().cancel_refused;
            return json!({"code": 0, "msg": "ok", "data": {"cancelled": cancelled}});
        }
        json!({"code": 40401, "msg": "not found", "data": null})
    }
}

// ---------------------------------------------------------------------------
// ExecutorFixture：KimiExecutor + MockKimi + 内存存储
// ---------------------------------------------------------------------------

pub struct ExecutorFixture {
    pub kimi: MockKimi,
    pub store: A2aStore,
    pub executor: KimiExecutor,
    pub handler: A2aHandler,
    pub api: KimiWebApi,
    pub tenant: String,
}

impl ExecutorFixture {
    pub async fn new() -> Self {
        Self::build(None, &["kimi-code/k3"]).await
    }

    /// default_model 为执行器默认模型；models 为模拟服务端模型列表。
    pub async fn with_model_config(default_model: Option<&str>, models: &[&str]) -> Self {
        Self::build(default_model, models).await
    }

    async fn build(default_model: Option<&str>, models: &[&str]) -> Self {
        let kimi = MockKimi::new().await;
        kimi.set_models(models);
        let store = A2aStore::memory();
        let api = KimiWebApi::new(&kimi.url(), None);
        let executor = KimiExecutor::new(
            api.clone(),
            store.clone(),
            default_model.map(str::to_string),
            "manual".to_string(),
        )
        .with_poll_interval(EXECUTOR_POLL_INTERVAL);
        let handler = A2aHandler::new(
            DefaultRequestHandler::new(executor.clone(), store.clone()),
            store.clone(),
            api.clone(),
        );
        Self {
            kimi,
            store,
            executor,
            handler,
            api,
            tenant: "wd_test".to_string(),
        }
    }

    pub fn execute(
        &self,
        task_id: &str,
        context_id: &str,
        text: &str,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        self.execute_with_metadata(task_id, context_id, text, None)
    }

    pub fn execute_with_metadata(
        &self,
        task_id: &str,
        context_id: &str,
        text: &str,
        metadata: Option<HashMap<String, Value>>,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let ctx = ExecutorContext {
            message: Some(Message::new(Role::User, vec![Part::text(text)])),
            task_id: task_id.to_string(),
            stored_task: None,
            context_id: context_id.to_string(),
            metadata,
            user: None,
            service_params: ServiceParams::new(),
            tenant: Some(self.tenant.clone()),
        };
        self.executor.execute(ctx)
    }

    /// 收集事件直到流在 STABLE_TIMEOUT 内不再产出（任务未终态）。
    pub async fn execute_until_stable(
        &self,
        task_id: &str,
        context_id: &str,
        text: &str,
    ) -> Events {
        let mut stream = self.execute(task_id, context_id, text);
        let mut events = Vec::new();
        while let Ok(Some(event)) = tokio::time::timeout(STABLE_TIMEOUT, stream.next()).await {
            events.push(event.expect("executor stream error"));
        }
        events
    }

    /// 收集事件直到流结束（终态或等待输入后执行器返回）。
    pub async fn execute_until_terminal(
        &self,
        task_id: &str,
        context_id: &str,
        text: &str,
    ) -> Events {
        let mut stream = self.execute(task_id, context_id, text);
        let mut events = Vec::new();
        while let Some(event) = tokio::time::timeout(TERMINAL_TIMEOUT, stream.next())
            .await
            .expect("executor stream did not terminate")
        {
            events.push(event.expect("executor stream error"));
        }
        events
    }

    /// 驱动首轮执行直到出现 InputRequired（交互等待）且执行流结束。
    pub async fn execute_until_input_required(
        &self,
        task_id: &str,
        context_id: &str,
        text: &str,
    ) -> Events {
        let events = self.execute_until_terminal(task_id, context_id, text).await;
        assert!(
            events.iter().any(is_input_required),
            "expected an input-required event: {events:?}"
        );
        events
    }

    /// 以带 urn:agentpocket:interactions:1 标记的 Data Part 续跑任务
    /// （结构化交互响应）。收集到流静默为止：续跑可能结束（交互解决后
    /// turn 立即终态）也可能继续轮询。
    pub async fn continue_with_data(&self, task_id: &str, context_id: &str, data: Value) -> Events {
        let mut message = Message::new(Role::User, vec![Part::data(data)]);
        message.task_id = Some(task_id.to_string());
        message.context_id = Some(context_id.to_string());
        message.extensions = Some(vec![INTERACTION_RESPONSE_URN.to_string()]);
        let ctx = ExecutorContext {
            message: Some(message),
            task_id: task_id.to_string(),
            stored_task: None,
            context_id: context_id.to_string(),
            metadata: None,
            user: None,
            service_params: ServiceParams::new(),
            tenant: Some(self.tenant.clone()),
        };
        let mut stream = self.executor.execute(ctx);
        let mut events = Vec::new();
        while let Ok(Some(event)) = tokio::time::timeout(STABLE_TIMEOUT, stream.next()).await {
            events.push(event.expect("executor stream error"));
        }
        events
    }

    /// 直接调用执行器的 cancel（官方 handler 在 begin_cancel 之后调用它）。
    pub async fn cancel(
        &self,
        task_id: &str,
        context_id: &str,
    ) -> Vec<Result<StreamResponse, A2AError>> {
        let ctx = ExecutorContext {
            message: None,
            task_id: task_id.to_string(),
            stored_task: None,
            context_id: context_id.to_string(),
            metadata: None,
            user: None,
            service_params: ServiceParams::new(),
            tenant: Some(self.tenant.clone()),
        };
        self.executor.cancel(ctx).collect().await
    }
}

// ---------------------------------------------------------------------------
// HandlerFixture：A2aHandler（官方 DefaultRequestHandler + EchoExecutor）
// ---------------------------------------------------------------------------

pub struct HandlerFixture {
    pub handler: A2aHandler,
    pub store: A2aStore,
    pub kimi: MockKimi,
    pub echo: EchoExecutor,
    pub params: ServiceParams,
}

impl HandlerFixture {
    pub async fn new() -> Self {
        let kimi = MockKimi::new().await;
        let store = A2aStore::memory();
        let echo = EchoExecutor::default();
        let inner = DefaultRequestHandler::new(echo.clone(), store.clone())
            .with_push_config_store(A2aPushStore::memory());
        let handler = A2aHandler::new(inner, store.clone(), KimiWebApi::new(&kimi.url(), None));
        Self {
            handler,
            store,
            kimi,
            echo,
            params: ServiceParams::new(),
        }
    }

    pub async fn send(&self, req: SendMessageRequest) -> Result<Task, A2AError> {
        match self.handler.send_message(&self.params, req).await? {
            SendMessageResponse::Task(task) => Ok(task),
            other => panic!("expected task: {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// ServerFixture / ClientFixture / McpFixture
// ---------------------------------------------------------------------------
// ServerFixture 已接入真实 A2A 服务装配；ClientFixture / McpFixture 的
// 被测组件（远程客户端）由后续任务实现。

// ---------------------------------------------------------------------------
// ServerFixture：真实 A2A HTTP 服务（官方 JSON-RPC + REST 绑定）+ 官方客户端
// ---------------------------------------------------------------------------

/// 回环 webhook 接收器：记录推送通知体。
pub struct WebhookReceiver {
    url: String,
    rx: tokio::sync::mpsc::UnboundedReceiver<Value>,
}

const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(10);

impl WebhookReceiver {
    pub fn url(&self) -> String {
        self.url.clone()
    }

    pub async fn next_notification(&mut self) -> Value {
        tokio::time::timeout(WEBHOOK_TIMEOUT, self.rx.recv())
            .await
            .expect("webhook notification timed out")
            .expect("webhook channel closed")
    }

    /// 等到目标任务 TASK_STATE_COMPLETED 的推送（跳过中间的进度通知）。
    pub async fn wait_for_completed(&mut self, task_id: &str) -> Value {
        let deadline = std::time::Instant::now() + WEBHOOK_TIMEOUT;
        loop {
            let notification = self.next_notification().await;
            if notification["statusUpdate"]["taskId"].as_str() == Some(task_id)
                && notification["statusUpdate"]["status"]["state"].as_str()
                    == Some("TASK_STATE_COMPLETED")
            {
                return notification;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no completion push for {task_id}: {notification}"
            );
        }
    }
}

async fn spawn_webhook_receiver() -> WebhookReceiver {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        "/hook",
        post(move |Json(body): Json<Value>| {
            let tx = tx.clone();
            async move {
                let _ = tx.send(body);
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    WebhookReceiver { url, rx }
}

pub struct ServerFixture {
    pub kimi: MockKimi,
    pub store: A2aStore,
    pub push_store: A2aPushStore,
    pub client: a2a_client::A2AClient<a2a_client::jsonrpc::JsonRpcTransport>,
    pub rest_client: a2a_client::A2AClient<a2a_client::rest::RestTransport>,
    pub tenant: String,
    handle: crate::a2a_server::A2aHandle,
    _dir: tempfile::TempDir,
}

impl ServerFixture {
    pub async fn start() -> Self {
        Self::start_seeded(|_| async {}).await
    }

    /// 启动完整 A2A 服务（临时目录持久化存储、validate_urls=false 的推送
    /// 发送器——仅限测试 webhook 在回环）。`seed` 在服务启动前写入崩溃现场。
    /// 整个启动包在超时内：恢复仍在运行的 prompt 绝不允许阻塞启动。
    pub async fn start_seeded<F, Fut>(seed: F) -> Self
    where
        F: FnOnce(A2aStore) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let kimi = MockKimi::new().await;
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("a2a-tasks.json");
        let push_store_path = dir.path().join("a2a-push.json");
        let store = A2aStore::open(&store_path).unwrap();
        let push_store = A2aPushStore::open(&push_store_path).unwrap();
        seed(store.clone()).await;
        let ctx = crate::a2a_server::A2aContext {
            api: KimiWebApi::new(&kimi.url(), None),
            store_path: store_path.clone(),
            push_store_path: push_store_path.clone(),
            default_model: None,
            permission_mode: "manual".to_string(),
            public_base_url: "http://127.0.0.1:48721".to_string(),
            push_sender: Some(a2a_server::HttpPushSender::new(Some(
                a2a_server::HttpPushSenderConfig {
                    validate_urls: false,
                    ..Default::default()
                },
            ))),
            extensions: None,
            stores: Some(crate::a2a_server::OpenedStores {
                tasks: store.clone(),
                push: push_store.clone(),
            }),
            callbacks: None,
        };
        let handle =
            tokio::time::timeout(Duration::from_secs(10), crate::a2a_server::start(ctx, 0))
                .await
                .expect("a2a server startup blocked (recovery must run in the background)")
                .unwrap();
        let base = format!("http://127.0.0.1:{}", handle.port());
        let http = a2a_client::default_reqwest_client(None).unwrap();
        let client = a2a_client::A2AClient::new(a2a_client::jsonrpc::JsonRpcTransport::new(
            http.clone(),
            format!("{base}/a2a/v1"),
        ));
        let rest_client = a2a_client::A2AClient::new(a2a_client::rest::RestTransport::new(
            http,
            format!("{base}/a2a/rest"),
        ));
        Self {
            kimi,
            store,
            push_store,
            client,
            rest_client,
            tenant: "wd_a".to_string(),
            handle,
            _dir: dir,
        }
    }

    pub fn port(&self) -> u16 {
        self.handle.port()
    }

    pub async fn shutdown(self) {
        self.handle.shutdown().await;
    }

    pub async fn webhook_receiver(&self) -> WebhookReceiver {
        spawn_webhook_receiver().await
    }

    /// 直接写入推送配置存储：回环 webhook URL 过不了注册时的 SSRF 校验，
    /// 只有测试才允许（发送器同样以官方 validate_urls=false 开关装配）。
    pub async fn create_push_config(&self, task_id: &str, url: &str) {
        use a2a_server::PushConfigStore;
        self.push_store
            .save(TaskPushNotificationConfig {
                task_id: task_id.into(),
                url: url.into(),
                id: None,
                token: None,
                authentication: None,
                tenant: Some(self.tenant.clone()),
            })
            .await
            .unwrap();
    }
}

pub struct ClientFixture {
    pub kimi: MockKimi,
    pub store: A2aStore,
}

impl ClientFixture {
    pub async fn new() -> Self {
        Self {
            kimi: MockKimi::new().await,
            store: A2aStore::memory(),
        }
    }
}

pub struct McpFixture {
    pub kimi: MockKimi,
    pub store: A2aStore,
}

impl McpFixture {
    pub async fn new() -> Self {
        Self {
            kimi: MockKimi::new().await,
            store: A2aStore::memory(),
        }
    }
}
