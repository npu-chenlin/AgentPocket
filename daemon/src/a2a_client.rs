//! 跨节点 A2A 类型化客户端：按 TaskRef 解析 workspace 专属 Agent Card（官方
//! 客户端会用选中 interface 声明的 tenant 覆盖请求 tenant，因此绝不许回退到
//! 默认卡片），以 return_immediately=true 非阻塞派发，跨节点 any/all 等待
//! 超时只读状态、绝不取消远端任务。

// 生产调用方为 `agentpocket a2a` CLI 与回调管理器
#![allow(dead_code)]

use crate::a2a_types::{TaskRef, A2A_PORT};
use agentpocket_core::model::ServerConfig;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// 一次非阻塞派发的入参。
pub struct DispatchInput {
    pub workspace_id: String,
    pub prompt: String,
    pub context_id: Option<String>,
    pub reference_task_ids: Option<Vec<String>>,
    pub message_id: Option<String>,
    pub model: Option<String>,
    pub push_notification_config: Option<a2a::TaskPushNotificationConfig>,
}

/// 派发/续跑结果：完整的 TaskRef + 上下文 ID + 服务端返回的任务快照。
pub struct DispatchResult {
    pub task_ref: TaskRef,
    pub context_id: String,
    pub task: a2a::Task,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitMode {
    Any,
    All,
}

/// 跨节点等待结果：已就绪（终态或待输入）与仍在运行的 TaskRef，以及所有
/// 已探明的任务状态。超时返回现状，绝不取消远端任务。
pub struct WaitResult {
    pub completed: Vec<TaskRef>,
    pub pending: Vec<TaskRef>,
    pub tasks: Vec<a2a::Task>,
}

/// 单节点单 workspace 的类型化客户端。connect 时校验卡片确实声明了该
/// workspace 的 tenant；官方工厂会把选中 interface 的 tenant 带到每个请求上。
pub struct A2aRemote {
    server: String,
    workspace_id: String,
    client: a2a_client::A2AClient<Box<dyn a2a_client::Transport>>,
}

impl A2aRemote {
    pub async fn connect(server: &str, workspace_id: &str, card_url: &str) -> Result<Self, String> {
        let card = reqwest::Client::new()
            .get(card_url)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?
            .json::<a2a::AgentCard>()
            .await
            .map_err(|e| e.to_string())?;
        if !card
            .supported_interfaces
            .iter()
            .any(|interface| interface.tenant.as_deref() == Some(workspace_id))
        {
            return Err(format!(
                "Agent Card for {server} does not declare tenant {workspace_id}"
            ));
        }
        let client = a2a_client::A2AClientFactory::builder()
            .build()
            .create_from_card(&card)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self {
            server: server.to_string(),
            workspace_id: workspace_id.to_string(),
            client,
        })
    }

    /// 非阻塞派发：return_immediately=true，服务端立即返回任务快照。
    pub async fn dispatch(&self, input: DispatchInput) -> Result<DispatchResult, String> {
        let mut message = a2a::Message::new(a2a::Role::User, vec![a2a::Part::text(&input.prompt)]);
        if let Some(message_id) = input.message_id {
            message.message_id = message_id;
        }
        message.context_id = input.context_id;
        message.reference_task_ids = input.reference_task_ids;
        let metadata = input
            .model
            .map(|model| HashMap::from([("model".to_string(), Value::String(model))]));
        self.send(message, metadata, input.push_notification_config)
            .await
    }

    /// 回复既有任务：非终态（含待输入）续跑同一任务；终态任务在同一上下文
    /// 里开新任务，旧任务进 referenceTaskIds。
    pub async fn reply(&self, task: &TaskRef, prompt: &str) -> Result<DispatchResult, String> {
        let current = self.get(task, None).await?;
        let mut message = a2a::Message::new(a2a::Role::User, vec![a2a::Part::text(prompt)]);
        message.context_id = Some(current.context_id.clone());
        if current.status.state.is_terminal() {
            message.reference_task_ids = Some(vec![task.task_id.clone()]);
        } else {
            message.task_id = Some(task.task_id.clone());
        }
        self.send(message, None, None).await
    }

