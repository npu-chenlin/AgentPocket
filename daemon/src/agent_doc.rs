//! 编译进二进制的面向 Agent 使用手册；`agentpocket doc` 与 A2A HTTP 端点共用。

pub const AGENT_DOC: &str = r#"# AgentPocket Agent 使用手册

AgentPocket daemon 运行在 Tailnet 内的 Linux 节点上，提供节点发现、Kimi Code/Kimi Web 管理，以及标准 A2A v1 服务。主控 Agent 可以通过 `agentpocket a2a` CLI 直接编排其他节点。`agentpocket doc` 会在任意节点打印本手册；A2A 服务也通过 `GET /agentpocket/v1/doc` 提供同一份内容。

## 调用约定

控制方 Agent 在 Bash 中直接运行 `agentpocket a2a ...` 子命令，不要用 `curl` 手写 A2A JSON-RPC、SSE、工作区查询或回调请求。CLI 会自动解析节点、读取工作区专属 Agent Card、携带 tenant、管理 `task_ref` 和回调登记；直接拼 HTTP 请求容易漏掉租户、回调和任务引用。

- 先运行 `agentpocket a2a nodes` 和 `agentpocket a2a workspaces <node>`；工作区名称不确定时按名称匹配，多个候选时向用户确认，仍不确定就复制完整 `workspace_id`。
- 查询已有会话后把返回的 `session_id` 作为 `--context-id`；该会话必须属于所选 `workspace_id`。
- 远端 agent 自己执行任务时可以使用本机工具或 Kimi 接口，不需要控制方用 `curl` 代劳。

## 端口与信任边界

- `48720`：mesh 节点端点（节点发现、配置同步、Kimi 管理）。
- `48721`：A2A 服务；每个 Kimi 工作区是一个独立的 A2A Agent。
- 这两个端口只接受回环和 Tailnet（`100.64.0.0/10`）来源；节点间使用明文 HTTP。不要把端口暴露到公网或不可信局域网。
- 文档、Agent Card 和 A2A 消息都不包含 Kimi Web token。

## 关键概念

- **节点（node / server）**：可用配置别名/id、Tailscale 主机名（`a2a nodes` 的 `hostname`）或 Tailscale IP 指定。`a2a nodes` 会合并本机配置与 Tailscale 在线探测（探测 `48720 /info`，含本机），显示 `online` 和 `version`；未写入配置但在线的 AgentPocket 节点也可直接访问，无需安装 Desktop。
- **工作区（workspace）**：节点上的 Kimi 工作区，id 形如 `wd_xxx`；A2A 的 tenant 就是 workspace id。
- **会话（session）**：Kimi 会话；A2A 的 `contextId` 与 session 一一关联。可以传入已有 session id 作为 `contextId` 接管会话。
- **任务（task）**：一次 A2A 执行，状态为 `SUBMITTED`、`WORKING`、`COMPLETED`、`FAILED`、`CANCELED`、`REJECTED` 或 `INPUT_REQUIRED`。
- **TaskRef**：任务的完整引用，JSON 格式如下，后续查询/回复/取消都要原样保存：

```json
{"server":"<节点名或 id>","workspace_id":"<workspace_id>","task_id":"<task_id>"}
```

## CLI 快速开始

所有 `agentpocket a2a` 命令向 stdout 输出格式化的 JSON，错误写入 stderr 并返回非零退出码。

```sh
# 列出配置节点与 Tailscale 在线探测到的 AgentPocket 节点
agentpocket a2a nodes

# 列出节点工作区
agentpocket a2a workspaces <node>

# 查看工作区已有会话（可选）
agentpocket a2a sessions <node> <workspace_id> [--page-token <token>]

# 非阻塞派发任务；保存返回结果中的 task_ref
# 默认回调当前 Kimi 会话（KIMI_CODE_SESSION_ID）；也可 --callback-session <id> 或 --no-callback
agentpocket a2a dispatch <node> <workspace_id> --prompt "任务内容" \
  [--context-id <id>] [--message-id <id>] [--model <provider/name>] \
  [--reference-task-id <task_id>]... [--callback-session <session_id>] [--no-callback]

# 并发等待一个或多个任务；超时不会取消远端任务
agentpocket a2a wait \
  --task-ref '{"server":"<node>","workspace_id":"<workspace_id>","task_id":"<task_id>"}' \
  --mode all --timeout-seconds 60

# 查询任务状态、历史与 Artifact
agentpocket a2a get --task-ref '<TaskRef JSON>' [--history-length <n>]

# 回复：非终态任务续同一 task；终态任务在同一 context 创建新任务并引用旧任务
agentpocket a2a reply --task-ref '<TaskRef JSON>' --prompt "补充要求"

# 提交审批或问题回答
agentpocket a2a respond --task-ref '<TaskRef JSON>' \
  --interaction-id <id> --response '{"kind":"approval","interaction_id":"<id>","decision":"approved"}'

# 取消任务
agentpocket a2a cancel --task-ref '<TaskRef JSON>'
```

CLI 参数备注：

