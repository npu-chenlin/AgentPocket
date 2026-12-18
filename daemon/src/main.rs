mod a2a_cli;
mod a2a_client;
mod a2a_executor;
mod a2a_handler;
mod a2a_ops;
mod a2a_push_store;
mod a2a_registry;
mod a2a_server;
mod a2a_store;
mod a2a_types;
mod agent_doc;
mod callbacks;
mod gui;
mod kimi;
mod kimi_web;
mod kimi_web_api;
mod mesh;
mod ops;
mod paths;
mod status;
#[cfg(test)]
mod test_support;
mod uninstall;
mod update;

use std::time::Duration;

use agentpocket_core::discovery;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "agentpocket", about = "AgentPocket 节点守护进程")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum KimiWebAction {
    /// 生成并启动 Kimi Web，同时注册为本机 Agent 服务连接
    Enable {
        /// 监听端口
        #[arg(long, default_value_t = kimi_web::DEFAULT_PORT)]
        port: u16,
    },
    /// 重启 kimi web 服务（有活跃会话时拒绝，--force 强制）
    Restart {
        /// 忽略活跃会话，强制重启
        #[arg(long)]
        force: bool,
    },
    /// 停止并移除 kimi web 服务
    Disable,
    /// 查看状态
    Status,
}

#[derive(Subcommand)]
enum Command {
    /// 前台运行：节点端点 + 自动更新（systemd 拉起此命令）
    Serve,
    /// 打印版本
    Version,
    /// 从节点获取 ~/.kimi-code/config.toml（覆盖本地，旧文件备份为 .bak）
    Pull {
        host: String,
        /// 只打印预览，不落盘
        #[arg(long)]
        dry_run: bool,
    },
    /// 把本地 ~/.kimi-code/config.toml 发送给节点
    Push { host: String },
    /// 发现并列出 AgentPocket 节点
    Peers,
    /// 一次性探测已配置 Agent 服务的状态
    Status,
    /// 打印内嵌的 Agent 使用手册（CLI、A2A、HTTP）
    Doc,
    /// A2A 跨节点任务编排
    A2a {
        #[command(subcommand)]
        action: a2a_cli::A2aAction,
    },
    /// 手动检查并更新
    Update,
    /// 查询或安装/升级 Kimi Code CLI（省略 host 为本机，指定则为对应 mesh 节点）
    Kimi {
        /// 目标节点（IP 或 MagicDNS 名）
        host: Option<String>,
        /// 执行安装/升级（缺省只查询版本）
        #[arg(long)]
        upgrade: bool,
    },
    /// kimi web 服务管理（优先复用已有的用户级/系统级单元，监听 0.0.0.0、tailnet 内免 token）
    KimiWeb {
        #[command(subcommand)]
        action: KimiWebAction,
    },
    /// 停止并移除服务与二进制（需 sudo，配置保留）
    Uninstall,
    /// 输出 shell 自动补全脚本（bash/zsh/fish/elvish/powershell）
    Completions { shell: clap_complete::Shell },
}

