//! A2A 组件共用的测试夹具与 Kimi Web 模拟服务（仅测试构建）。
//!
//! 每个夹具拥有一个 Axum 模拟服务、一个 `A2aStore::memory()` 和被测组件。
//! `MockKimi` 用符号名（如 "new-prompt"）声明 prompt/turn，PUT 到达时把
//! daemon 生成的真实 prompt ID 绑定回符号引用，从而支持「关联只认当前
//! prompt/turn」的测试。

#![allow(dead_code)]

use crate::{
    a2a_executor::KimiExecutor, a2a_handler::A2aHandler, a2a_push_store::A2aPushStore,
    a2a_store::A2aStore, a2a_types::Workspace, kimi_web_api::KimiWebApi,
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
}

#[derive(Default)]
struct MockState {
    turns: Vec<Value>,
    prompts: HashMap<String, StoredPrompt>,
    aliases: HashMap<String, String>,
    pending_acceptance: Option<Acceptance>,
    interactions: Vec<Value>,
    models: Vec<String>,
    requests: Vec<RecordedRequest>,
    sessions_created: u64,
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
                "/api/v1/sessions/{session}",
                get(
                    |State(k): State<MockKimi>, Path(session): Path<String>| async move {
                        Json(k.get_session(&session))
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

    fn accept_prompt(&self, session: &str, prompt_id: &str, body: Value) -> Value {
        self.record(
            "PUT",
            format!("/api/v1/sessions/{session}/prompts/{prompt_id}"),
            body,
        );
        let mut state = self.state.lock().unwrap();
        let acceptance = state.pending_acceptance.take().unwrap_or(Acceptance {
            symbolic: prompt_id.to_string(),
            turn_id: None,
            status: "running".to_string(),
        });
        let user_message_id = format!("um-{}", acceptance.symbolic);
        state
            .aliases
            .insert(acceptance.symbolic.clone(), prompt_id.to_string());
        state.prompts.insert(
            prompt_id.to_string(),
            StoredPrompt {
                user_message_id: user_message_id.clone(),
                status: acceptance.status.clone(),
                turn_id: acceptance.turn_id.clone(),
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
            let entry = json!({"prompt_id": id, "status": prompt.status});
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
}

// ---------------------------------------------------------------------------
// ExecutorFixture：KimiExecutor + MockKimi + 内存存储
// ---------------------------------------------------------------------------

pub struct ExecutorFixture {
    pub kimi: MockKimi,
    pub store: A2aStore,
    pub executor: KimiExecutor,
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
        let executor = KimiExecutor::new(
            KimiWebApi::new(&kimi.url(), None),
            store.clone(),
            default_model.map(str::to_string),
        )
        .with_poll_interval(EXECUTOR_POLL_INTERVAL);
        Self {
            kimi,
            store,
            executor,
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
// 这些夹具的被测组件（A2A 服务装配、远程客户端、MCP 工具面）由后续任务
// 实现；当前只持有模拟服务与内存存储，后续任务在此扩展。

pub struct ServerFixture {
    pub kimi: MockKimi,
    pub store: A2aStore,
}

impl ServerFixture {
    pub async fn new() -> Self {
        Self {
            kimi: MockKimi::new().await,
            store: A2aStore::memory(),
        }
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
