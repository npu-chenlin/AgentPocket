# AgentPocket

[![Release](https://img.shields.io/github/v/release/npu-chenlin/AgentPocket?label=release&sort=semver)](https://github.com/npu-chenlin/AgentPocket/releases)
[![License](https://img.shields.io/github/license/npu-chenlin/AgentPocket)](LICENSE)
[![Stars](https://img.shields.io/github/stars/npu-chenlin/AgentPocket?style=flat&label=stars)](https://github.com/npu-chenlin/AgentPocket)
[![Components](https://img.shields.io/badge/components-Android%20%7C%20Desktop%20%7C%20Daemon-informational)](docs/feature-matrix.md)

**简体中文** | [English](README.en.md)

用 AgentPocket 在手机或桌面上访问多台电脑上的 Kimi Code、DeepSeek Harness（dsh）和 OpenCode。任务完成、失败或需要你回答问题、批准操作时，客户端会发出通知。

通过 [A2A 跨设备协作](#a2a-跨设备协作)，本机 Agent 还能把任务交给其他电脑上的 Kimi Code 并行执行，收集结果，或回到已有会话继续追问。

| Android | Desktop |
| --- | --- |
| ![手机端](docs/demo.jpg) | ![桌面端分屏](docs/desktop.png) |

## 安装

从 [GitHub Releases](https://github.com/npu-chenlin/AgentPocket/releases) 下载安装包。只想在手机或桌面上打开已有的 Agent 服务，可以跳过 daemon。

| 组件 | 安装与用途 |
| --- | --- |
| [Android](docs/android.md) | 安装 APK，切换多个服务，通过悬浮入口查看会话，后台接收通知。 |
| [Desktop](docs/desktop.md) | 在托盘监控任务，拖动标签分屏，管理节点。Linux 的 `deb` 包含 `/usr/local/bin/agentpocket`；Windows 和 macOS 的构建方式见桌面端文档。 |
| [Daemon](docs/daemon.md) | Linux 节点可单独运行 `agentpocket-x86_64-linux-musl`，用于 A2A 协作、节点发现、Kimi 配置分发和服务管理。 |

## 连接 Agent 服务

用 [Tailscale](https://tailscale.com/download) 将设备加入同一个 Tailnet。在电脑上启动 Agent 服务，用这台电脑的 Tailscale IP 添加连接。手机和桌面端可以扫码互传连接列表。

| 后端 | 服务地址 | 客户端 token 栏 |
| --- | --- | --- |
| Kimi Code | `http://<Tailscale IP>:58627` | Kimi Web 启动时显示的访问令牌（如有） |
| dsh | `http://<Tailscale IP>:3080` | 粘贴 `dsh web` 打印的完整启动行 |
| OpenCode | `http://<Tailscale IP>:4096` | `OPENCODE_SERVER_PASSWORD` 的值 |

<details>
<summary>启动命令及连接排查</summary>

### Kimi Code（macOS / Linux）

```shell
curl -fsSL https://code.kimi.com/kimi-code/install.sh | bash
kimi web --host 0.0.0.0 --port 58627
```

### DeepSeek Harness（Node.js 18+）

将 `100.64.0.2` 换成服务端的 Tailscale IP：

```shell
npx -y @deepseek-ai/dsh web --trusted-host 100.64.0.2
```

如果 dsh 只监听本机，在同一台电脑上转发端口：

```shell
socat TCP-LISTEN:3080,bind=100.64.0.2,reuseaddr,fork TCP:127.0.0.1:3080
```

### [OpenCode](https://opencode.ai)（Node.js 18+）

```shell
OPENCODE_SERVER_PASSWORD='你的密码' opencode serve --hostname 0.0.0.0 --port 4096
```

</details>

## A2A 跨设备协作

每个远端 Kimi 工作区都是一个 A2A v1 Agent。任务在目标电脑上执行，你可以在 Kimi Web 里查看会话、处理审批或接着聊。

**控制方 Agent 直接运行 `agentpocket a2a` CLI**，不要自己用 `curl` 拼接 A2A JSON-RPC、SSE 或回调请求；节点解析、工作区 tenant、等待、审批和任务完成回调都由 CLI 和 daemon 处理。完整 Agent 手册用 `agentpocket doc` 查看（不能运行 CLI 的客户端可读 `GET http://<节点>:48721/agentpocket/v1/doc`）。

在远端运行 Kimi Web 和 `agentpocket serve`，在本机桌面端添加该节点的 Kimi 连接。

`a2a nodes` 会合并本机配置与 Tailscale 在线探测，`<node>` 可用配置别名、Tailscale 主机名或 Tailscale IP。

例如，让远端 Agent 查一个 Git 项目的最新提交。先从 `nodes` 选节点，再从 `workspaces` 选项目，复制它的 `id`：

```shell
agentpocket a2a nodes
node='worker'  # 替换为节点名称或 ID
agentpocket a2a workspaces "$node"
```

```shell
workspace='wd_example_0123456789ab'  # 替换为工作区 ID
agentpocket a2a dispatch "$node" "$workspace" \
  --prompt '只读查询当前分支，返回最新提交的哈希、标题和时间。'
```

`dispatch` 立即返回，并默认把任务完成结果回调给当前 Kimi 会话（`KIMI_CODE_SESSION_ID`）；不需要时加 `--no-callback`。把输出中完整的 `task_ref` 对象复制给 `ref`，不要只复制 `task_id`：

```shell
ref='{"server":"worker","workspace_id":"wd_example_0123456789ab","task_id":"示例任务 ID"}'
agentpocket a2a wait --task-ref "$ref" --timeout-seconds 60
agentpocket a2a get --task-ref "$ref"
```

- **取结果**：查看 `status.state` 和 `artifacts`。多个任务可重复传入 `--task-ref`，用 `--mode any` 或 `--mode all` 等待。超时不会取消任务。
- **继续会话**：用 `reply` 追问。要接着已有的 Kimi 会话聊，先运行 `agentpocket a2a sessions "$node" "$workspace"`，再给 `dispatch` 加 `--context-id <会话 ID>`。会话必须属于所选工作区。
- **处理审批**：遇到 `TASK_STATE_INPUT_REQUIRED`，先查看 `status.message`，确认后用 `respond` 回答，或在 Kimi Web 处理。要停止任务，用 `cancel`。

[Daemon 文档](docs/daemon.md) · [概念与术语](docs/concepts.md) · [功能矩阵](docs/feature-matrix.md) · [MIT 许可证](LICENSE)
