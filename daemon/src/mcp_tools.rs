use crate::a2a_client::{A2aClientPool, DispatchInput, WaitMode};
use crate::a2a_types::{TaskRef, A2A_PORT};
use agentpocket_core::config::ConfigStore;
use agentpocket_core::model::{Backend, ServerConfig};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

pub const TOOL_NAMES: &[&str] = &[
    "list_nodes",
    "list_workspaces",
    "list_sessions",
    "dispatch_task",
    "reply_task",
    "get_task",
    "wait_tasks",
    "respond_interaction",
    "cancel_task",
];

pub fn tools_list_result() -> Value {
    let task = json!({
        "type": "object",
        "properties": {
            "server": {"type": "string"},
            "workspace_id": {"type": "string"},
            "task_id": {"type": "string"}
        },
        "required": ["server", "workspace_id", "task_id"],
        "additionalProperties": false
    });
    json!({"tools": [
        {
            "name": "list_nodes",
            "description": "列出本机配置的可派发 A2A 节点及目录地址。",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        },
        {
            "name": "list_workspaces",
            "description": "从指定节点的 A2A 服务列出真实 Kimi 工作区及其 Agent Card。",
            "inputSchema": {"type": "object", "properties": {"server": {"type": "string"}}, "required": ["server"], "additionalProperties": false}
        },
        {
            "name": "list_sessions",
            "description": "列出指定工作区已经存在的 Kimi 会话，不创建新会话。",
            "inputSchema": {"type": "object", "properties": {
                "server": {"type": "string"}, "workspace_id": {"type": "string"}, "page_token": {"type": "string"}
            }, "required": ["server", "workspace_id"], "additionalProperties": false}
        },
        {
            "name": "dispatch_task",
            "description": "向工作区 Agent 非阻塞派发 A2A 任务，立即返回完整 TaskRef 和 contextId。",
            "inputSchema": {"type": "object", "properties": {
                "server": {"type": "string"}, "workspace_id": {"type": "string"},
                "prompt": {"type": "string"}, "context_id": {"type": "string"},
                "reference_task_ids": {"type": "array", "items": {"type": "string"}},
                "message_id": {"type": "string"}, "model": {"type": "string"}
            }, "required": ["server", "workspace_id", "prompt"], "additionalProperties": false}
        },
        {
            "name": "reply_task",
            "description": "回复任务：待输入任务续原任务；终态任务在同上下文创建新任务并引用旧任务。",
            "inputSchema": {"type": "object", "properties": {"task": task, "prompt": {"type": "string"}}, "required": ["task", "prompt"], "additionalProperties": false}
        },
        {
            "name": "get_task",
            "description": "按完整 TaskRef 查询 A2A 任务状态、历史与产物。",
            "inputSchema": {"type": "object", "properties": {"task": task, "history_length": {"type": "integer"}}, "required": ["task"], "additionalProperties": false}
        },
        {
            "name": "wait_tasks",
            "description": "并发等待跨节点任务。任务终态、等待输入或提问时算就绪；超时只返回当前状态，不取消远端任务。",
            "inputSchema": {"type": "object", "properties": {
                "tasks": {"type": "array", "items": task},
                "mode": {"type": "string", "enum": ["any", "all"]},
                "timeout_seconds": {"type": "number"}
            }, "required": ["tasks"], "additionalProperties": false}
        },
        {
            "name": "respond_interaction",
            "description": "向等待输入的任务提交结构化审批或问题回答。先阅读任务里的完整交互内容。",
            "inputSchema": {"type": "object", "properties": {
                "task": task, "interaction_id": {"type": "string"}, "response": {"type": "object"}
            }, "required": ["task", "interaction_id", "response"], "additionalProperties": false}
        },
        {
            "name": "cancel_task",
            "description": "请求取消未终态 A2A 任务，并按 Kimi Web 的真实结果返回。",
            "inputSchema": {"type": "object", "properties": {"task": task}, "required": ["task"], "additionalProperties": false}
        }
    ]})
}

#[async_trait::async_trait]
pub trait Ops: Send + Sync + 'static {
    async fn call(&self, name: &str, args: Value) -> Result<Value, String>;
}

pub struct RealOps {
    servers: BTreeMap<String, ServerConfig>,
    pool: A2aClientPool,
    http: reqwest::Client,
}

impl RealOps {
    pub fn load(config_dir: PathBuf) -> Result<Self, String> {
        let config = ConfigStore::new(config_dir)
            .load()
            .map_err(|e| format!("读取配置失败：{e}"))?
            .config;
        let mut servers = BTreeMap::new();
        for server in config
            .servers
            .into_iter()
            .filter(|s| s.backend == Backend::Kimi)
        {
            servers.insert(server.id.clone(), server.clone());
            servers.entry(server.name.clone()).or_insert(server);
        }
        let unique: Vec<ServerConfig> = {
            let mut seen = BTreeMap::new();
            for server in servers.values() {
                seen.insert(server.id.clone(), server.clone());
            }
            seen.into_values().collect()
        };
        let pool = A2aClientPool::from_servers(&unique);
        Ok(Self {
            servers,
            pool,
            http: reqwest::Client::new(),
        })
    }

    fn server(&self, name: &str) -> Result<&ServerConfig, String> {
        self.servers
            .get(name)
            .ok_or_else(|| format!("未知 A2A 节点：{name}"))
    }

    fn node_base(&self, name: &str) -> Result<String, String> {
        let server = self.server(name)?;
        Ok(format!("http://{}:{A2A_PORT}", server.host))
    }