fn main() {
    // 裸执行（不带任何子命令）：桌面上就是"打开应用"；节点上没装 GUI，退回打印帮助
    if std::env::args_os().len() == 1 {
        if let Err(e) = gui::launch_or_help() {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }

    let cli = Cli::parse();
    match cli.command {
        Command::Serve => {
            let kimi_home = agentpocket_core::kimi_config::home_dir();
            let ctx = mesh::MeshContext {
                config_dir: paths::default_config_dir(),
                kimi_home: kimi_home.clone(),
                version: env!("CARGO_PKG_VERSION"),
                hostname: agentpocket_core::host::hostname(),
            };
            match mesh::start(ctx, mesh::MESH_PORT) {
                Ok(handle) => {
                    println!(
                        "[mesh] 监听 0.0.0.0:{}（仅 tailnet/回环可达），配置目录 {}",
                        mesh::MESH_PORT,
                        paths::default_config_dir().display()
                    );
                    // A2A 端点（axum/tokio）：runtime 必须活到进程结束
                    let runtime = match tokio::runtime::Runtime::new() {
                        Ok(runtime) => runtime,
                        Err(e) => {
                            eprintln!("a2a 运行时创建失败：{e}");
                            std::process::exit(1);
                        }
                    };
                    let web = kimi_web::status(&kimi_home);
                    if !web.active {
                        println!(
                            "[a2a] 警告：kimi web 未运行，A2A 任务执行将失败（先 agentpocket kimi-web enable）"
                        );
                    }
                    let permission_mode = match parse_a2a_permission_mode(
                        std::env::var("AGENTPOCKET_A2A_PERMISSION_MODE")
                            .ok()
                            .as_deref(),
                    ) {
                        Ok(mode) => mode,
                        Err(error) => {
                            eprintln!("{error}");
                            std::process::exit(1);
                        }
                    };
                    println!("[a2a] 新会话 permission mode：{permission_mode}");
                    let local_api = kimi_web_api::KimiWebApi::new(
                        &format!("http://{}:{}", local_kimi_host(web.port), web.port),
                        local_kimi_token(web.port),
                    );
                    let callback_manager = callbacks::CallbackManager::new(
                        paths::a2a_callbacks_file(),
                        paths::default_config_dir(),
                        local_api.clone(),
                    );
                    let a2a_ctx = crate::a2a_server::A2aContext {
                        api: local_api,
                        store_path: paths::a2a_store_file(),
                        push_store_path: paths::a2a_push_store_file(),
                        default_model: None,
                        permission_mode,
                        public_base_url: crate::a2a_server::public_base_url(a2a_types::A2A_PORT),
                        // 官方默认 HttpPushSender（validate_urls=true）
                        push_sender: None,
                        extensions: None,
                        stores: None,
                        callbacks: Some(callback_manager),
                    };
                    let a2a_handle = match runtime
                        .block_on(crate::a2a_server::start(a2a_ctx, a2a_types::A2A_PORT))
                    {
                        Ok(handle) => {
                            println!(
                                "[a2a] 监听 0.0.0.0:{}（仅 tailnet/回环可达）",
                                a2a_types::A2A_PORT
                            );
                            handle
                        }
                        Err(e) => {
                            eprintln!("{e}");
                            std::process::exit(1);
                        }
                    };
                    update::spawn_update_loop();
                    handle.wait();
                    let _ = runtime.block_on(a2a_handle.shutdown());
                }
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        Command::Version => println!("{}", env!("CARGO_PKG_VERSION")),
        Command::Pull { host, dry_run } => {
            let home = agentpocket_core::kimi_config::home_dir();
            match ops::run_pull(&home, &host, dry_run) {
                Ok(message) => println!("{message}"),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        Command::Push { host } => {
            let home = agentpocket_core::kimi_config::home_dir();
            match ops::run_push(&home, &host) {
                Ok(message) => println!("{message}"),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        Command::Peers => {
            let tailscale = discovery::find_tailscale_binary();
            if tailscale.is_none() {
                eprintln!("未找到 tailscale CLI，仅探测手动添加的节点");
            }
            let peers = discovery::discover(
                &paths::default_config_dir(),
                tailscale.as_deref(),
                Duration::from_secs(3),
            );
            if peers.is_empty() {
                println!("未发现 AgentPocket 节点");
            }
            for peer in peers {
                println!(
                    "{}  {}  {}",
                    peer.name,
                    peer.host,
                    peer.version.as_deref().unwrap_or("-")
                );
            }
        }
        Command::Status => {
            let config_dir = paths::default_config_dir();
            let outcome = match agentpocket_core::config::ConfigStore::new(config_dir).load() {
                Ok(outcome) => outcome,
                Err(e) => {
                    eprintln!("读取配置失败：{e}");
                    std::process::exit(1);
                }
            };
            if outcome.config.servers.is_empty() {
                println!("尚未配置任何 Agent 服务");
            }
            // 并发探测全部已配置服务器，每个线程一个 5s 超时
            std::thread::scope(|scope| {
                let handles: Vec<_> = outcome
                    .config
                    .servers
                    .iter()
                    .map(|server| {
                        scope.spawn(move || status::probe_server(server, Duration::from_secs(5)))
                    })
                    .collect();
                for handle in handles {
                    let probe = handle.join().expect("probe thread");
                    let backend = match probe.backend {
                        agentpocket_core::model::Backend::Kimi => "kimi",
                        agentpocket_core::model::Backend::Dsh => "dsh",
                        agentpocket_core::model::Backend::Opencode => "opencode",
                    };
                    if probe.online {
                        println!(
                            "{}  {}  在线 {}  {} 个活跃会话",
                            probe.name,
                            backend,
                            probe.version.as_deref().unwrap_or("-"),
                            probe.busy
                        );
                    } else {
                        println!(
                            "{}  {}  离线（{}）",
                            probe.name,
                            backend,
                            probe.error.as_deref().unwrap_or("未知错误")
                        );
                    }
                }
            });
        }
        Command::Update => {
            match update::check_and_apply("https://api.github.com", Duration::from_secs(60)) {
                Ok(message) => println!("{message}"),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        Command::Kimi { host, upgrade } => {
            let home = agentpocket_core::kimi_config::home_dir();
            let result = match (host, upgrade) {
                (None, false) => ops::kimi_local_status(&home),
                (None, true) => ops::kimi_local_upgrade(&home),
                (Some(host), false) => ops::kimi_remote_status(&host),
                (Some(host), true) => ops::kimi_remote_upgrade(&host),
            };
            match result {
                Ok(message) => println!("{message}"),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        Command::KimiWeb { action } => {
            let home = agentpocket_core::kimi_config::home_dir();
            let result = match action {
                KimiWebAction::Enable { port } => {
                    ops::kimi_web_enable(&paths::default_config_dir(), &home, port)
                }
                KimiWebAction::Restart { force } => ops::kimi_web_restart(&home, force),
                KimiWebAction::Disable => ops::kimi_web_disable(&home),
                KimiWebAction::Status => ops::kimi_web_status(&home),
            };
            match result {
                Ok(message) => println!("{message}"),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        Command::Doc => println!("{}", agent_doc::AGENT_DOC.trim_end()),
        Command::A2a { action } => match a2a_cli::run(action) {
            Ok(message) => println!("{message}"),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        },
        Command::Uninstall => uninstall::run(),
        Command::Completions { shell } => {
            use clap::CommandFactory;
            // 补全按安装后的命令名 agentpocket 生成，而非当前可执行文件名
            clap_complete::generate(
                shell,
                &mut Cli::command(),
                "agentpocket",
                &mut std::io::stdout(),
            );
        }
    }
}

fn parse_a2a_permission_mode(raw: Option<&str>) -> Result<String, String> {
    let Some(raw) = raw.map(str::trim).filter(|mode| !mode.is_empty()) else {
        return Ok("manual".to_string());
    };
    let mode = raw.to_ascii_lowercase();
    match mode.as_str() {
        "manual" | "yolo" | "auto" => Ok(mode),
        _ => Err(format!(
            "AGENTPOCKET_A2A_PERMISSION_MODE 无效：{raw}（可选 manual / yolo / auto）"
        )),
    }
}

fn pick_local_kimi_host(
    port: u16,
    self_ip: Option<&str>,
    servers: &[agentpocket_core::model::ServerConfig],
) -> String {
    if let Some(self_ip) = self_ip {
        if servers.iter().any(|server| {
            server.backend == agentpocket_core::model::Backend::Kimi
                && server.port == port
                && server.host == self_ip
        }) {
            return self_ip.to_string();
        }
    }
    "127.0.0.1".to_string()
}

fn local_kimi_host(port: u16) -> String {
    let servers = agentpocket_core::config::ConfigStore::new(paths::default_config_dir())
        .load()
        .map(|outcome| outcome.config.servers)
        .unwrap_or_default();
    pick_local_kimi_host(
        port,
        crate::kimi_web::tailscale_self_ip().as_deref(),
        &servers,
    )
}

/// 手工启动的 Kimi Web 可能启用 bearer token。优先读取显式环境变量，
/// 其次取共享配置中同端口的 Kimi 服务凭据；用户级 managed 服务无需 token。
fn local_kimi_token(port: u16) -> Option<String> {
    std::env::var("AGENTPOCKET_KIMI_WEB_TOKEN")
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
        .or_else(|| {
            let config = agentpocket_core::config::ConfigStore::new(paths::default_config_dir())
                .load()
                .ok()?
                .config;
            config
                .servers
                .into_iter()
                .find(|server| {
                    server.backend == agentpocket_core::model::Backend::Kimi
                        && server.port == port
                        && !server.token.trim().is_empty()
                })
                .map(|server| server.token)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn completions_script_covers_command() {
        let mut buf = Vec::new();
        clap_complete::generate(
            clap_complete::Shell::Bash,
            &mut Cli::command(),
            "agentpocket",
            &mut buf,
        );
        let script = String::from_utf8(buf).unwrap();
        assert!(script.contains("agentpocket"));
        assert!(script.contains("pull"));
    }

    #[test]
    fn local_kimi_host_uses_self_tailnet_entry_or_loopback() {
        use agentpocket_core::model::{Backend, ServerConfig};
        let servers = vec![
            ServerConfig::new("a", "self", "100.64.0.2", 20580, "", Backend::Kimi),
            ServerConfig::new("b", "other", "100.64.0.9", 58627, "", Backend::Kimi),
        ];
        assert_eq!(
            pick_local_kimi_host(20580, Some("100.64.0.2"), &servers),
            "100.64.0.2"
        );
        assert_eq!(
            pick_local_kimi_host(58627, Some("100.64.0.2"), &servers),
            "127.0.0.1"
        );
        assert_eq!(pick_local_kimi_host(20580, None, &servers), "127.0.0.1");
    }

    #[test]
    fn a2a_permission_mode_env_defaults_manual_and_rejects_unknown() {
        assert_eq!(parse_a2a_permission_mode(None).unwrap(), "manual");
        assert_eq!(parse_a2a_permission_mode(Some("  ")).unwrap(), "manual");
        assert_eq!(parse_a2a_permission_mode(Some("YOLO")).unwrap(), "yolo");
        assert_eq!(parse_a2a_permission_mode(Some("auto")).unwrap(), "auto");
        let error = parse_a2a_permission_mode(Some("never")).unwrap_err();
        assert!(error.contains("AGENTPOCKET_A2A_PERMISSION_MODE"));
    }
}