    /// 结构化交互响应：Data Part 携带完整响应，消息带 interactions 扩展标记。
    pub async fn respond_interaction(
        &self,
        task: &TaskRef,
        response: Value,
    ) -> Result<DispatchResult, String> {
        let mut message = a2a::Message::new(a2a::Role::User, vec![a2a::Part::data(response)]);
        message.task_id = Some(task.task_id.clone());
        message.extensions = Some(vec![
            crate::a2a_executor::INTERACTION_RESPONSE_URN.to_string()
        ]);
        self.send(message, None, None).await
    }

    pub async fn get(
        &self,
        task: &TaskRef,
        history_length: Option<i32>,
    ) -> Result<a2a::Task, String> {
        self.client
            .get_task(&a2a::GetTaskRequest {
                id: task.task_id.clone(),
                history_length,
                tenant: Some(task.workspace_id.clone()),
            })
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn cancel(&self, task: &TaskRef) -> Result<a2a::Task, String> {
        self.client
            .cancel_task(&a2a::CancelTaskRequest {
                id: task.task_id.clone(),
                metadata: None,
                tenant: Some(task.workspace_id.clone()),
            })
            .await
            .map_err(|e| e.to_string())
    }

    async fn send(
        &self,
        message: a2a::Message,
        metadata: Option<HashMap<String, Value>>,
        push_notification_config: Option<a2a::TaskPushNotificationConfig>,
    ) -> Result<DispatchResult, String> {
        let request = a2a::SendMessageRequest {
            message,
            configuration: Some(a2a::SendMessageConfiguration {
                accepted_output_modes: None,
                task_push_notification_config: push_notification_config,
                history_length: None,
                return_immediately: Some(true),
            }),
            metadata,
            // 选中 interface 声明的 tenant 由官方客户端覆盖填充（§8.3.2 规则 4）
            tenant: None,
        };
        let task = match self
            .client
            .send_message(&request)
            .await
            .map_err(|e| e.to_string())?
        {
            a2a::SendMessageResponse::Task(task) => task,
            a2a::SendMessageResponse::Message(_) => {
                return Err(format!(
                    "node {} returned a message instead of a task",
                    self.server
                ))
            }
        };
        Ok(DispatchResult {
            task_ref: TaskRef {
                server: self.server.clone(),
                workspace_id: self.workspace_id.clone(),
                task_id: task.id.clone(),
            },
            context_id: task.context_id.clone(),
            task,
        })
    }
}

/// 仅接受 IPv4 字面量作为未登记节点的直连地址（Tailnet 地址固定是 IPv4）。
pub(crate) fn is_ipv4_literal(value: &str) -> bool {
    value.parse::<std::net::Ipv4Addr>().is_ok()
}

/// 跨节点客户端池：按节点 ID、名称或 IPv4 直连地址解析 workspace 专属卡片地址。
pub struct A2aClientPool {
    card_urls: BTreeMap<String, String>,
}

impl A2aClientPool {
    /// A2A 卡片固定走 A2A_PORT（48721）：ServerConfig.port 是 Kimi Web 的端口。
    pub fn from_servers(servers: &[ServerConfig]) -> Self {
        let mut card_urls = BTreeMap::new();
        for server in servers {
            let url = format!(
                "http://{}:{A2A_PORT}/.well-known/agent-card.json",
                server.host
            );
            card_urls.insert(server.id.clone(), url.clone());
            card_urls.insert(server.name.clone(), url.clone());
            card_urls.entry(server.host.clone()).or_insert(url);
        }
        Self { card_urls }
    }

    fn workspace_card_url(&self, server: &str, workspace_id: &str) -> Result<String, String> {
        let base = match self.card_urls.get(server) {
            Some(base) => base.clone(),
            None if is_ipv4_literal(server) => {
                format!("http://{server}:{A2A_PORT}/.well-known/agent-card.json")
            }
            None => return Err(format!("unknown A2A node: {server}")),
        };
        Ok(base.replace(
            "/.well-known/agent-card.json",
            &format!("/workspaces/{workspace_id}/.well-known/agent-card.json"),
        ))
    }

