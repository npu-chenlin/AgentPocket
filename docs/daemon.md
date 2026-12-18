# Daemon（节点守护进程）

Daemon 是运行在 Linux 节点上的 AgentPocket 服务。它让 Desktop 能发现节点、分发 Kimi Code 配置，并远程维护 Kimi CLI 与 Kimi Web。

## 安装

安装脚本从 GitHub 最新 Release 下载对应架构的二进制，安装 systemd 服务并设置开机启动：

```shell
curl -fsSL https://raw.githubusercontent.com/npu-chenlin/AgentPocket/main/scripts/install.sh | sudo bash
```

脚本支持 `x86_64` 和 `aarch64/arm64`。交互式安装时可选择安装/升级 Kimi Code CLI 并生成 Kimi Web 服务。

安装前应检查脚本和 Release 资产；脚本会使用 sudo 写入 `/usr/local/bin/agentpocket`、systemd 服务和 Bash 补全文件。

## 常用命令

以下命令通常以安装 daemon 的服务用户运行；需要时使用 `sudo -u <服务用户>`，不要混用不同用户的 HOME。

| 命令 | 作用 |
| --- | --- |
| `agentpocket peers` | 发现 Tailnet 内的 AgentPocket 节点 |
| `agentpocket status` | 一次性探测本机配置的 Agent 服务 |
| `agentpocket pull <节点>` | 拉取远端 `~/.kimi-code/config.toml` 覆盖本地；旧文件备份为 `.bak` |
| `agentpocket pull <节点> --dry-run` | 预览拉取结果，不写入文件 |
| `agentpocket push <节点>` | 将本机 Kimi 配置发送给目标节点 |
| `agentpocket kimi [节点]` | 查询本机或目标节点的 Kimi CLI 版本 |
| `agentpocket kimi [节点] --upgrade` | 安装/升级 Kimi CLI |
| `agentpocket kimi-web status` | 查看 Kimi Web 状态 |
| `agentpocket kimi-web enable` | 启动并注册 Kimi Web 服务连接 |
| `agentpocket kimi-web restart [--force]` | 重启；有活跃会话时默认拒绝，`--force` 忽略保护 |
| `agentpocket kimi-web disable` | 停止并移除 Kimi Web 服务 |
| `agentpocket update` | 手动检查并更新 daemon |
| `sudo agentpocket uninstall` | 停止并移除 daemon 与服务；配置目录保留 |
| `agentpocket completions <shell>` | 输出 bash/zsh/fish 等补全脚本 |
| `agentpocket doc` | 打印编进二进制的 Agent 使用手册 |
| `agentpocket a2a <子命令>` | 跨节点 A2A 编排（`nodes`/`workspaces`/`sessions`/`dispatch`/`get`/`wait`/`reply`/`respond`/`cancel`） |

> `kimi-web enable` 优先复用已有的 `kimi-web.service`（用户级 `~/.config/systemd/user/kimi-web.service` 或系统级 `/etc/systemd/system/kimi-web.service`）；都不存在时才生成**用户级** systemd 单元。无头服务器上没人登录，而用户级单元默认不会在无人登录的开机场景启动——所以安装脚本会执行 `loginctl enable-linger <服务用户>`。`agentpocket kimi-web status` 会显示 linger 是否就绪。

## 配置与共享

同机同用户的 Desktop 与 Daemon 共用服务连接配置目录 `~/.local/share/com.local.agentpocket.desktop/config.json`，但 Daemon 不依赖 Desktop 安装：文件不存在时按空配置运行，`agentpocket kimi-web enable` 会按需创建自身条目，A2A 节点通过 Tailscale 探测自动发现。`config.json` 里的条目主要用于自定义别名、Kimi Web 端口/凭据和桌面端连接管理。Kimi Code 配置位于 `~/.kimi-code/config.toml`，两者是不同文件，也对应两种不同的同步功能。

## A2A 星形协作

Daemon 在 `serve` 模式下同时启动标准 A2A v1 服务，监听 `0.0.0.0:48721`，只允许回环和 Tailnet 来源访问。每个 Kimi 工作区对应一个 A2A Agent：

- 发现卡片：`/.well-known/agent-card.json`（默认工作区）或 `/workspaces/{workspace_id}/.well-known/agent-card.json`；`documentationUrl` 指向 `/agentpocket/v1/doc`。
- 文档：`/agentpocket/v1/doc` 返回与 `agentpocket doc` 相同的内嵌使用手册。
- 标准绑定：JSON-RPC `/a2a/v1`、HTTP+JSON `/a2a/rest`，流式响应和订阅使用 SSE。
- 工作区目录：`/agentpocket/v1/workspaces`；已有会话：`/agentpocket/v1/workspaces/{workspace_id}/sessions`。
- `agentpocket a2a nodes` 合并 `config.json` 与 Tailscale 在线探测（`48720 /info`），`<node>` 支持配置别名、Tailscale 主机名和 Tailscale IP；未配置但在线的 AgentPocket 节点也能直接查询。
- A2A 请求以 `workspace_id` 作为 tenant，不接收文件系统 `cwd`；工作区来自本机 Kimi Web 已注册项目。
- 任务状态、映射和 Push 配置持久化在 daemon 数据目录的 `a2a-tasks.json`、`a2a-push.json`。
- A2A 回调登记持久化在 `a2a-callbacks.json`，主控 daemon 通过 `POST /agentpocket/v1/callbacks/{id}` 接收远端任务状态事件。
- A2A 新会话的权限模式由从机 daemon 环境变量 `AGENTPOCKET_A2A_PERMISSION_MODE` 决定：`manual`（默认，Always Ask）、`yolo`（Ask When Needed）、`auto`（Never Ask）。主控不能通过 A2A 提升权限。示例：在 systemd 单元中加入 `Environment=AGENTPOCKET_A2A_PERMISSION_MODE=yolo` 后重启 daemon。

