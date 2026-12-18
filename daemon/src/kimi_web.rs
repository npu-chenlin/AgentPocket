//! kimi web 服务管理：优先复用已有的用户级或系统级 kimi-web.service，
//! 都不存在时才生成用户级 systemd 单元。监听 0.0.0.0、tailnet 内免 token、崩溃自恢复。

use std::path::{Path, PathBuf};
use std::process::Command;

pub const UNIT_NAME: &str = "kimi-web.service";
pub const DEFAULT_PORT: u16 = 58627;
const SYSTEM_UNIT_PATHS: &[&str] = &[
    "/etc/systemd/system/kimi-web.service",
    "/usr/lib/systemd/system/kimi-web.service",
    "/lib/systemd/system/kimi-web.service",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnitScope {
    User,
    System,
}

pub fn unit_path(home: &Path) -> PathBuf {
    home.join(".config/systemd/user").join(UNIT_NAME)
}

/// 单元模板：home/port 参数化，flags 与手工部署的既有单元保持一致。
pub fn render_unit(home: &Path, port: u16) -> String {
    let kimi = home.join(".kimi-code/bin/kimi");
    format!(
        "[Unit]\n\
         Description=Kimi web server (AgentPocket managed)\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={kimi} web --port {port} --host 0.0.0.0 --dangerous-bypass-auth --no-open\n\
         WorkingDirectory={home}\n\
         Restart=on-failure\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        kimi = kimi.display(),
        home = home.display(),
    )
}

fn uid() -> Option<String> {
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

fn systemctl_output(mut cmd: Command, args: &[&str]) -> Result<String, String> {
    let output = cmd
        .args(args)
        .output()
        .map_err(|e| format!("执行 systemctl 失败：{e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() {
        Ok(stdout)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(format!("systemctl {} 失败：{}", args.join(" "), stderr))
    }
}

/// systemctl --user：系统服务进程里没有用户总线环境，缺 XDG_RUNTIME_DIR 时按 uid 补齐。
fn systemctl_user(home: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("systemctl");
    cmd.arg("--user").env("HOME", home);
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        if let Some(uid) = uid() {
            cmd.env("XDG_RUNTIME_DIR", format!("/run/user/{uid}"));
        }
    }
    systemctl_output(cmd, args)
}

fn systemctl_system(args: &[&str]) -> Result<String, String> {
    systemctl_output(Command::new("systemctl"), args)
}

#[derive(Debug, Default)]
pub struct KimiWebStatus {
    pub installed: bool,
    pub active: bool,
    pub port: u16,
    /// 是否开启了 linger。用户级单元只有开了 linger，才会在"无人登录的开机"场景下启动。
    pub linger: bool,
    /// 复用的是系统级单元（`/etc/systemd/system` 等）而不是用户级单元。
    pub system: bool,
}

struct UnitFile {
    scope: UnitScope,
    port: u16,
}

struct ExistingUnit {
    scope: UnitScope,
    port: u16,
    active: bool,
}

fn read_unit_file(scope: UnitScope, path: &Path) -> Option<UnitFile> {
    let content = std::fs::read_to_string(path).ok()?;
    Some(UnitFile {
        scope,
        port: parse_port(&content).unwrap_or(DEFAULT_PORT),
    })
}

fn user_unit_file(home: &Path) -> Option<UnitFile> {
    let path = unit_path(home);
    path.is_file()
        .then(|| read_unit_file(UnitScope::User, &path))
        .flatten()
}

fn system_unit_file(paths: &[&str]) -> Option<UnitFile> {
    paths
        .iter()
        .map(Path::new)
        .find(|path| path.is_file())
        .and_then(|path| read_unit_file(UnitScope::System, path))
}

fn user_unit_active(home: &Path) -> bool {
    systemctl_user(home, &["is-active", UNIT_NAME])
        .map(|s| s.trim() == "active")
        .unwrap_or(false)
}

fn system_unit_active() -> bool {
    systemctl_system(&["is-active", UNIT_NAME])
        .map(|s| s.trim() == "active")
        .unwrap_or(false)
}

fn select_existing(
    user: Option<ExistingUnit>,
    system: Option<ExistingUnit>,
) -> Option<ExistingUnit> {
    match (user, system) {
        (Some(user), Some(system)) => {
            if user.active {
                Some(user)
            } else if system.active {
                Some(system)
            } else {
                Some(user)
            }
        }
        (user, system) => user.or(system),
    }
}

fn existing_unit_in(home: &Path, system_paths: &[&str]) -> Option<ExistingUnit> {
    let user = user_unit_file(home).map(|file| ExistingUnit {
        scope: file.scope,
        port: file.port,
        active: user_unit_active(home),
    });
    let system = system_unit_file(system_paths).map(|file| ExistingUnit {
        scope: file.scope,
        port: file.port,
        active: system_unit_active(),
    });
    select_existing(user, system)
}

fn status_in(home: &Path, system_paths: &[&str]) -> KimiWebStatus {
    let linger = linger_marker().map(|p| p.is_file()).unwrap_or(false);
    match existing_unit_in(home, system_paths) {
        Some(unit) => KimiWebStatus {
            installed: true,
            active: unit.active,
            port: unit.port,
            linger,
            system: unit.scope == UnitScope::System,
        },
        None => KimiWebStatus {
            installed: false,
            active: false,
            port: DEFAULT_PORT,
            linger,
            system: false,
        },
    }
}

pub fn status(home: &Path) -> KimiWebStatus {
    status_in(home, SYSTEM_UNIT_PATHS)
}

/// systemd 为每个开启 linger 的用户在 `/var/lib/systemd/linger` 下放一个空文件。
/// 该目录全局可读，所以判断不需要任何权限，也不必去解析 loginctl 的输出。
fn linger_marker() -> Option<PathBuf> {
    let output = Command::new("id").arg("-un").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let user = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!user.is_empty()).then(|| PathBuf::from("/var/lib/systemd/linger").join(user))
}

/// 未开 linger 时的警告：kimi web 是用户级服务，无头服务器上没人登录时它不会随开机启动。
/// 已开启、或判断不出当前用户时返回 None——宁可不提醒，也不误报。
pub fn linger_warning() -> Option<String> {
    let marker = linger_marker()?;
    if marker.is_file() {
        return None;
    }
    let user = marker.file_name()?.to_string_lossy().to_string();
    Some(format!(
        "⚠ 未开启 linger：kimi web 是用户级服务，无头服务器上没人登录时重启后不会自动启动。\
         请以 root 执行 `loginctl enable-linger {user}`（scripts/install.sh 已包含这一步）。"
    ))
}

/// 从单元 ExecStart 解析 --port；缺省按默认端口。
pub fn parse_port(unit: &str) -> Option<u16> {
    let line = unit.lines().find(|l| l.contains("ExecStart="))?;
    let mut parts = line.split_whitespace();
    while let Some(part) = parts.next() {
        if part == "--port" {
            return parts.next().and_then(|p| p.parse().ok());
        }
    }
    None
}

#[derive(Debug)]
pub struct EnableOutcome {
    pub port: u16,
    pub reused: bool,
    pub system: bool,
}

pub fn enable(home: &Path, port: u16) -> Result<EnableOutcome, String> {
    enable_in(home, port, SYSTEM_UNIT_PATHS)
}

fn enable_in(home: &Path, port: u16, system_paths: &[&str]) -> Result<EnableOutcome, String> {
    if let Some(unit) = existing_unit_in(home, system_paths) {
        let system = unit.scope == UnitScope::System;
        if system {
            if !unit.active {
                systemctl_system(&["enable", "--now", UNIT_NAME]).map_err(|e| {
                    format!(
                        "检测到已有的系统级 {UNIT_NAME}（端口 {}），但启动失败（可能需要 root）：{e}",
                        unit.port
                    )
                })?;
            }
        } else {
            systemctl_user(home, &["enable", "--now", UNIT_NAME])?;
        }
        return Ok(EnableOutcome {
            port: unit.port,
            reused: true,
            system,
        });
    }
    let kimi = home.join(".kimi-code/bin/kimi");
    if !kimi.is_file() {
        return Err("未安装 Kimi Code CLI（先 agentpocket kimi --upgrade）".to_string());
    }
    let path = unit_path(home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, render_unit(home, port)).map_err(|e| e.to_string())?;
    systemctl_user(home, &["daemon-reload"])?;
    systemctl_user(home, &["enable", "--now", UNIT_NAME])?;
    Ok(EnableOutcome {
        port,
        reused: false,
        system: false,
    })
}

pub fn restart(home: &Path) -> Result<(), String> {
    restart_in(home, SYSTEM_UNIT_PATHS)
}

fn restart_in(home: &Path, system_paths: &[&str]) -> Result<(), String> {
    let Some(unit) = existing_unit_in(home, system_paths) else {
        return Err("kimi web 服务未生成（先 agentpocket kimi-web enable）".to_string());
    };
    if unit.scope == UnitScope::System {
        systemctl_system(&["restart", UNIT_NAME])
            .map_err(|e| format!("重启系统级 {UNIT_NAME} 失败（可能需要 root）：{e}"))
            .map(|_| ())
    } else {
        systemctl_user(home, &["restart", UNIT_NAME]).map(|_| ())
    }
}

/// 本机 kimi web 当前活跃会话数（服务异常或未安装时为 0）。
pub fn busy_sessions(home: &Path) -> usize {
    let status = status(home);
    if !status.installed {
        return 0;
    }
    let server = agentpocket_core::model::ServerConfig::new(
        "kimi-web",
        "kimi-web",
        "127.0.0.1",
        status.port,
        "",
        agentpocket_core::model::Backend::Kimi,
    );
    let probe = crate::status::probe_server(&server, std::time::Duration::from_secs(5));
    if probe.online { probe.busy } else { 0 }
}

/// 带会话保护的重启：有活跃会话时非 force 拒绝，避免打断正在运行的任务。
pub fn restart_guarded(home: &Path, force: bool) -> Result<(), String> {
    if !force {
        let busy = busy_sessions(home);
        if busy > 0 {
            return Err(format!(
                "当前有 {busy} 个会话运行中，重启会中断它们；确认后用 --force（或 GUI 二次确认）强制重启"
            ));
        }
    }
    restart(home)
}

pub fn disable(home: &Path) -> Result<(), String> {
    match existing_unit_in(home, SYSTEM_UNIT_PATHS) {
        Some(unit) if unit.scope == UnitScope::System => Err(format!(
            "检测到系统级 {UNIT_NAME}，请以 root 执行 systemctl disable --now {UNIT_NAME} 并移除单元文件"
        )),
        Some(_) => {
            let _ = systemctl_user(home, &["disable", "--now", UNIT_NAME]);
            std::fs::remove_file(unit_path(home)).map_err(|e| e.to_string())?;
            systemctl_user(home, &["daemon-reload"]).map(|_| ())
        }
        None => Err("kimi web 服务未生成".to_string()),
    }
}

/// 把 kimi web 注册进 AgentPocket 服务器列表（host 取 tailscale IP，无则回环；
/// bypass-auth 模式无 token）。返回描述文案。
pub fn register_server_entry(config_dir: &Path, port: u16) -> Result<String, String> {
    let host = tailscale_self_ip().unwrap_or_else(|| "127.0.0.1".to_string());
    let name = agentpocket_core::host::hostname();
    let store = agentpocket_core::config::ConfigStore::new(config_dir.to_path_buf());
    let mut updated = false;
    store
        .update(|current| {
            if let Some(server) = current
                .servers
                .iter_mut()
                .find(|s| s.host == host && s.port == port)
            {
                server.name = name.clone();
                server.backend = agentpocket_core::model::Backend::Kimi;
                updated = true;
                return;
            }
            let id = uuid::Uuid::new_v4().to_string();
            current.servers.push(agentpocket_core::model::ServerConfig::new(
                &id,
                &name,
                &host,
                port,
                "",
                agentpocket_core::model::Backend::Kimi,
            ));
        })
        .map_err(|e| e.to_string())?;
    if updated {
        return Ok(format!("已更新 Agent 服务连接 {name}（{host}:{port}）"));
    }
    Ok(format!("已注册 Agent 服务连接 {name}（{host}:{port}）"))
}

pub(crate) fn tailscale_self_ip() -> Option<String> {
    let bin = agentpocket_core::discovery::find_tailscale_binary()?;
    let output = Command::new(bin).args(["ip", "-4"]).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_unit_matches_deployed_convention() {
        let unit = render_unit(Path::new("/home/u"), 59123);
        assert!(unit.contains(
            "ExecStart=/home/u/.kimi-code/bin/kimi web --port 59123 --host 0.0.0.0 \
             --dangerous-bypass-auth --no-open"
        ));
        assert!(unit.contains("WorkingDirectory=/home/u"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("WantedBy=default.target"));
    }

    #[test]
    fn parse_port_reads_exec_start() {
        let unit = render_unit(Path::new("/home/u"), 59123);
        assert_eq!(parse_port(&unit), Some(59123));
        assert_eq!(parse_port("[Service]\nExecStart=kimi web\n"), None);
    }

    #[test]
    fn status_missing_reports_not_installed() {
        let home = tempfile::tempdir().unwrap();
        let status = status_in(home.path(), &[]);
        assert!(!status.installed);
        assert!(!status.active);
        assert_eq!(status.port, DEFAULT_PORT);
        assert!(!status.system);
    }

    #[test]
    fn enable_without_kimi_binary_fails() {
        let home = tempfile::tempdir().unwrap();
        let error = enable_in(home.path(), DEFAULT_PORT, &[]).unwrap_err();
        assert!(error.contains("未安装"));
    }

    #[test]
    fn existing_user_unit_is_detected_with_its_port() {
        let home = tempfile::tempdir().unwrap();
        let path = unit_path(home.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, render_unit(home.path(), 59123)).unwrap();
        let file = user_unit_file(home.path()).unwrap();
        assert_eq!(file.scope, UnitScope::User);
        assert_eq!(file.port, 59123);
    }

    #[test]
    fn existing_system_unit_is_detected_with_default_port_when_omitted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kimi-web.service");
        std::fs::write(
            &path,
            "[Service]\nExecStart=/home/u/.kimi-code/bin/kimi web --host --dangerous-bypass-auth --no-open\n",
        )
        .unwrap();
        let file = system_unit_file(&[path.to_str().unwrap()]).unwrap();
        assert_eq!(file.scope, UnitScope::System);
        assert_eq!(file.port, DEFAULT_PORT);
    }

    #[test]
    fn select_existing_prefers_active_unit() {
        let user = ExistingUnit {
            scope: UnitScope::User,
            port: 59123,
            active: false,
        };
        let system = ExistingUnit {
            scope: UnitScope::System,
            port: 58627,
            active: true,
        };
        let selected = select_existing(Some(user), Some(system)).unwrap();
        assert_eq!(selected.port, 58627);
        assert_eq!(selected.scope, UnitScope::System);

        let user = ExistingUnit {
            scope: UnitScope::User,
            port: 59123,
            active: true,
        };
        let system = ExistingUnit {
            scope: UnitScope::System,
            port: 58627,
            active: true,
        };
        let selected = select_existing(Some(user), Some(system)).unwrap();
        assert_eq!(selected.port, 59123);
        assert_eq!(selected.scope, UnitScope::User);

        let system = ExistingUnit {
            scope: UnitScope::System,
            port: 58627,
            active: false,
        };
        let selected = select_existing(None, Some(system)).unwrap();
        assert_eq!(selected.scope, UnitScope::System);
    }
}