    pub async fn remote(&self, server: &str, workspace_id: &str) -> Result<A2aRemote, String> {
        let url = self.workspace_card_url(server, workspace_id)?;
        A2aRemote::connect(server, workspace_id, &url).await
    }

    /// 先解析全部节点的客户端，再跨节点等待；超时不取消远端任务。
    pub async fn wait(
        &self,
        tasks: Vec<TaskRef>,
        mode: WaitMode,
        timeout: Duration,
    ) -> Result<WaitResult, String> {
        self.wait_polling(tasks, mode, timeout, WAIT_POLL_INTERVAL)
            .await
    }

    /// 测试用小步长轮询；生产入口是 wait（500ms）。
    async fn wait_polling(
        &self,
        tasks: Vec<TaskRef>,
        mode: WaitMode,
        timeout: Duration,
        poll_interval: Duration,
    ) -> Result<WaitResult, String> {
        let clients = futures::future::try_join_all(
            tasks
                .iter()
                .map(|task| self.remote(&task.server, &task.workspace_id)),
        )
        .await?;
        wait_with_clients(clients, tasks, mode, timeout, poll_interval).await
    }
}

/// 终态或待输入都算「就绪」：Any 模式遇到待输入立即返回。
fn is_settled(task: &a2a::Task) -> bool {
    task.status.state.is_terminal() || task.status.state == a2a::TaskState::InputRequired
}

async fn wait_with_clients(
    clients: Vec<A2aRemote>,
    tasks: Vec<TaskRef>,
    mode: WaitMode,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<WaitResult, String> {
    let deadline = Instant::now() + timeout;
    let mut latest: Vec<Option<a2a::Task>> = vec![None; tasks.len()];
    loop {
        let mut round = FuturesUnordered::new();
        for (index, task) in tasks.iter().enumerate() {
            if latest[index].as_ref().is_some_and(is_settled) {
                continue;
            }
            let client = &clients[index];
            round.push(async move { (index, client.get(task, None).await) });
        }
        while let Some((index, result)) = round.next().await {
            // 单次探测失败保留旧状态继续轮询：瞬时错误不终结等待
            if let Ok(task) = result {
                latest[index] = Some(task);
            }
        }
        let settled = latest
            .iter()
            .flatten()
            .filter(|task| is_settled(task))
            .count();
        let done = match mode {
            WaitMode::Any => settled >= 1,
            WaitMode::All => settled == tasks.len(),
        };
        if done || Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(poll_interval).await;
    }
    let mut completed = Vec::new();
    let mut pending = Vec::new();
    let mut states = Vec::new();
    for (index, task) in tasks.iter().enumerate() {
        match &latest[index] {
            Some(state) => {
                if is_settled(state) {
                    completed.push(task.clone());
                } else {
                    pending.push(task.clone());
                }
                states.push(state.clone());
            }
            None => pending.push(task.clone()),
        }
    }
    Ok(WaitResult {
        completed,
        pending,
        tasks: states,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a2a_registry::WorkspaceRegistry;
    use crate::a2a_types::Workspace;
    use agentpocket_core::model::Backend;
    use axum::{
        extract::{Path, State},
        routing::{get, post},
        Json, Router,
    };
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    // ------------------------------------------------------------------
    // ClientFixture：记录请求的模拟 A2A 节点（JSON-RPC 绑定 + workspace 卡片）
    // ------------------------------------------------------------------

    #[derive(Clone)]
    struct FixtureTask {
        context_id: String,
        state: a2a::TaskState,
    }

    #[derive(Default)]
    struct FixtureState {
        requests: Vec<(String, Value)>,
        tasks: BTreeMap<String, FixtureTask>,
        next_task: u64,
        next_send_state: Option<a2a::TaskState>,
    }

    #[derive(Clone)]
    struct ClientFixture {
        name: String,
        workspace_id: String,
        port: u16,
        state: Arc<Mutex<FixtureState>>,
    }

    impl ClientFixture {
        async fn start() -> Self {
            Self::start_named("gpu-b").await
        }

        async fn start_named(name: &str) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let fixture = Self {
                name: name.to_string(),
                workspace_id: "wd_a".to_string(),
                port: listener.local_addr().unwrap().port(),
                state: Arc::new(Mutex::new(FixtureState::default())),
            };
            let app = Router::new()
                .route("/.well-known/agent-card.json", get(default_card))
                .route(
                    "/workspaces/{workspace_id}/.well-known/agent-card.json",
                    get(workspace_card),
                )
                .route("/a2a/v1", post(json_rpc))
                .with_state(fixture.clone());
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            fixture
        }

        fn base(&self) -> String {
            format!("http://{}:{}", self.host(), self.port)
        }

        fn host(&self) -> String {
            "127.0.0.1".to_string()
        }

        fn port(&self) -> u16 {
            self.port
        }

        fn card_url(&self, workspace_id: &str) -> String {
            format!(
                "{}/workspaces/{workspace_id}/.well-known/agent-card.json",
                self.base()
            )
        }

        /// 默认卡片声明另一个 workspace 的 tenant：探测「回退默认卡片」误用。
        fn default_card_url(&self) -> String {
            format!("{}/.well-known/agent-card.json", self.base())
        }

        fn task_ref(&self, task_id: &str) -> TaskRef {
            TaskRef {
                server: self.name.clone(),
                workspace_id: self.workspace_id.clone(),
                task_id: task_id.to_string(),
            }
        }

        fn seed_task(&self, task_id: &str, state: a2a::TaskState) -> TaskRef {
            self.state.lock().unwrap().tasks.insert(
                task_id.to_string(),
                FixtureTask {
                    context_id: format!("ctx-{task_id}"),
                    state,
                },
            );
            self.task_ref(task_id)
        }

        fn set_task_state(&self, task_id: &str, state: a2a::TaskState) {
            self.state
                .lock()
                .unwrap()
                .tasks
                .get_mut(task_id)
                .unwrap()
                .state = state;
        }

        /// 下一条 SendMessage 创建/续跑的任务直接以该状态应答。
        fn set_next_send_state(&self, state: a2a::TaskState) {
            self.state.lock().unwrap().next_send_state = Some(state);
        }

        fn requests_for(&self, method: &str) -> Vec<Value> {
            self.state
                .lock()
                .unwrap()
                .requests
                .iter()
                .filter(|(m, _)| m == method)
                .map(|(_, params)| params.clone())
                .collect()
        }

        fn last_send_request(&self) -> a2a::SendMessageRequest {
            let params = self
                .requests_for("SendMessage")
                .pop()
                .expect("no SendMessage request recorded");
            serde_json::from_value(params).expect("SendMessage params must parse")
        }
    }

    /// 测试夹具监听随机端口，而生产 from_servers 固定 48721：测试直接构造
    /// 指向夹具端口的卡片地址池（生产端口行为由专门的端口测试锁定）。
    fn pool_for(fixtures: &[&ClientFixture]) -> A2aClientPool {
        let card_urls = fixtures
            .iter()
            .map(|fixture| {
                (
                    fixture.name.clone(),
                    format!("{}/.well-known/agent-card.json", fixture.base()),
                )
            })
            .collect();
        A2aClientPool { card_urls }
    }

    /// 测试用 25ms 小步长轮询，生产 wait 固定 500ms。
    async fn wait_fast(
        pool: &A2aClientPool,
        tasks: Vec<TaskRef>,
        mode: WaitMode,
        timeout: Duration,
    ) -> Result<WaitResult, String> {
        pool.wait_polling(tasks, mode, timeout, Duration::from_millis(25))
            .await
    }

    fn card_json(base: &str, workspace_id: &str) -> Value {
        let workspace = Workspace {
            id: workspace_id.to_string(),
            root: format!("/srv/{workspace_id}"),
            name: workspace_id.to_string(),
            kind: "git".to_string(),
            additional_dirs: vec![],
            session_count: 0,
            last_opened_at: None,
        };
        serde_json::to_value(WorkspaceRegistry::card_for(&workspace, base)).unwrap()
    }

    async fn default_card(State(fixture): State<ClientFixture>) -> Json<Value> {
        // 默认卡片属于「最近打开的 workspace」，不是调用方要的那个
        Json(card_json(&fixture.base(), "wd_default"))
    }

    async fn workspace_card(
        State(fixture): State<ClientFixture>,
        Path(workspace_id): Path<String>,
    ) -> Json<Value> {
        Json(card_json(&fixture.base(), &workspace_id))
    }

    fn task_value(task_id: &str, task: &FixtureTask) -> Value {
        serde_json::to_value(a2a::Task {
            id: task_id.to_string(),
            context_id: task.context_id.clone(),
            status: a2a::TaskStatus {
                state: task.state.clone(),
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: None,
            metadata: None,
        })
        .unwrap()
    }

    fn handle_send(fixture: &ClientFixture, params: &Value) -> Result<Value, String> {
        let message = &params["message"];
        let mut state = fixture.state.lock().unwrap();
        let next = state
            .next_send_state
            .take()
            .unwrap_or(a2a::TaskState::Working);
        if let Some(existing) = message["taskId"].as_str() {
            let task = state
                .tasks
                .get_mut(existing)
                .ok_or_else(|| format!("unknown task {existing}"))?;
            task.state = next;
            Ok(json!({"task": task_value(existing, task)}))
        } else {
            state.next_task += 1;
            let task_id = format!("task-auto-{}", state.next_task);
            let context_id = message["contextId"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| format!("ctx-{}", state.next_task));
            state.tasks.insert(
                task_id.clone(),
                FixtureTask {
                    context_id: context_id.clone(),
                    state: next,
                },
            );
            let task = &state.tasks[&task_id];
            Ok(json!({"task": task_value(&task_id, task)}))
        }
    }

    async fn json_rpc(
        State(fixture): State<ClientFixture>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let id = body["id"].clone();
        let method = body["method"].as_str().unwrap_or_default().to_string();
        let params = body["params"].clone();
        fixture
            .state
            .lock()
            .unwrap()
            .requests
            .push((method.clone(), params.clone()));
        let result = match method.as_str() {
            "SendMessage" => handle_send(&fixture, &params),
            "GetTask" => {
                let id = params["id"].as_str().unwrap_or_default();
                let state = fixture.state.lock().unwrap();
                state
                    .tasks
                    .get(id)
                    .map(|task| task_value(id, task))
                    .ok_or_else(|| format!("task {id} not found"))
            }
            "CancelTask" => {
                let id = params["id"].as_str().unwrap_or_default().to_string();
                let mut state = fixture.state.lock().unwrap();
                match state.tasks.get_mut(&id) {
                    Some(task) => {
                        task.state = a2a::TaskState::Canceled;
                        Ok(task_value(&id, task))
                    }
                    None => Err(format!("task {id} not found")),
                }
            }
            other => Err(format!("unknown method {other}")),
        };
        match result {
            Ok(result) => Json(json!({"jsonrpc": "2.0", "id": id, "result": result})),
            Err(message) => Json(
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32001, "message": message}}),
            ),
        }
    }

    // ------------------------------------------------------------------
    // 契约测试
    // ------------------------------------------------------------------

    #[test]
    fn from_servers_uses_the_a2a_port_not_the_kimi_web_port() {
        // ServerConfig.port 是 Kimi Web 的端口（58627）；A2A 卡片固定走 48721，
        // 节点 ID 与名称都注册为键
        let server =
            ServerConfig::new("node-id-1", "gpu-b", "100.64.0.2", 58627, "", Backend::Kimi);
        let pool = A2aClientPool::from_servers(&[server]);
        for key in ["node-id-1", "gpu-b"] {
            assert_eq!(
                pool.workspace_card_url(key, "wd_a").unwrap(),
                "http://100.64.0.2:48721/workspaces/wd_a/.well-known/agent-card.json"
            );
        }
    }

    #[test]
    fn production_wait_poll_interval_is_500ms() {
        assert_eq!(WAIT_POLL_INTERVAL, Duration::from_millis(500));
    }

    #[test]
    fn pool_accepts_ipv4_direct_node() {
        let pool = A2aClientPool {
            card_urls: BTreeMap::new(),
        };
        assert_eq!(
            pool.workspace_card_url("100.64.0.2", "wd_a").unwrap(),
            "http://100.64.0.2:48721/workspaces/wd_a/.well-known/agent-card.json"
        );
        assert!(pool.workspace_card_url("unknown-node", "wd_a").is_err());
    }

    #[tokio::test]
    async fn dispatch_returns_complete_task_ref_and_requests_immediate_task() {
        let fixture = ClientFixture::start().await;
        let remote = A2aRemote::connect("gpu-b", "wd_a", &fixture.card_url("wd_a"))
            .await
            .unwrap();
        let dispatched = remote
            .dispatch(DispatchInput {
                workspace_id: "wd_a".into(),
                prompt: "run in parallel".into(),
                context_id: None,
                reference_task_ids: None,
                message_id: Some("message-1".into()),
                model: None,
                push_notification_config: None,
            })
            .await
            .unwrap();
        assert_eq!(dispatched.task_ref.server, "gpu-b");
        assert_eq!(dispatched.task_ref.workspace_id, "wd_a");
        assert!(!dispatched.context_id.is_empty());
        assert_eq!(dispatched.task_ref.task_id, dispatched.task.id);
        let request = fixture.last_send_request();
        assert_eq!(
            request.configuration.unwrap().return_immediately,
            Some(true)
        );
        assert_eq!(request.tenant.as_deref(), Some("wd_a"));
        assert_eq!(request.message.message_id, "message-1");
        assert_eq!(request.message.text(), Some("run in parallel"));
    }

    #[tokio::test]
    async fn dispatch_passes_model_in_request_metadata() {
        let fixture = ClientFixture::start().await;
        let remote = A2aRemote::connect("gpu-b", "wd_a", &fixture.card_url("wd_a"))
            .await
            .unwrap();
        remote
            .dispatch(DispatchInput {
                workspace_id: "wd_a".into(),
                prompt: "hi".into(),
                context_id: None,
                reference_task_ids: None,
                message_id: None,
                model: Some("kimi-code/k3".into()),
                push_notification_config: None,
            })
            .await
            .unwrap();
        let request = fixture.last_send_request();
        assert_eq!(
            request.metadata.as_ref().and_then(|m| m.get("model")),
            Some(&Value::String("kimi-code/k3".into()))
        );
    }

    #[tokio::test]
    async fn dispatch_passes_push_notification_config() {
        let fixture = ClientFixture::start().await;
        let remote = A2aRemote::connect("gpu-b", "wd_a", &fixture.card_url("wd_a"))
            .await
            .unwrap();
        let push = a2a::TaskPushNotificationConfig {
            url: "http://100.64.0.2:48721/agentpocket/v1/callbacks/cb-1".into(),
            id: Some("cb-1".into()),
            task_id: String::new(),
            token: Some("secret-token".into()),
            authentication: None,
            tenant: Some("wd_a".into()),
        };
        remote
            .dispatch(DispatchInput {
                workspace_id: "wd_a".into(),
                prompt: "callback".into(),
                context_id: None,
                reference_task_ids: None,
                message_id: None,
                model: None,
                push_notification_config: Some(push),
            })
            .await
            .unwrap();
        let request = fixture.last_send_request();
        let config = request
            .configuration
            .unwrap()
            .task_push_notification_config
            .expect("push config must be sent with dispatch");
        assert_eq!(
            config.url,
            "http://100.64.0.2:48721/agentpocket/v1/callbacks/cb-1"
        );
        assert_eq!(config.token.as_deref(), Some("secret-token"));
        assert_eq!(config.tenant.as_deref(), Some("wd_a"));
    }

    #[tokio::test]
    async fn connect_rejects_a_card_that_does_not_declare_the_workspace_tenant() {
        let fixture = ClientFixture::start().await;
        let error = A2aRemote::connect("gpu-b", "wd_a", &fixture.default_card_url())
            .await
            .err()
            .expect("a card without the workspace tenant must be rejected");
        assert!(
            error.contains("wd_a"),
            "error must name the missing tenant: {error}"
        );
        assert!(
            fixture.requests_for("SendMessage").is_empty(),
            "a rejected card must never reach send"
        );
    }

    #[tokio::test]
    async fn reply_to_input_required_task_continues_the_same_task() {
        let fixture = ClientFixture::start().await;
        let remote = A2aRemote::connect("gpu-b", "wd_a", &fixture.card_url("wd_a"))
            .await
            .unwrap();
        let task = fixture.seed_task("task-1", a2a::TaskState::InputRequired);
        let result = remote.reply(&task, "here is the answer").await.unwrap();
        assert_eq!(result.task_ref.task_id, "task-1");
        assert_eq!(result.context_id, "ctx-task-1");
        let request = fixture.last_send_request();
        assert_eq!(request.message.task_id.as_deref(), Some("task-1"));
        assert_eq!(request.message.context_id.as_deref(), Some("ctx-task-1"));
        assert!(request.message.reference_task_ids.is_none());
    }

    #[tokio::test]
    async fn reply_to_terminal_task_starts_a_new_task_in_the_same_context() {
        let fixture = ClientFixture::start().await;
        let remote = A2aRemote::connect("gpu-b", "wd_a", &fixture.card_url("wd_a"))
            .await
            .unwrap();
        let task = fixture.seed_task("task-1", a2a::TaskState::Completed);
        let result = remote.reply(&task, "follow-up question").await.unwrap();
        assert_ne!(result.task_ref.task_id, "task-1");
        assert_eq!(result.context_id, "ctx-task-1");
        let request = fixture.last_send_request();
        assert!(request.message.task_id.is_none());
        assert_eq!(request.message.context_id.as_deref(), Some("ctx-task-1"));
        assert_eq!(
            request.message.reference_task_ids,
            Some(vec!["task-1".to_string()])
        );
    }

    #[tokio::test]
    async fn respond_interaction_sends_tagged_data_part() {
        let fixture = ClientFixture::start().await;
        let remote = A2aRemote::connect("gpu-b", "wd_a", &fixture.card_url("wd_a"))
            .await
            .unwrap();
        let task = fixture.seed_task("task-1", a2a::TaskState::InputRequired);
        let response = json!({
            "interaction_id": "i1", "kind": "approval", "decision": "approved"
        });
        remote
            .respond_interaction(&task, response.clone())
            .await
            .unwrap();
        let request = fixture.last_send_request();
        assert_eq!(request.message.task_id.as_deref(), Some("task-1"));
        assert_eq!(
            request.message.extensions,
            Some(vec!["urn:agentpocket:interactions:1".to_string()])
        );
        let data = request
            .message
            .parts
            .iter()
            .find_map(|part| match &part.content {
                a2a::PartContent::Data(data) => Some(data.clone()),
                _ => None,
            })
            .expect("interaction response must be a data part");
        assert_eq!(data, response);
    }

    #[tokio::test]
    async fn cancel_calls_real_cancel_task_and_returns_canceled() {
        let fixture = ClientFixture::start().await;
        let remote = A2aRemote::connect("gpu-b", "wd_a", &fixture.card_url("wd_a"))
            .await
            .unwrap();
        let task = fixture.seed_task("task-1", a2a::TaskState::Working);
        let canceled = remote.cancel(&task).await.unwrap();
        assert_eq!(canceled.status.state, a2a::TaskState::Canceled);
        let cancels = fixture.requests_for("CancelTask");
        assert_eq!(cancels.len(), 1);
        assert_eq!(cancels[0]["id"], "task-1");
        assert_eq!(cancels[0]["tenant"], "wd_a");
    }

    #[tokio::test]
    async fn wait_any_crosses_two_nodes() {
        let first = ClientFixture::start_named("first").await;
        let second = ClientFixture::start_named("second").await;
        let pool = pool_for(&[&first, &second]);
        let tasks = vec![
            first.seed_task("slow", a2a::TaskState::Working),
            second.seed_task("fast", a2a::TaskState::Completed),
        ];
        let result = wait_fast(&pool, tasks, WaitMode::Any, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(result.completed[0].task_id, "fast");
        assert_eq!(result.pending[0].task_id, "slow");
    }

    #[tokio::test]
    async fn wait_all_waits_for_every_node() {
        let first = ClientFixture::start_named("first").await;
        let second = ClientFixture::start_named("second").await;
        let pool = pool_for(&[&first, &second]);
        let tasks = vec![
            first.seed_task("slow", a2a::TaskState::Working),
            second.seed_task("fast", a2a::TaskState::Completed),
        ];
        let flip = first.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            flip.set_task_state("slow", a2a::TaskState::Completed);
        });
        let result = wait_fast(&pool, tasks, WaitMode::All, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(result.completed.len(), 2);
        assert!(result.pending.is_empty());
        assert_eq!(result.tasks.len(), 2);
    }

    #[tokio::test]
    async fn wait_timeout_returns_states_without_cancelling_remote_work() {
        let first = ClientFixture::start_named("first").await;
        let second = ClientFixture::start_named("second").await;
        let pool = pool_for(&[&first, &second]);
        let tasks = vec![
            first.seed_task("slow", a2a::TaskState::Working),
            second.seed_task("fast", a2a::TaskState::Completed),
        ];
        let result = wait_fast(&pool, tasks, WaitMode::All, Duration::from_millis(300))
            .await
            .unwrap();
        assert_eq!(
            result
                .completed
                .iter()
                .map(|t| t.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["fast"]
        );
        assert_eq!(
            result
                .pending
                .iter()
                .map(|t| t.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["slow"]
        );
        assert_eq!(result.tasks.len(), 2, "all known states are returned");
        assert!(
            first.requests_for("CancelTask").is_empty(),
            "timeout must not cancel remote work"
        );
        assert!(second.requests_for("CancelTask").is_empty());
    }

    #[tokio::test]
    async fn wait_any_returns_immediately_on_input_required() {
        let first = ClientFixture::start_named("first").await;
        let second = ClientFixture::start_named("second").await;
        let pool = pool_for(&[&first, &second]);
        let tasks = vec![
            first.seed_task("asking", a2a::TaskState::InputRequired),
            second.seed_task("slow", a2a::TaskState::Working),
        ];
        let result = wait_fast(&pool, tasks, WaitMode::Any, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(result.completed[0].task_id, "asking");
        assert_eq!(result.pending[0].task_id, "slow");
    }

    #[tokio::test]
    async fn pool_rejects_unknown_node_by_id_or_name() {
        let pool = pool_for(&[]);
        let task = TaskRef {
            server: "ghost".into(),
            workspace_id: "wd_a".into(),
            task_id: "task-1".into(),
        };
        let error = pool
            .wait(vec![task], WaitMode::Any, Duration::from_millis(50))
            .await
            .err()
            .expect("unknown node must be rejected");
        assert!(error.contains("ghost"), "error must name the node: {error}");
    }

    #[tokio::test]
    async fn pool_resolves_nodes_by_name_as_well_as_id() {
        let fixture = ClientFixture::start_named("gpu-b").await;
        // 配置里的节点 ID（node-id-1）与名称（gpu-b）指向同一节点；TaskRef 用名称
        let base = format!("{}/.well-known/agent-card.json", fixture.base());
        let pool = A2aClientPool {
            card_urls: BTreeMap::from([
                ("node-id-1".to_string(), base.clone()),
                ("gpu-b".to_string(), base),
            ]),
        };
        let task = fixture.seed_task("task-1", a2a::TaskState::Completed);
        let result = wait_fast(&pool, vec![task], WaitMode::Any, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(result.completed[0].task_id, "task-1");
    }
}