- `dispatch` 的 `--reference-task-id` 可重复传入多个。
- `wait` 的 `--task-ref` 可重复传入多个；`--mode` 为 `all` 或 `any`，默认 `all`；`--timeout-seconds` 默认 `60`。
- `respond` 的 `--response` 必须是 JSON 对象；提问回答形如 `{"kind":"question","interaction_id":"<id>","answers":{...}}`。

## 工作流约定

1. 先调用 `nodes`，再对目标节点调用 `workspaces`，选择名称匹配的工作区。
2. 续写已有工作时可先调用 `sessions`，把返回的 session id 作为 `context_id`；否则省略 `context_id` 新建 Kimi 会话。
3. 独立任务用 `dispatch` 并行派发（立即返回，不等待执行）。保存每个完整的 `task_ref` 和 `context_id`。
4. 用 `wait` 聚合结果；超时只返回当前状态，不会取消远端任务。
5. 任务返回 `TASK_STATE_INPUT_REQUIRED` 时，查看任务状态消息中的完整交互 data（审批或问题），向用户确认后再 `respond`，不要猜测审批结果。
6. 终态任务不能重开；用 `reply` 在同一上下文创建后续任务。
7. 只有用户明确要求停止远端工作时才调用 `cancel`。
8. 若派发时提示重复 `messageId` 且原任务未完成，不要重发；使用原 `task_ref` 调用 `get` 或 `wait`。

## 任务回调

`dispatch` 默认把 `KIMI_CODE_SESSION_ID` 作为原 Kimi 会话登记到本机 daemon，并通过 A2A PushNotificationConfig 把远端任务的终态或 `INPUT_REQUIRED` 事件推回本机。daemon 在目标会话空闲后调用 Kimi Web API 提交一条 `[AgentPocket A2A 回调]` prompt（`delivery=queue`），让原 agent 继续处理结果；不会直接改会话文件。若调用方已经用 `wait` / `get` 同步拿回结果，CLI 会标记已消费，避免重复回调。

- `--callback-session <id>`：显式指定回调会话
- `--no-callback`：关闭回调
- `--callback-session` 的会话必须存在于本机 Kimi Web；空闲会话会被唤醒，忙碌会话排队到当前 turn 之后。

## 权限与审批

A2A 新建的 Kimi 会话使用从机 daemon 的 `AGENTPOCKET_A2A_PERMISSION_MODE`：

- 未设置或 `manual`：Always Ask，每个需要审批的工具调用都返回 `INPUT_REQUIRED`。
- `yolo`：Ask When Needed，常规读写和命令自动执行，风险操作、提问和计划仍会询问。
- `auto`：Never Ask，全部自动执行，仅 Plan 模式计划等待确认。

从机管理员在 `agentpocket.service` 中设置该环境变量并重启 daemon；主控无法通过 A2A 提升权限。

## HTTP 与 Agent Card

A2A 服务端点位于 `<节点>:48721`：

- 文档：`GET /agentpocket/v1/doc`，返回本手册（`text/markdown`）。
- 默认 Agent Card：`GET /.well-known/agent-card.json`。
- 工作区 Agent Card：`GET /workspaces/{workspace_id}/.well-known/agent-card.json`。Card 中的 `documentationUrl` 指向本手册。
- 工作区目录：`GET /agentpocket/v1/workspaces`。
- 工作区会话目录：`GET /agentpocket/v1/workspaces/{workspace_id}/sessions`。
- JSON-RPC：`POST /a2a/v1`；HTTP+JSON REST：`/a2a/rest`；流式与订阅使用 SSE。
- 请求的 tenant 是 `workspace_id`；A2A 不接收文件系统 `cwd`，工作区来自节点本机 Kimi Web 注册项目。

## 错误与诊断

- 节点不可达：检查 Tailnet 连通性和节点 `48720/48721` 监听。
- 工作区不存在：先用 `workspaces` 查询当前节点注册的工作区。
- `INPUT_REQUIRED`：人工审批或提问，需查看完整交互内容后 `respond`，或在从机 Kimi Web 处理。
- `FAILED`：查看任务状态消息和失败原因；新会话模型解析失败通常会在任务状态中给出明确原因。
"#;

#[cfg(test)]
mod tests {
    use super::AGENT_DOC;

    #[test]
    fn agent_doc_covers_cli_and_http_surfaces() {
        assert!(AGENT_DOC.contains("agentpocket doc"));
        assert!(AGENT_DOC.contains("agentpocket a2a dispatch"));
        assert!(AGENT_DOC.contains("agentpocket a2a wait"));
        assert!(AGENT_DOC.contains("/agentpocket/v1/doc"));
        assert!(AGENT_DOC.contains("documentationUrl"));
        assert!(AGENT_DOC.contains("TASK_STATE_INPUT_REQUIRED"));
        assert!(AGENT_DOC.contains("不要用 `curl`"));
        assert!(AGENT_DOC.contains("--callback-session"));
        assert!(!AGENT_DOC.trim().is_empty());
    }
}
