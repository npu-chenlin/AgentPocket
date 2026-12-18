//! mesh HTTP 端点：固定端口、tailnet 访问围栏、/info 握手、
//! /kimi-config 同步 ~/.kimi-code/config.toml。

use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use tiny_http::{Method, Request, Response, Server, StatusCode};

/// mesh 固定监听端口（单一来源：core discovery，GUI 探测与 daemon 端点共用）。
pub use agentpocket_core::discovery::MESH_PORT;
/// recv 轮询间隔，保证 stop 信号能被及时检查。
const POLL_INTERVAL: Duration = Duration::from_millis(200);
/// POST body 大小上限（1 MiB），防止对端超大请求拖垮守护进程。
const MAX_BODY_BYTES: usize = 1024 * 1024;

static KIMI_OPERATION_BUSY: AtomicBool = AtomicBool::new(false);

struct KimiOperationGuard;

impl KimiOperationGuard {
    fn try_acquire() -> Option<Self> {
        KIMI_OPERATION_BUSY
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            .then_some(Self)
    }
}

impl Drop for KimiOperationGuard {
    fn drop(&mut self) {
        KIMI_OPERATION_BUSY.store(false, Ordering::Release);
    }
}

#[derive(Debug)]
pub enum MeshError {
    Bind(String),
}

impl std::fmt::Display for MeshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MeshError::Bind(e) => write!(f, "mesh 端点绑定失败（端口被占用？）：{e}"),
        }
    }
}

/// 端点运行上下文：配置目录（core ConfigStore 用）+ kimi config.toml 所在 HOME + 自报身份。
pub struct MeshContext {
    pub config_dir: PathBuf,
    pub kimi_home: PathBuf,
    pub version: &'static str,
    pub hostname: String,
}

/// 只放行回环与 Tailscale CGNAT 网段（100.64.0.0/10）；网络边界即权限边界。
pub fn is_peer_allowed(addr: &SocketAddr) -> bool {
    match addr.ip() {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback() || (o[0] == 100 && (64..=127).contains(&o[1]))
        }
        std::net::IpAddr::V6(_) => false,
    }
}

