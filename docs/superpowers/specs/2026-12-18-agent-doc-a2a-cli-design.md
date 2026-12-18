# AgentPocket 内嵌 Agent 文档与 A2A CLI 设计

日期：2026-12-18
状态：已与用户确认，待实现

## 1. 背景与目标

AgentPocket 已经提供 A2A 服务（48721）、MCP stdio server 和节点管理 CLI，但 Agent 如果不接 MCP，就没有一套可发现的调用方式：

- 跨节点 A2A 的 `dispatch / wait / reply / cancel` 目前只通过 MCP 暴露，CLI 没有对应命令。
- 远端 Agent 访问节点时，除了 Agent Card 和目录接口，没有可读的使用说明。

目标：

- 把面向 Agent 的使用手册直接编进 `agentpocket` 二进制，不额外维护独立文档或 Skill 文件。
- 通过 `agentpocket doc` 和 A2A HTTP 端点提供同一份文档。
- 新增 `agentpocket a2a` CLI，复用现有 A2A client，使 Agent 不依赖 MCP 也能完成跨节点任务编排。
- 在 Agent Card 中声明 `documentationUrl`，让远端 Agent 能自描述地找到文档。

非目标：

- 不删除或弱化现有 MCP 入口。
- 不引入新的鉴权机制，继续沿用回环和 Tailnet 来源限制。
- 不新增 `docs/agent.md`、`SKILL.md` 等独立文档文件。

## 2. 文档单一来源

新增 `daemon/src/agent_doc.rs`，用 Rust 常量保存重写后的 Agent 使用手册：

```rust
pub const AGENT_DOC: &str = r#"..."#;
```

- 删除 `skills/cross-device-a2a/SKILL.md` 及空的 `skills/` 目录。
- 不新增独立 Markdown 文档文件。
- 文档内容覆盖：
  - AgentPocket 节点、A2A 端口 `48721`、workspace 与会话模型
  - `agentpocket doc`、`agentpocket a2a` 全部命令和 JSON 示例
  - Agent Card、工作区/会话目录、HTTP 文档端点
  - 任务状态、审批/提问、取消、重复消息语义
  - Tailnet 信任边界和错误约定
- 文档不包含真实主机名、token、工作区名或本机路径。

## 3. CLI

### 3.1 `agentpocket doc`

打印 `AGENT_DOC` 到 stdout，不需要读取配置。

### 3.2 `agentpocket a2a`

复用 `mcp_tools::RealOps` / `a2a_client`，与现有 MCP 工具行为一致。子命令：

| 命令 | 作用 |
| --- | --- |
| `agentpocket a2a nodes` | 列出配置中的 Kimi 节点和 Card URL |
| `agentpocket a2a workspaces <node>` | 列出节点上的工作区 |
| `agentpocket a2a sessions <node> <workspace_id> [--page-token <token>]` | 列出工作区已有会话 |
| `agentpocket a2a dispatch <node> <workspace_id> --prompt <text> [--context-id <id>] [--message-id <id>] [--model <model>] [--reference-task-id <id>]...` | 非阻塞派发任务 |
| `agentpocket a2a get --task-ref <json> [--history-length <n>]` | 查询任务 |
| `agentpocket a2a wait --task-ref <json>... [--mode all\|any] [--timeout-seconds <n>]` | 并发等待任务 |
| `agentpocket a2a reply --task-ref <json> --prompt <text>` | 续跑或同上下文追问 |
| `agentpocket a2a respond --task-ref <json> --interaction-id <id> --response <json>` | 提交审批或问题回答 |
| `agentpocket a2a cancel --task-ref <json>` | 取消任务 |

约定：

- `<node>` 支持配置中的服务器 id 或名称。
- `--task-ref` 接受完整的 TaskRef JSON：`{"server":"...","workspace_id":"...","task_id":"..."}`；`wait` 可重复传入多个。
- 所有 `a2a` 命令向 stdout 输出 pretty JSON，错误写入 stderr 并返回非零退出码。
- `wait` 默认 `--mode all`、`--timeout-seconds 60`。
- `respond` 的 `--response` 必须是 JSON 对象。

## 4. HTTP 自描述

- A2A 服务新增 `GET /agentpocket/v1/doc`，返回 `AGENT_DOC`，响应类型为 `text/markdown; charset=utf-8`。
- 该路由沿用现有回环/Tailnet 来源围栏。
- 默认 Agent Card 和所有工作区 Agent Card 都设置：

```text
documentationUrl = <public_base_url>/agentpocket/v1/doc
```

## 5. 文档与测试

- 更新现有 `docs/daemon.md`：移除对 Skill 文件的说明，补充 `agentpocket doc`、`agentpocket a2a` 和 HTTP 文档端点。
- 测试覆盖：
  - `AGENT_DOC` 非空且包含关键命令；
  - `/agentpocket/v1/doc` 返回 200、正确 Content-Type 和文档内容；
  - 默认和工作区 Agent Card 包含正确的 `documentationUrl`；
  - `a2a` CLI 参数映射到 `RealOps` 的参数。
- 验证：`cargo test --manifest-path daemon/Cargo.toml` 通过；构建并部署后，用 `agentpocket doc` 与 `agentpocket a2a` 对真实节点完成一次发现、并发派发、等待和取结果。