    async fn get_json(&self, url: String) -> Result<Value, String> {
        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| format!("A2A 节点不可达：{e}"))?;
        let status = response.status();
        let value: Value = response.json().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!("A2A 节点返回 {status}：{value}"));
        }
        Ok(value)
    }

    fn task_ref(args: &Value) -> Result<TaskRef, String> {
        let task = args
            .get("task")
            .ok_or_else(|| "缺少参数 task".to_string())?;
        serde_json::from_value(task.clone()).map_err(|e| format!("task 必须是完整 TaskRef：{e}"))
    }

    fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
        args.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| format!("缺少参数 {key}"))
    }

    async fn remote(
        &self,
        server: &str,
        workspace_id: &str,
    ) -> Result<crate::a2a_client::A2aRemote, String> {
        let canonical = self.server(server)?.id.as_str();
        self.pool.remote(canonical, workspace_id).await
    }
}

#[async_trait::async_trait]
impl Ops for RealOps {
    async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        match name {
            "list_nodes" => {
                let mut seen = BTreeMap::new();
                for server in self.servers.values() {
                    let base = self.node_base(&server.id)?;
                    seen.insert(
                        server.id.clone(),
                        json!({
                            "id": server.id, "name": server.name, "host": server.host,
                            "a2a_port": A2A_PORT,
                            "card_url": format!("{base}/.well-known/agent-card.json")
                        }),
                    );
                }
                Ok(json!({"nodes": seen.into_values().collect::<Vec<_>>()}))
            }
            "list_workspaces" => {
                let server = Self::required_str(&args, "server")?;
                self.get_json(format!(
                    "{}/agentpocket/v1/workspaces",
                    self.node_base(server)?
                ))
                .await
            }
            "list_sessions" => {
                let server = Self::required_str(&args, "server")?;
                let workspace = Self::required_str(&args, "workspace_id")?;
                let mut url = url::Url::parse(&format!(
                    "{}/agentpocket/v1/workspaces/{workspace}/sessions",
                    self.node_base(server)?
                ))
                .map_err(|e| e.to_string())?;
                if let Some(token) = args.get("page_token").and_then(Value::as_str) {
                    url.query_pairs_mut().append_pair("page_token", token);
                }
                self.get_json(url.to_string()).await
            }
            "dispatch_task" => {
                let server = Self::required_str(&args, "server")?;
                let workspace = Self::required_str(&args, "workspace_id")?;
                let prompt = Self::required_str(&args, "prompt")?;
                let remote = self.remote(server, workspace).await?;
                let result = remote
                    .dispatch(DispatchInput {
                        workspace_id: workspace.to_string(),
                        prompt: prompt.to_string(),
                        context_id: args
                            .get("context_id")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        reference_task_ids: serde_json::from_value(
                            args.get("reference_task_ids")
                                .cloned()
                                .unwrap_or(Value::Null),
                        )
                        .map_err(|e| format!("reference_task_ids 无效：{e}"))?,
                        message_id: args
                            .get("message_id")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        model: args
                            .get("model")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    })
                    .await?;
                Ok(
                    json!({"task_ref": result.task_ref, "context_id": result.context_id, "task": result.task}),
                )
            }
            "reply_task" => {
                let task = Self::task_ref(&args)?;
                let prompt = Self::required_str(&args, "prompt")?;
                let remote = self.remote(&task.server, &task.workspace_id).await?;
                let result = remote.reply(&task, prompt).await?;
                Ok(
                    json!({"task_ref": result.task_ref, "context_id": result.context_id, "task": result.task}),
                )
            }
            "get_task" => {
                let task = Self::task_ref(&args)?;
                let remote = self.remote(&task.server, &task.workspace_id).await?;
                let history = args
                    .get("history_length")
                    .and_then(Value::as_i64)
                    .map(|v| v as i32);
                Ok(json!(remote.get(&task, history).await?))
            }
            "wait_tasks" => {
                let tasks: Vec<TaskRef> = serde_json::from_value(
                    args.get("tasks")
                        .cloned()
                        .ok_or_else(|| "缺少参数 tasks".to_string())?,
                )
                .map_err(|e| format!("tasks 必须是完整 TaskRef 数组：{e}"))?;
                if tasks.is_empty() {
                    return Err("tasks 不能为空".to_string());
                }
                let mode = match args.get("mode").and_then(Value::as_str).unwrap_or("all") {
                    "any" => WaitMode::Any,
                    "all" => WaitMode::All,
                    other => return Err(format!("mode 只能是 any 或 all：{other}")),
                };
                let timeout = args
                    .get("timeout_seconds")
                    .and_then(Value::as_f64)
                    .unwrap_or(60.0);
                let timeout = Duration::from_secs_f64(timeout.clamp(0.0, 600.0));
                let result = self.pool.wait(tasks, mode, timeout).await?;
                Ok(json!({
                    "completed": result.completed,
                    "pending": result.pending,
                    "tasks": result.tasks
                }))
            }
            "respond_interaction" => {
                let task = Self::task_ref(&args)?;
                let _interaction_id = Self::required_str(&args, "interaction_id")?;
                let response = args
                    .get("response")
                    .cloned()
                    .ok_or_else(|| "缺少参数 response".to_string())?;
                let remote = self.remote(&task.server, &task.workspace_id).await?;
                let result = remote.respond_interaction(&task, response).await?;
                Ok(json!({"task_ref": result.task_ref, "task": result.task}))
            }
            "cancel_task" => {
                let task = Self::task_ref(&args)?;
                let remote = self.remote(&task.server, &task.workspace_id).await?;
                Ok(json!(remote.cancel(&task).await?))
            }
            other => Err(format!("未知工具：{other}")),
        }
    }
}
