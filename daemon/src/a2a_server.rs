//! A2A HTTP/SSE 服务装配：官方 JSON-RPC 与 REST 绑定共享同一 handler，
//! 动态 workspace 卡片、loopback/tailnet 来源围栏、后台恢复未完成任务。
//!
//! 官方 SDK（a2a-server-lf）不改动：路由由 `jsonrpc_router` / `rest_router`
//! 提供，推送投递由默认 `HttpPushSender`（validate_urls=true）完成。

use crate::{
    a2a_executor::KimiExecutor, a2a_handler::A2aHandler, a2a_push_store::A2aPushStore,
    a2a_registry::WorkspaceRegistry, a2a_store::A2aStore, kimi_web_api::KimiWebApi, mesh,
};
use a2a::AgentCapabilities;
use a2a_server::DefaultRequestHandler;
use axum::{
    extract::{ConnectInfo, Request},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

/// A2A 服务装配上下文。
pub struct A2aContext {
    pub api: KimiWebApi,
    pub store_path: PathBuf,
    pub push_store_path: PathBuf,
    pub default_model: Option<String>,
    /// A2A 新会话的 Kimi permission mode：manual（默认）/ yolo（Ask When Needed）/ auto（Never Ask）。
    pub permission_mode: String,
    /// 本节点对外可达的 base URL（卡片中的接口地址），如 http://100.x.y.z:48721。
    pub public_base_url: String,
    /// None → `with_push_config_store` 安装官方默认 HttpPushSender
    /// （validate_urls=true，SSRF 策略放行公网与 Tailnet 100.64.0.0/10）。
    /// 测试夹具以官方 `validate_urls: false` 开关传入发送器，仅用于回环 webhook。
    pub push_sender: Option<a2a_server::HttpPushSender>,
    pub extensions: Option<Vec<a2a::AgentExtension>>,
    /// 预打开的存储实例（测试用：与断言方共享内存视图）。生产为 None，按路径打开。
    pub stores: Option<OpenedStores>,
    /// A2A 远端 push 事件回调管理器（主控侧使用）。
    pub callbacks: Option<crate::callbacks::CallbackManager>,
}

pub struct OpenedStores {
    pub tasks: A2aStore,
    pub push: A2aPushStore,
}

/// 运行中的 A2A 服务句柄。
pub struct A2aHandle {
    /// 测试读取实际绑定端口（生产固定 48721）。
    #[allow(dead_code)]
    port: u16,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<()>,
}

impl A2aHandle {
    /// 测试读取实际绑定端口。
    #[allow(dead_code)]
    pub fn port(&self) -> u16 {
        self.port
    }

    pub async fn shutdown(mut self) {
        if let Some(sender) = self.shutdown.take() {
            let _ = sender.send(());
        }
        let _ = self.join.await;
    }
}

/// 本节点 A2A 对外 base URL：优先 tailscale IPv4，否则回环。
pub fn public_base_url(port: u16) -> String {
    let host = crate::kimi_web::tailscale_self_ip().unwrap_or_else(|| "127.0.0.1".to_string());
    format!("http://{host}:{port}")
}

/// 网络边界即权限边界：只放行回环与 tailnet 来源（与 mesh 同一判定）。
async fn peer_source_guard(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    if mesh::is_peer_allowed(&peer) {
        next.run(request).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

struct Assembled {
    app: axum::Router,
    handler: Arc<A2aHandler>,
}

fn assemble(ctx: A2aContext) -> Result<Assembled, String> {
    let (store, push_store) = match ctx.stores {
        Some(stores) => (stores.tasks, stores.push),
        None => (
            A2aStore::open(&ctx.store_path).map_err(|e| e.to_string())?,
            A2aPushStore::open(&ctx.push_store_path).map_err(|e| e.to_string())?,
        ),
    };
    let executor = KimiExecutor::new(
        ctx.api.clone(),
        store.clone(),
        ctx.default_model.clone(),
        ctx.permission_mode.clone(),
    );
    let inner = DefaultRequestHandler::new(executor, store.clone());
    let inner = match ctx.push_sender {
        Some(sender) => inner.with_push_notifications(push_store, sender),
        None => inner.with_push_config_store(push_store),
    };
    let inner = inner
        .with_capabilities(AgentCapabilities {
            streaming: Some(true),
            push_notifications: Some(true),
            extended_agent_card: Some(false),
            extensions: ctx.extensions.clone(),
        })
        .with_default_input_modes(vec![
            "text/plain".to_string(),
            "application/json".to_string(),
        ]);
    let handler = Arc::new(A2aHandler::new(inner, store, ctx.api.clone()));
    let registry = WorkspaceRegistry::new(ctx.api, ctx.public_base_url);
    let mut app = axum::Router::new()
        .nest(
            "/a2a/v1",
            a2a_server::jsonrpc::jsonrpc_router(handler.clone()),
        )
        .nest("/a2a/rest", a2a_server::rest::rest_router(handler.clone()))
        .merge(crate::a2a_registry::router(registry));
    if let Some(callbacks) = ctx.callbacks.clone() {
        app = app.merge(crate::callbacks::router(callbacks));
    }
    let app = app.layer(axum::middleware::from_fn(peer_source_guard));
    Ok(Assembled { app, handler })
}

/// 构建完整路由（测试直接 oneshot；`start` 内部也走同一装配）。
#[allow(dead_code)] // 生产经 start() 进入；router 供测试在不监听端口的情况下构造
pub async fn router(ctx: A2aContext) -> Result<axum::Router, String> {
    Ok(assemble(ctx)?.app)
}

/// 绑定 0.0.0.0:port（0 = 随机端口，测试用）并启动服务。
/// 未完成任务的恢复在后台任务里执行：仍在运行的 prompt 绝不阻塞启动。
pub async fn start(ctx: A2aContext, port: u16) -> Result<A2aHandle, String> {
    let callbacks = ctx.callbacks.clone();
    let Assembled { app, handler } = assemble(ctx)?;
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .map_err(|e| format!("a2a 端点绑定失败（端口被占用？）：{e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    if let Some(manager) = callbacks {
        tokio::spawn(crate::callbacks::run_reconcile_loop(manager));
    }
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    // 恢复先于接受连接启动，但在后台执行：慢恢复不拖住监听。
    tokio::spawn(async move {
        match handler.recover_unfinished().await {
            Ok(events) if !events.is_empty() => {
                println!("[a2a] 恢复未完成任务，重放 {} 个事件", events.len())
            }
            Ok(_) => {}
            Err(error) => eprintln!("[a2a] 恢复未完成任务失败：{}", error.message),
        }
    });
    let join = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = shutdown_rx.await;
        })
        .await;
    });
    Ok(A2aHandle {
        port,
        shutdown: Some(shutdown),
        join,
    })
}

#[cfg(test)]
mod tests;
