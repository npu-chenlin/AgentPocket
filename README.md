# AgentPocket

[![Release](https://img.shields.io/github/v/release/npu-chenlin/AgentPocket?label=release&sort=semver)](https://github.com/npu-chenlin/AgentPocket/releases)
[![License](https://img.shields.io/github/license/npu-chenlin/AgentPocket)](LICENSE)
[![Stars](https://img.shields.io/github/stars/npu-chenlin/AgentPocket?style=flat&label=stars)](https://github.com/npu-chenlin/AgentPocket)
[![Platform](https://img.shields.io/badge/platform-Android%20%7C%20Desktop%20%7C%20Daemon-informational)](docs/feature-matrix.md)

**简体中文** | [English](README.en.md)

Kimi Code、DeepSeek Harness（dsh）和 OpenCode 都跑在你自己的电脑上。AgentPocket 让你在手机或另一台电脑上连进这些服务，在任务需要你的时候收到提醒，并且能在多台机器之间同步 Kimi Code 配置。连接走 Tailscale，设备需要在同一个 Tailnet 里。

模型调用、工作区、会话都留在 Kimi、dsh 或 OpenCode 那边。AgentPocket 只做连接、提醒和节点维护。

## 各端分工

| 组件 | 主要能力 |
| --- | --- |
| Android | 内嵌 Agent 页面，保存多套服务连接，后台监听状态并推送任务通知，侧边有悬浮入口，可扫码与桌面端互传连接 |
| Desktop（Electron） | 托盘常驻，状态监控与通知，多标签分屏工作区，悬浮球面板，服务连接导入导出，手机配对，节点管理 |
| Daemon（Linux） | 节点发现，Kimi 配置分发，Kimi CLI 升级，Kimi Web 生命周期，自动更新 |

支持的后端：Kimi Code、DeepSeek Harness（dsh）、OpenCode。

桌面端每个标签是一个独立的 `WebContentsView`，会话和草稿互不影响。把标签拖到窗口边缘可以左右或上下分屏，几个 Agent 并排跑，拖放时只有半透明的标签影子跟着光标。悬浮球贴在窗口边缘，点一下打开服务面板。Agent 页面在应用窗口里打开，不用切到系统浏览器。细节见 [docs/desktop.md](docs/desktop.md)。

## 界面

| 手机端 | 桌面端 |
| --- | --- |
| ![手机端](docs/demo.jpg) | ![桌面端](docs/desktop.jpg) |

## 快速开始

### 前提

电脑和手机都装 [Tailscale](https://tailscale.com/download)，登录到同一个 Tailnet。电脑上再启动一个 Agent 服务。

Kimi Code（macOS / Linux）：

```shell
curl -fsSL https://code.kimi.com/kimi-code/install.sh | bash
kimi web --dangerous-bypass-auth --host 0.0.0.0 --port 58627
```

`--dangerous-bypass-auth` 会关掉 Agent 服务自带的访问认证，只应该在可信的 Tailscale 网络里用。

DeepSeek Harness（需要 Node.js 18+）：

```shell
npx -y @deepseek-ai/dsh web --trusted-host <Tailscale IP>
```

网络受限时换 npm 镜像：

```shell
npx -y --registry=https://registry.npmmirror.com @deepseek-ai/dsh web --trusted-host <Tailscale IP>
```

dsh 默认只监听 `127.0.0.1`。手机访问不到的话，在电脑上把 Tailscale 地址转发到本地端口：

```shell
socat TCP-LISTEN:3080,bind=<Tailscale IP>,reuseaddr,fork TCP:127.0.0.1:3080
```

OpenCode（用 [OpenCode](https://opencode.ai) 安装，需要 Node.js 18+）：

```shell
OPENCODE_SERVER_PASSWORD='你的密码' opencode serve --hostname 0.0.0.0 --port 4096
```

OpenCode 默认也只听 `127.0.0.1`，`--hostname 0.0.0.0` 让它监听 Tailscale 地址。v2 起 Web 和 API 都要求登录：设了 `OPENCODE_SERVER_PASSWORD` 之后，客户端必须用 HTTP Basic 认证，用户名固定是 `opencode`（`OPENCODE_SERVER_USERNAME` 目前被服务端忽略）。

### 添加服务连接

| 后端 | 地址示例 | token 字段 |
| --- | --- | --- |
| Kimi | `http://<Tailscale IP>:58627` | 可选访问令牌 |
| dsh | `http://<Tailscale IP>:3080` | 启动行（`dsh web: http://…?token=…`），客户端拿它换会话 cookie |
| OpenCode | `http://<Tailscale IP>:4096` | 登录密码，或 `用户名:密码`（默认用户 `opencode`） |

dsh 的 token 字段直接粘 `dsh web` 打印的那行启动行即可。客户端用其中的 launch token 向 dsh 换一张会话 cookie，换来的 cookie 有效期 30 天，dsh 重启也不会失效，所以正常使用时不用反复填。只有 cookie 过期或换了访问地址时才需要重新粘一次。

OpenCode 这边，服务端密码就是 `OPENCODE_SERVER_PASSWORD`，把它填进 token 字段，填 `opencode:密码` 或只填密码都行。Android 由 WebView 的认证回调自动应答，Desktop 由 Electron 为这个服务的 origin 补齐 Basic 凭据，两边都不会弹登录框，凭据也不会发给别的站点。OpenCode v2 的前端自己从 `/api/project` 和 `/api/session` 读项目和会话，所以通过 LAN 或 Tailscale IP 访问时，不需要 AgentPocket 预先准备浏览器本地的项目注册表。

### 安装

安装包在 [GitHub Releases](https://github.com/npu-chenlin/AgentPocket/releases) 下载。

- Android 装 APK，签名与历史版本一致，可以直接覆盖安装
- Linux 桌面端装 `deb`，里面已经带上 `agentpocket` 命令行，装到 `/usr/local/bin/agentpocket`
- Linux 节点可以不装桌面端，直接跑 `agentpocket-x86_64-linux-musl`，或用安装脚本，见 [docs/daemon.md](docs/daemon.md)
- Windows 有 `Setup.exe`，macOS 需要自己构建，两边都还没做正式发布验证

各端的使用与构建：[Android](docs/android.md)、[Desktop](docs/desktop.md)、[Daemon](docs/daemon.md)。完整能力矩阵见 [docs/feature-matrix.md](docs/feature-matrix.md)。

## 两种配置同步

两个功能名字都带「同步」，作用范围不同：

- **手机配对 / 服务连接同步**：Android 和 Desktop 之间用二维码互传保存的服务连接列表。导出内容可能包含 token，别公开分享。
- **节点间 Kimi 配置分发**：桌面端节点面板或 daemon 在 Tailnet 内 `pull` / `push` `~/.kimi-code/config.toml`。它不涉及手机，也不会改动 Android 上的服务连接列表。

## 常见问题

- **提示连接失败或找不到服务**：先确认电脑和手机在同一个 Tailnet，地址填 `<Tailscale IP>` 而不是 `127.0.0.1`。
- **手机上打不开 dsh**：dsh 默认只监听本机，先在电脑上做 `socat` 转发，命令见上面。
- **OpenCode 连不上或一直转圈**：确认服务端已经设了 `OPENCODE_SERVER_PASSWORD`，并且 AgentPocket 的 token 字段填的是同一个密码。
- **token 会被同步出去吗**：会。服务连接导出和二维码都包含凭据，请按密钥对待。

## 安全边界

- AgentPocket 是非官方客户端，与 Moonshot AI/Kimi、DeepSeek、OpenCode 官方没有隶属关系。
- Tailscale 只负责网络可达性。防火墙、端口转发和可信网络需要你自己配置。
- Kimi 的 `--dangerous-bypass-auth`、daemon 的节点端点、以及 Kimi 配置分发都依赖 Tailnet 本身的信任边界。节点间的 mesh 端点用明文 HTTP 且没有独立鉴权，只在可信 Tailnet 内使用。
- 服务连接导出文件、桌面端配置和二维码可能包含访问凭据（包括 OpenCode 登录密码）。不要提交到公开仓库，也不要发给不可信的人。
- OpenCode v2 的 Web/API 默认要求登录。AgentPocket 会带着 Basic 凭据访问你信任的服务地址，凭据不会发给其他站点。
- daemon 安装脚本会用 sudo 安装 systemd 服务。运行前请自己看一眼脚本内容、发布资产和目标机器。
- Windows 和 macOS 桌面端还没有做过正式发布验证。

## 文档

- [概念与术语](docs/concepts.md)：节点、Agent 服务、服务连接、会话、任务/回合，以及两种同步
- [Android](docs/android.md)：移动端使用、通知、悬浮入口、扫码和构建
- [Desktop](docs/desktop.md)：托盘、状态监控、服务连接管理、手机配对、节点面板和构建
- [Daemon](docs/daemon.md)：Linux 节点安装、命令、Kimi 管理和安全边界
- [功能矩阵](docs/feature-matrix.md)：Android、Desktop、Daemon 的能力边界

## License

[MIT](LICENSE)