#[derive(Debug)]
pub struct MeshHandle {
    /// 测试与后续 CLI 命令读取实际绑定端口。
    #[allow(dead_code)]
    pub port: u16,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl MeshHandle {
    /// 测试用：请求停机并等待线程退出（serve 命令走 wait）。
    #[allow(dead_code)]
    pub fn stop(mut self) {
        self.shutdown();
    }

    /// 阻塞直到服务线程退出（serve 命令用）。
    pub fn wait(mut self) {
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for MeshHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 启动端点。port 传 0 表示随机端口（测试用）。
pub fn start(ctx: MeshContext, port: u16) -> Result<MeshHandle, MeshError> {
    let server = Server::http(("0.0.0.0", port)).map_err(|e| MeshError::Bind(e.to_string()))?;
    let bound = match server.server_addr() {
        tiny_http::ListenAddr::IP(addr) => addr.port(),
        other => {
            return Err(MeshError::Bind(format!(
                "unexpected listen addr: {other:?}"
            )))
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_thread = Arc::clone(&stop);
    let ctx = Arc::new(ctx);
    let join = std::thread::spawn(move || loop {
        if stop_for_thread.load(Ordering::SeqCst) {
            break;
        }
        match server.recv_timeout(POLL_INTERVAL) {
            Ok(Some(request)) => handle_request(request, &ctx),
            Ok(None) => continue,
            Err(e) => {
                eprintln!("[mesh] 接收错误：{e}");
                std::process::exit(1);
            }
        }
    });

    Ok(MeshHandle {
        port: bound,
        stop,
        join: Some(join),
    })
}

fn handle_request(mut request: Request, ctx: &MeshContext) {
    let allowed = request.remote_addr().map(is_peer_allowed).unwrap_or(false);
    if !allowed {
        let _ = request.respond(Response::empty(StatusCode(403)));
        return;
    }
    let path = request.url().split('?').next().unwrap_or("/").to_string();
    match (request.method(), path.as_str()) {
        (Method::Get, "/info") => {
            let body = serde_json::json!({
                "app": "agentpocket",
                "version": ctx.version,
                "name": ctx.hostname,
            });
            let _ = request.respond(
                Response::from_string(body.to_string())
                    .with_status_code(StatusCode(200))
                    .with_header(json_header()),
            );
        }
        (Method::Get, "/kimi-info") => {
            let state = crate::kimi::detect(&ctx.kimi_home);
            let npm: Vec<serde_json::Value> = state
                .npm
                .iter()
                .map(|n| serde_json::json!({ "prefix": n.prefix, "version": n.version }))
                .collect();
            let web = crate::kimi_web::status(&ctx.kimi_home);
            let body = serde_json::json!({
                "installed": state.official.is_some(),
                "version": state.official,
                "npm": npm,
                "web": {
                    "installed": web.installed,
                    "active": web.active,
                    "port": web.port,
                },
            });
            let _ = request.respond(
                Response::from_string(body.to_string())
                    .with_status_code(StatusCode(200))
                    .with_header(json_header()),
            );
        }
        (Method::Post, "/kimi-web-enable") => {
            let body = match read_body(&mut request) {
                Ok(body) => body,
                Err(status) => {
                    let _ = request.respond(Response::empty(status));
                    return;
                }
            };
            let read_ok = !body.is_empty();
            let port = read_ok
                .then(|| serde_json::from_str::<serde_json::Value>(&body).ok())
                .flatten()
                .and_then(|v| v["port"].as_u64())
                .and_then(|p| u16::try_from(p).ok())
                .unwrap_or(crate::kimi_web::DEFAULT_PORT);
            let result = (|| -> Result<serde_json::Value, String> {
                let outcome = crate::kimi_web::enable(&ctx.kimi_home, port)?;
                let registered =
                    crate::kimi_web::register_server_entry(&ctx.config_dir, outcome.port)?;
                println!(
                    "[mesh] kimi web 服务{}（端口 {}）",
                    if outcome.reused { "沿用已有" } else { "已生成" },
                    outcome.port
                );
                Ok(serde_json::json!({ "port": outcome.port, "registered": registered }))
            })();
            match result {
                Ok(resp) => {
                    let _ = request.respond(
                        Response::from_string(resp.to_string())
                            .with_status_code(StatusCode(200))
                            .with_header(json_header()),
                    );
                }
                Err(message) => {
                    let _ = request
                        .respond(Response::from_string(message).with_status_code(StatusCode(400)));
                }
            }
        }
        (Method::Post, "/kimi-web-restart") => {
            let body = match read_body(&mut request) {
                Ok(body) => body,
                Err(status) => {
                    let _ = request.respond(Response::empty(status));
                    return;
                }
            };
            let read_ok = !body.is_empty();
            let force = read_ok
                .then(|| serde_json::from_str::<serde_json::Value>(&body).ok())
                .flatten()
                .and_then(|v| v["force"].as_bool())
                .unwrap_or(false);
            let lock = match KimiOperationGuard::try_acquire() {
                Some(lock) => lock,
                None => {
                    let _ = request.respond(Response::empty(StatusCode(409)));
                    return;
                }
            };
            // 强制重启带活跃会话时 systemd 停止阶段可能要几十秒，挪到工作线程避免阻塞 mesh
            let kimi_home = ctx.kimi_home.clone();
            std::thread::spawn(move || {
                let _operation = lock;
                match crate::kimi_web::restart_guarded(&kimi_home, force) {
                    Ok(()) => {
                        println!("[mesh] kimi web 服务已重启（force={force}）");
                        let _ = request.respond(
                            Response::from_string("{\"ok\":true}")
                                .with_status_code(StatusCode(200))
                                .with_header(json_header()),
                        );
                    }
                    Err(message) => {
                        let _ = request.respond(
                            Response::from_string(message).with_status_code(StatusCode(400)),
                        );
                    }
                }
            });
        }
        (Method::Post, "/kimi-web-disable") => match crate::kimi_web::disable(&ctx.kimi_home) {
            Ok(()) => {
                println!("[mesh] kimi web 服务已停用");
                let _ = request.respond(
                    Response::from_string("{\"ok\":true}")
                        .with_status_code(StatusCode(200))
                        .with_header(json_header()),
                );
            }
            Err(message) => {
                let _ = request
                    .respond(Response::from_string(message).with_status_code(StatusCode(400)));
            }
        },
        (Method::Post, "/kimi-upgrade") => {
            let lock = match KimiOperationGuard::try_acquire() {
                Some(lock) => lock,
                None => {
                    let _ = request.respond(Response::empty(StatusCode(409)));
                    return;
                }
            };
            let source = request
                .headers()
                .iter()
                .find(|h| {
                    h.field
                        .as_str()
                        .as_str()
                        .eq_ignore_ascii_case("X-AgentPocket-Source")
                })
                .map(|h| h.value.as_str().to_string())
                .or_else(|| request.remote_addr().map(|a| a.ip().to_string()))
                .unwrap_or_else(|| "未知来源".to_string());

            // 卸 npm + 官方脚本下载执行可能要数分钟，挪到工作线程，不阻塞 mesh 其余请求
            let kimi_home = ctx.kimi_home.clone();
            std::thread::spawn(move || {
                let _operation = lock;
                match crate::kimi::ensure_official(&kimi_home) {
                    Ok(outcome) => {
                        println!(
                            "[mesh] {source} 触发 Kimi Code 归一化：{:?} -> {:?}，移除 npm {} 处",
                            outcome.before,
                            outcome.after,
                            outcome.npm_removed.len()
                        );
                        let body = serde_json::json!({
                            "before": outcome.before,
                            "after": outcome.after,
                            "npmRemoved": outcome.npm_removed,
                            "npmFailed": outcome.npm_failed,
                        });
                        let _ = request.respond(
                            Response::from_string(body.to_string())
                                .with_status_code(StatusCode(200))
                                .with_header(json_header()),
                        );
                    }
                    Err(message) => {
                        let _ = request.respond(
                            Response::from_string(message).with_status_code(StatusCode(500)),
                        );
                    }
                }
            });
        }
        (Method::Get, "/kimi-config") => {
            match agentpocket_core::kimi_config::read(&ctx.kimi_home) {
                Ok(text) => {
                    let _ = request.respond(
                        Response::from_string(text)
                            .with_status_code(StatusCode(200))
                            .with_header(text_header()),
                    );
                }
                Err(message) => {
                    let _ = request
                        .respond(Response::from_string(message).with_status_code(StatusCode(404)));
                }
            }
        }
        (Method::Post, "/kimi-config") => {
            let source = request
                .headers()
                .iter()
                .find(|h| {
                    h.field
                        .as_str()
                        .as_str()
                        .eq_ignore_ascii_case("X-AgentPocket-Source")
                })
                .map(|h| h.value.as_str().to_string())
                .or_else(|| request.remote_addr().map(|a| a.ip().to_string()))
                .unwrap_or_else(|| "未知来源".to_string());

            let body = match read_body(&mut request) {
                Ok(body) => body,
                Err(status) => {
                    let _ = request.respond(Response::empty(status));
                    return;
                }
            };
            let read_ok = !body.is_empty();
            if !read_ok || body.is_empty() {
                let _ = request.respond(Response::empty(StatusCode(400)));
                return;
            }

            match agentpocket_core::kimi_config::write(&ctx.kimi_home, &body) {
                Ok(()) => {
                    println!(
                        "[mesh] 从 {source} 收到 kimi config.toml（{} 字节）",
                        body.len()
                    );
                    let resp = serde_json::json!({"bytes": body.len()});
                    let _ = request.respond(
                        Response::from_string(resp.to_string())
                            .with_status_code(StatusCode(200))
                            .with_header(json_header()),
                    );
                }
                Err(message) => {
                    let _ = request
                        .respond(Response::from_string(message).with_status_code(StatusCode(500)));
                }
            }
        }
        _ => {
            let _ = request.respond(Response::empty(StatusCode(404)));
        }
    }
}

fn read_body(request: &mut Request) -> Result<String, StatusCode> {
    let mut bytes = Vec::new();
    request
        .as_reader()
        .take((MAX_BODY_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| StatusCode(400))?;
    if bytes.len() > MAX_BODY_BYTES {
        return Err(StatusCode(413));
    }
    String::from_utf8(bytes).map_err(|_| StatusCode(400))
}

fn text_header() -> tiny_http::Header {
    tiny_http::Header::from_bytes("Content-Type", "text/plain; charset=utf-8")
        .expect("static header is valid")
}

fn json_header() -> tiny_http::Header {
    tiny_http::Header::from_bytes("Content-Type", "application/json; charset=utf-8")
        .expect("static header is valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    /// 两个目录共用同一 tempdir：agentpocket config.json 与 .kimi-code/config.toml 不冲突。
    fn ctx(dir: &std::path::Path) -> MeshContext {
        MeshContext {
            config_dir: dir.to_path_buf(),
            kimi_home: dir.to_path_buf(),
            version: "2.8.0-test",
            hostname: "test-host".to_string(),
        }
    }

    fn raw_request(port: u16, request: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        let text = String::from_utf8_lossy(&response).into_owned();
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse::<u16>().ok())
            .expect("status code");
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_string())
            .unwrap_or_default();
        (status, body)
    }

    #[test]
    fn is_peer_allowed_matrix() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        let sa = |a: u8, b: u8, c: u8, d: u8| {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(a, b, c, d)), 48720)
        };
        assert!(is_peer_allowed(&sa(127, 0, 0, 1)));
        assert!(is_peer_allowed(&sa(100, 64, 0, 2)));
        assert!(is_peer_allowed(&sa(100, 127, 255, 254)));
        assert!(!is_peer_allowed(&sa(100, 128, 0, 1)));
        assert!(!is_peer_allowed(&sa(192, 168, 1, 10)));
        assert!(!is_peer_allowed(&sa(8, 8, 8, 8)));
        let v6 = "[fd7a:115c:a1e0::1]:48720".parse::<SocketAddr>().unwrap();
        assert!(!is_peer_allowed(&v6));
    }

    #[test]
    fn info_endpoint_answers_with_identity() {
        let dir = tempfile::tempdir().unwrap();
        let handle = start(ctx(dir.path()), 0).unwrap();
        let (status, body) = raw_request(
            handle.port,
            "GET /info HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(status, 200);
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["app"], "agentpocket");
        assert_eq!(value["version"], "2.8.0-test");
        assert_eq!(value["name"], "test-host");
        handle.stop();
    }

    #[test]
    fn unknown_path_returns_404() {
        let dir = tempfile::tempdir().unwrap();
        let handle = start(ctx(dir.path()), 0).unwrap();
        let (status, _) = raw_request(
            handle.port,
            "GET /nope HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(status, 404);
        handle.stop();
    }

    #[test]
    fn get_kimi_config_returns_file_or_404() {
        let dir = tempfile::tempdir().unwrap();
        let handle = start(ctx(dir.path()), 0).unwrap();
        let (status, _) = raw_request(
            handle.port,
            "GET /kimi-config HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(status, 404);

        std::fs::create_dir_all(dir.path().join(".kimi-code")).unwrap();
        std::fs::write(
            dir.path().join(".kimi-code/config.toml"),
            "model = \"k2\"\n",
        )
        .unwrap();
        let (status, body) = raw_request(
            handle.port,
            "GET /kimi-config HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(status, 200);
        assert_eq!(body, "model = \"k2\"\n");
        handle.stop();
    }

    #[test]
    fn oversized_config_body_returns_payload_too_large() {
        let dir = tempfile::tempdir().unwrap();
        let handle = start(ctx(dir.path()), 0).unwrap();
        let body = "x".repeat(MAX_BODY_BYTES + 1);
        let request = format!(
            "POST /kimi-config HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(), body
        );
        let (status, _) = raw_request(handle.port, &request);
        assert_eq!(status, 413);
        handle.stop();
    }

    #[test]
    fn get_kimi_info_reports_installed_version() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // 假 kimi：echo 固定版本的 shell 脚本
        let bin_dir = dir.path().join(".kimi-code/bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let bin = bin_dir.join("kimi");
        std::fs::write(&bin, "#!/bin/sh\necho 0.99.0\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let handle = start(ctx(dir.path()), 0).unwrap();
        let (status, body) = raw_request(
            handle.port,
            "GET /kimi-info HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(status, 200);
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["installed"], true);
        assert_eq!(value["version"], "0.99.0");
        handle.stop();
    }

    #[test]
    fn post_kimi_config_writes_and_backs_up() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".kimi-code")).unwrap();
        std::fs::write(dir.path().join(".kimi-code/config.toml"), "old\n").unwrap();
        let handle = start(ctx(dir.path()), 0).unwrap();

        let body = "model = \"k3\"\n";
        let (status, resp) = raw_request(
            handle.port,
            &format!(
                "POST /kimi-config HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        );
        assert_eq!(status, 200);
        let value: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(value["bytes"], body.len());
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".kimi-code/config.toml")).unwrap(),
            "model = \"k3\"\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".kimi-code/config.toml.bak")).unwrap(),
            "old\n"
        );
        handle.stop();
    }

    #[test]
    fn start_on_occupied_port_returns_bind_error() {
        let listener = std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = tempfile::tempdir().unwrap();

        let error = start(ctx(dir.path()), port).unwrap_err();

        assert!(matches!(error, MeshError::Bind(_)));
        assert!(error.to_string().contains("端口被占用"));
        drop(listener);
    }
}