服务使用官方 `a2a-server-lf` 的任务、流式订阅、取消与 Push 实现。Push webhook 采用官方默认 SSRF 防护：支持公网 HTTP/HTTPS 和 Tailnet `100.64.0.0/10`，拒绝 loopback 和 RFC 1918 私网等目标。tailnet 内主控也可使用 `get_task` 或 SSE，无需配置 Push。

A2A 会话仍是普通 Kimi Web 会话，可在从机查看、审批和人工继续。审批和提问以 `input_required` 状态及完整交互内容返回，可以通过 `respond_interaction` 提交回答，也可在从机 Kimi Web 处理。

重复 `messageId` 只在原任务已经终态或等待输入时返回原任务；原任务仍在执行或结果未决时立即报错，调用方应保存派发返回的 TaskRef 并用 `get_task` / `wait_tasks` 查询，不重复派发。

## A2A CLI 与任务回调

Agent 通过 `agentpocket a2a` 直接编排跨节点任务（`agentpocket doc` 会打印完整命令和示例）；不要用 `curl` 手写 A2A JSON-RPC/SSE 或工作区查询，CLI 会处理节点、tenant、等待和回调。

```shell
agentpocket doc
agentpocket a2a nodes
```

### 回调原 Kimi 会话

`agentpocket a2a dispatch` 会默认读取 `KIMI_CODE_SESSION_ID` 作为回调目标（可用 `--callback-session <id>` 显式指定，或用 `--no-callback` 关闭）：

1. dispatch 时在主控 daemon 的 `a2a-callbacks.json` 登记目标会话，并把 A2A `TaskPushNotificationConfig` 随任务发给从机；回调地址为本机 Tailnet 地址的 `/agentpocket/v1/callbacks/{id}`，使用随机 token。
2. 从机任务进入终态或 `INPUT_REQUIRED` 时，A2A 官方 push 通知把事件发送到主控 daemon；daemon 用 `get_task` 拉取完整状态与产物。
3. 原 Kimi 会话处于运行中时先暂存，等会话空闲后调用 Kimi Web API `PUT /api/v1/sessions/{session_id}/prompts/{prompt_id}`（`delivery=queue`）提交一条带 `[AgentPocket A2A 回调]` 标记的 prompt，由 Kimi 自己开启或排队下一轮；不直接修改会话文件。
4. 调用方若通过 `agentpocket a2a wait` / `get` 已同步拿回该结果，CLI 会标记该状态已消费，避免重复回调。
5. daemon 启动时和周期扫描未交付记录补发；终态投递成功后清理记录，记录 24 小时过期。

`INPUT_REQUIRED` 回调会附完整交互内容并要求先向用户确认，不自动审批。

部署要求：从机需运行支持工作区、PUT prompt、interactions 和 `:cancel` 的 Kimi Web（由 `agentpocket kimi-web enable` 管理或手工启动），并运行新版 daemon；主控配置中的服务器地址指向节点，A2A 端口固定 48721。旧版 Kimi Code 2.8.x 不包含这些接口，需要先升级 Kimi Code。

手工启动且启用了 bearer token 的 Kimi Web，daemon 会从环境变量 `AGENTPOCKET_KIMI_WEB_TOKEN` 或共享配置中同端口的 Kimi 服务条目读取凭据；token 只用于本机回环调用，不进入 A2A 消息、卡片或日志。

## 安全边界

- Daemon 节点端点监听 `0.0.0.0`，但只允许 Tailnet/回环访问；节点间通信为明文 HTTP，无独立 token 鉴权。
- 因此必须把 Tailnet 视为完整信任边界，不要把 mesh 端口暴露到公网或不可信局域网。
- `pull` 会覆盖本地 Kimi 配置，但会先保留 `config.toml.bak`；执行前可用 `--dry-run` 预览。
- Kimi Web 的管理模式可能监听 `0.0.0.0` 并关闭服务认证，仅应在可信 Tailnet 中启用。
- `kimi --upgrade` 会探测并清理 npm 安装，再执行官方安装流程；升级前确认目标节点和当前服务用户。
- A2A 与 mesh 使用相同边界：端口只应在可信 Tailnet 内开放，Kimi Web token 始终留在从机，不通过 A2A 传输。
- 回调登记使用随机 token，回调端点仍只允许 Tailnet/回环访问；原 Kimi 会话只通过本机 Kimi Web API 接收 prompt。
