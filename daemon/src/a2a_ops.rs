use crate::a2a_client::{is_ipv4_literal, A2aClientPool, DispatchInput, WaitMode};
use crate::a2a_types::{TaskRef, A2A_PORT};
use agentpocket_core::config::ConfigStore;
use agentpocket_core::discovery;
use agentpocket_core::model::{Backend, ServerConfig};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

#[async_trait::async_trait]
pub trait Ops: Send + Sync + 'static {
    async fn call(&self, name: &str, args: Value) -> Result<Value, String>;
}

fn push_config_from_args(
    args: &Value,
    workspace_id: &str,
) -> Result<Option<a2a::TaskPushNotificationConfig>, String> {
    let Some(callback) = args.get("callback") else {
        return Ok(None);
    };
    if callback.is_null() {
        return Ok(None);
    }
    let url = callback
        .get("url")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "callback 缺少 url".to_string())?;
    let id = callback
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "callback 缺少 id".to_string())?;
    let token = callback
        .get("token")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "callback 缺少 token".to_string())?;
    Ok(Some(a2a::TaskPushNotificationConfig {
        url: url.to_string(),
        id: Some(id.to_string()),
        task_id: String::new(),
        token: Some(token.to_string()),
        authentication: None,
        tenant: Some(workspace_id.to_string()),
    }))
}

pub struct RealOps {
    servers: BTreeMap<String, ServerConfig>,
    pool: A2aClientPool,
    http: reqwest::Client,
    hostnames: BTreeMap<String, String>,
    online: BTreeMap<String, bool>,
    versions: BTreeMap<String, String>,
}

impl RealOps {
    pub fn load(config_dir: PathBuf) -> Result<Self, String> {
        Self::load_inner(config_dir, false)
    }

    /// 合并 Tailscale 在线设备探测结果：支持用 Tailscale 主机名/IP 访问未写入 config 的节点。
    pub fn load_with_discovery(config_dir: PathBuf) -> Result<Self, String> {
        Self::load_inner(config_dir, true)
    }

    fn load_inner(config_dir: PathBuf, discover_nodes: bool) -> Result<Self, String> {
        let config = ConfigStore::new(config_dir.clone())
            .load()
            .map_err(|e| format!("读取配置失败：{e}"))?
            .config;
        let configured: Vec<ServerConfig> = config
            .servers
            .into_iter()
            .filter(|s| s.backend == Backend::Kimi)
            .collect();
        let mut servers = BTreeMap::new();
        for server in &configured {
            servers.insert(server.id.clone(), server.clone());
            servers.entry(server.name.clone()).or_insert(server.clone());
            servers.entry(server.host.clone()).or_insert(server.clone());
        }
        let mut hostnames = BTreeMap::new();
        let mut online = BTreeMap::new();
        let mut versions = BTreeMap::new();
        if discover_nodes {
            let tailscale = discovery::find_tailscale_binary();
            let mut candidates = discovery::tailscale_candidates(tailscale.as_deref());
            for peer in discovery::load_manual_peers(&config_dir) {
                candidates.push((peer.host, peer.name));
            }
            for server in &configured {
                candidates.push((server.host.clone(), server.name.clone()));
            }
            let self_host = crate::kimi_web::tailscale_self_ip()
                .unwrap_or_else(|| "127.0.0.1".to_string());
            candidates.push((self_host, agentpocket_core::host::hostname()));
            let peers = discovery::probe_candidates(&candidates, Duration::from_secs(2));
            let configured_hosts: BTreeSet<String> =
                configured.iter().map(|server| server.host.clone()).collect();
            for server in &configured {
                online.insert(server.host.clone(), false);
            }
            for peer in peers {
                online.insert(peer.host.clone(), true);
                hostnames.insert(peer.host.clone(), peer.name.clone());
                if let Some(version) = peer.version {
                    versions.insert(peer.host.clone(), version);
                }
                if configured_hosts.contains(&peer.host) {
                    if let Some(server) = configured
                        .iter()
                        .find(|server| server.host == peer.host)
                    {
                        servers.entry(peer.name.clone()).or_insert(server.clone());
                    }
                } else {
                    let synthetic = ServerConfig::new(
                        peer.host.clone(),
                        peer.name.clone(),
                        peer.host.clone(),
                        58627,
                        "",
                        Backend::Kimi,
                    );
                    servers.insert(peer.host.clone(), synthetic.clone());
                    servers.entry(peer.name.clone()).or_insert(synthetic);
                }
            }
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
            hostnames,
            online,
            versions,
        })
    }

    pub(crate) fn knows_server(&self, name: &str) -> bool {
        self.servers.contains_key(name) || is_ipv4_literal(name)
    }

    fn node_base(&self, name: &str) -> Result<String, String> {
        if let Some(server) = self.servers.get(name) {
            return Ok(format!("http://{}:{A2A_PORT}", server.host));
        }
        if is_ipv4_literal(name) {
            return Ok(format!("http://{name}:{A2A_PORT}"));
        }
        Err(format!("未知 A2A 节点：{name}"))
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
        if let Some(server) = self.servers.get(server) {
            let canonical = server.id.as_str();
            return self.pool.remote(canonical, workspace_id).await;
        }
        if is_ipv4_literal(server) {
            return self.pool.remote(server, workspace_id).await;
        }
        Err(format!("未知 A2A 节点：{server}"))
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
                    let mut node = json!({
                        "id": server.id, "name": server.name, "host": server.host,
                        "a2a_port": A2A_PORT,
                        "card_url": format!("{base}/.well-known/agent-card.json")
                    });
                    if let Some(hostname) = self.hostnames.get(&server.host) {
                        node["hostname"] = json!(hostname);
                    }
                    if let Some(online) = self.online.get(&server.host) {
                        node["online"] = json!(online);
                    }
                    if let Some(version) = self.versions.get(&server.host) {
                        node["version"] = json!(version);
                    }
                    seen.insert(server.id.clone(), node);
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
                let push_notification_config = push_config_from_args(&args, workspace)?;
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
                        push_notification_config,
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
