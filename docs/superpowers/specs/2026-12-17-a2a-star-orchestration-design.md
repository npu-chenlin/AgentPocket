# AgentPocket 跨设备 A2A 星形协作设计

日期：2026-12-17
状态：设计已获用户口头确认，待书面 spec 审阅

## 1. 背景与目标

AgentPocket 已具备 daemon、Kimi Web 服务管理、共享服务器配置和 stdio MCP 入口。当前 `ask_remote` 直接调用远端 Kimi Web，创建会话后轮询结果，存在串行工具调用、无法并行派发、多轮旧回复误判和缺少标准任务生命周期等问题。

目标是在 daemon 中集成官方 A2A Rust SDK，使每台从机成为标准 A2A Server，主控通过 A2A Client 编排多个从机，再由主控 Kimi Code 通过 MCP 使用这些能力。

核心结果：

- 一个主控向多个从机派发任务，从机并行执行并向主控反馈；从机之间不直接通信。
- 节点间完整采用 A2A v1 语义，不自定义一套相似的任务协议。
- 提供 JSON-RPC、HTTP+JSON/REST 和 SSE；gRPC 与 SLIMRPC 不在本次范围内。
- A2A 对话真实写入从机 Kimi Web，用户可在从机查看、审批和人工接管。
- 主控可发现从机现有工作区及工作区中的已有会话，并接管会话继续协作。
- 主控可看到审批与问题详情，并通过 A2A 消息扩展提交回答或审批决定。

## 2. 已确认的关键决策

1. 执行者是从机上的 Kimi Agent，AgentPocket 提供通用编排和通信元能力。
2. 代码同步、数据放置和产物交换方式由各 Agent 按任务协商，AgentPocket 不内置固定 Git 或文件同步流程。
3. 支持多轮追问、调参重跑、结构化问题和审批。
4. 工作区通过独立 A2A Agent 暴露；A2A 请求不携带 `cwd`。
5. 完整覆盖 A2A v1 核心任务语义、流式订阅和推送配置，传输采用 JSON-RPC、REST、SSE。
6. TaskStore 位于从机 daemon 并持久化；主控只保存调用关联和展示所需的句柄。
7. 不保留旧 MCP 工具、旧 cwd 调用或旧关联记录兼容层，所有入口和内部模块直接采用本设计。
8. 官方 Rust SDK 保持原样，不 vendored、不增加私有 hook。重复 messageId 仅在原任务已有可用结果时返回原任务；进行中或结果未决的重复请求直接报错，调用方取得 taskId 后使用 Subscribe。Push 使用官方默认 SSRF 防护，支持公网 HTTP/HTTPS 和 Tailnet `100.64.0.0/10`。

## 3. 总体架构

```text
主控 Kimi Code
    │ MCP Client
    ▼
主控 AgentPocket MCP（MCP Server + A2A Client）
    │ A2A v1：JSON-RPC / REST / SSE
    ├────────────────────┐
    ▼                    ▼
从机 B daemon           从机 C daemon
A2A Server              A2A Server
    │ Kimi Web HTTP        │ Kimi Web HTTP
    ▼                    ▼
本机 Kimi Web           本机 Kimi Web
    │                    │
    ▼                    ▼
Kimi Agent              Kimi Agent
```

同一 `agentpocket` 二进制包含 A2A Client 和 Server：

- `agentpocket serve` 启动现有 mesh 端点和新的 A2A Server。
- `agentpocket mcp` 在主控侧嵌入 A2A Client，无需依赖主控 mesh 在线。
- 从机 daemon 只访问本机 Kimi Web；Kimi Web token 不通过 A2A 传输。AgentPocket 管理的 bypass-auth 服务通过 `127.0.0.1` 调用；手工启动且启用 token 的服务使用从机本地配置中的凭据，缺失或失效时返回明确的本地配置错误。

主控使用 `ServerConfig.host` 定位从机，A2A 默认端口为 48721；`ServerConfig.port` 表示 Kimi Web 端口。`list_nodes` 返回对应的 Agent Card 目录 URL。配置支持显式 `a2a_url` 时优先使用显式值。从机未提供 A2A 监听时返回明确的部署错误。

## 4. 工作区即 A2A Agent

### 4.1 工作区来源

从机 daemon 通过本机 `GET /api/v1/workspaces` 动态获取已注册工作区，字段包括：

- `id`
- `root`
- `name`
- `kind`
- `additional_dirs`
- `session_count`
- `last_opened_at`

每个工作区生成独立 Agent Card。Agent 的 `tenant` 使用 Kimi `workspace_id`，所有该 Agent 的任务都在此工作区中执行。

默认 Agent Card 对应显式配置的默认工作区；未配置时使用最近打开的工作区。目录发现接口始终返回所有可选 Agent Card，主控不需要依赖默认选择。

### 4.2 端点布局

```text
GET /.well-known/agent-card.json
GET /workspaces/{workspace_id}/.well-known/agent-card.json
JSON-RPC /a2a/v1
REST      /a2a/rest
```

每张 Agent Card 声明：

- A2A `protocolVersion = 1.0`
- `tenant = workspace_id`
- JSON-RPC 与 HTTP+JSON 接口
- `streaming = true`
- `pushNotifications = true`
- 支持的输入、输出 media type
- `urn:agentpocket:workspaces:1`：工作区与会话目录
- `urn:agentpocket:kimi-context:1`：使用已有 Kimi sessionId 作为 contextId
- `urn:agentpocket:interactions:1`：结构化审批与问题应答

### 4.3 不再暴露 cwd

新 A2A 调用只选择 Agent/tenant，不传路径。Executor 创建会话时使用：

```json
{"workspace_id": "<tenant workspace id>"}
```

不使用已弃用的 `metadata.cwd`。主控看到的是工作区名称和 Agent Card URL，从机绝对路径仅用于本地校验。

同一 `contextId` 固定属于一个 tenant；跨工作区继续工作时选择另一个 Agent 并创建新 context。

## 5. A2A v1 能力覆盖

| 能力 | 实现语义 |
|---|---|
| Agent Card | 每工作区一张，支持标准发现与能力协商 |
| Send Message | 创建或继续任务；新任务立即返回 Task，不等待 Kimi 回合结束 |
| Send Streaming Message | 先返回 Task，再按顺序推送状态与 Artifact 事件 |
| Get Task | 返回当前状态、Artifact 和按 `historyLength` 截取的 history |
| List Tasks | 支持 context/status/时间过滤、Artifact 开关、游标分页和更新时间倒序 |
| Cancel Task | 调用本机 Kimi `:cancel`，按真实结果迁移到 `canceled` |
| Subscribe to Task | 首帧为当前 Task，随后广播有序事件，终态关闭 |
| Push Config CRUD | 持久化配置，按标准 webhook payload 至少尝试投递一次 |
| Version Negotiation | 处理 `A2A-Version: 1.0`，不支持的版本返回标准错误 |
| Multi-turn | context 关联会话；input-required 续同一 task，终态后的 refinement 创建新 task |
| Messages / Artifacts | 状态沟通使用 Message，任务输出使用 Artifact |

`extendedAgentCard` 本期不声明支持，调用时按规范返回不支持。Agent Card 只声明实际支持的 content type，不支持的输入返回 `ContentTypeNotSupportedError`。

## 6. A2A 与 Kimi Web 的映射

### 6.1 标识映射

| A2A | Kimi Web / AgentPocket |
|---|---|
| `tenant` | `workspace_id` |
| `contextId` | 与 `session_id` 一对一关联的 opaque ID |
| `taskId` | daemon 生成的任务 UUID |
| `messageId` | 客户端请求去重键 |
| Task history | 本任务关联的 user/agent 消息 |
| Artifact | 本任务产生的 assistant 结果及文件/结构化内容 |
| `referenceTaskIds` | 后续任务关联的前序任务 |

新建 context 时，请求处理器预生成 opaque `contextId` 并绑定 tenant，Executor 再用 tenant 创建 Kimi 会话，持久化 `contextId ↔ session_id` 映射。A2A 客户端不依赖 Kimi sessionId 的格式。

daemon 也接受客户端传入已有 Kimi `session_id` 作为 `contextId`，但仅当对应会话存在且属于当前 tenant 时接受；已有映射则继续使用原 opaque ID，否则返回错误。Agent Card 通过扩展说明这一接管规则。

### 6.2 Prompt 关联与幂等

使用已核实的接口：

```text
PUT /api/v1/sessions/{session_id}/prompts/{prompt_id}
```

- daemon 为每次 Kimi prompt 生成独立 `prompt_id`；A2A task 可包含多个 prompt。
- 初始 Task 在发送前持久化为 `submitted`，记录 task/context/tenant/message/prompt 的映射和内容指纹。
- 相同 `messageId`、相同 tenant 和相同内容指纹重复到达时，若原任务已有可用结果则返回已有 Task；指纹不同、原任务仍在执行或结果未决时直接报错，不在 handler 内等待重复请求。
- 网络结果不明确时先查询 prompt 状态；只有能够确认未被接受时才使用相同 `prompt_id` 重试，不生成第二次执行。
- Kimi 返回的 `turn_id`、`accepted_as` 和 `prompt_id` 用于关联回合；缺少关联 ID 时保持任务未决并对账，不使用旧回合计数推断完成。

### 6.3 内容映射

- A2A text Part 映射为 Kimi text content block。
- 文件和结构化 Part 仅在 Kimi 对应 content block 已验证支持时开放，否则明确返回不支持。
- assistant 最终结果形成 Task Artifact；进度、追问和审批信息使用 status Message。
- 大结果保留在 Kimi 会话中，A2A 按 Artifact 和 history 规则返回，不用 MCP 文本截断作为任务存储边界。

### 6.4 模型与权限配置

- 新建 context 时的模型解析顺序：调用方显式指定 > 工作区 Agent 默认模型 > 从机 `/api/v1/models` 中的 Kimi Code 托管模型 > 列表首项。
- 新会话通过已核实的 `agent_config.model` 设置模型，失败时返回具体模型和 `[model.not_configured]` 原因。
- 接管已有 context 时沿用会话当前模型，不重新绑定。
- 新会话默认使用人工审批；各工作区 Agent 可在从机配置默认 permission mode，主控只能请求，不能静默提升权限。

## 7. 任务状态机

标准状态：

```text
submitted → working → completed
                    → failed
                    → canceled
                    → rejected
submitted/working → input_required → working
                    → auth_required → working
```

规则：

- prompt 已持久化但尚未被 Kimi 接受，或 `accepted_as=queue` 后仍在排队：`submitted`，status Message 说明排队状态。
- 关联 prompt 成为 active 并正在运行：`working`。
- 关联的新 Kimi turn 成功结束：`completed`。
- 关联 turn 失败：`failed`，保留错误码与原因。
- Kimi 取消成功：`canceled`。
- pending approval/question：`input_required`，携带完整交互信息。
- Task 到终态后不可重启或修改结果。
- 终态后的追问使用同 context，并通过 `referenceTaskIds` 创建新 Task。
- `input_required` 的追问或交互应答沿用同一 taskId/contextId，可产生新的 Kimi prompt 或 interaction response。
- 只根据 task 当前关联的 prompt/turn 判定结果，禁止使用会话中旧 turn 的全局摘要作为新任务完成证据。

同一 Kimi 会话由多个 A2A Task 共享时，Kimi 的 queue 保证串行执行；每个 Task 独立跟踪自己的 prompt 和结果。

## 8. 工作区与已有会话发现

A2A `ListTasks` 只返回 A2A Task，不把 Kimi 会话伪装成 Task。daemon 另外提供 AgentPocket 目录扩展：

```text
GET /agentpocket/v1/workspaces
GET /agentpocket/v1/workspaces/{workspace_id}/sessions
```

工作区目录返回对应 Agent Card URL。会话目录来自：

```text
GET /api/v1/sessions?workspace_id=...&archived=false
```

支持分页，返回 `id`、标题、`workspace_id`、activity、pending interaction、更新时间和 Kimi Web URL。

接管已有会话不需要私有 attach RPC：

1. 主控从目录中选择 `session_id`。
2. 在标准 SendMessage 中设置 `contextId = session_id`。
3. daemon 验证会话与 tenant 的归属并记录当前关联位置。
4. 创建首个 A2A Task，只跟踪此后新提交的 prompt/turn。

已有历史由 Kimi 会话自然提供上下文，不回填为虚假的 A2A Task。会话正忙时新 prompt 按 Kimi queue 规则处理；pending interaction 映射到对应 Task 或返回明确状态。

## 9. 审批与问题

已核实的 Kimi 接口：

```text
GET  /api/v1/sessions/{session_id}/interactions
POST /api/v1/sessions/{session_id}/interactions/{interaction_id}
POST /api/v1/sessions/{session_id}:cancel
```

daemon 将 approval/question 的完整 request 映射为 `input_required` 的 status Message，至少保留：

- `interaction_id`
- kind、agent_id、tool_call_id
- approval 的 tool_name、action、tool_input_display、expires_at
- question 的问题、选项和允许的回答形式
- Kimi Web session URL

主控 `wait_tasks` 或 `get_task` 遇到 `input_required` 立即返回，不继续空等到超时。

交互应答通过同一 task 的 SendMessage 完成，使用 AgentPocket 声明的结构化 Data Part/Message metadata 扩展：

- approval：interaction_id + approved/rejected/cancelled，可选 scope/feedback/selected_label。
- question：interaction_id + answers，保留 single/multi/other/multi_with_other/skipped 形式。

daemon 校验后调用 Kimi interaction response API。用户仍可直接在从机 Kimi Web 处理；daemon 检测到交互结束后继续任务。远程批准与详细请求内容必须一起提供，避免盲批。

## 10. 流式、推送与取消

### 10.1 SSE

daemon 的 Kimi 适配器轮询本机会话和 turn 变化，Task 事件进入有序事件总线：

- 每个事件带单调递增的本地序号。
- 一个 Task 的多个订阅者收到相同顺序的事件。
- 首帧总是当前 Task，避免 Get 与 Subscribe 之间丢状态。
- 某个订阅断开不影响 Task 或其他订阅。
- 终态事件发出后关闭流。

首版可以只产生状态变化和完整 Artifact 事件，不承诺 token 级流式转发；这仍满足 A2A 流式任务生命周期语义。

### 10.2 Push

- Create/Get/List/Delete 使用标准 TaskPushNotificationConfig。
- webhook 使用 `application/a2a+json` 和配置中的认证信息。
- 每次事件至少尝试一次，使用有限次数指数退避和 10 秒级请求超时。
- 客户端按 taskId 和事件内容幂等处理重复通知。
- 使用官方 `HttpPushSender` 的默认 SSRF 防护与重定向检查，不增加自定义 transport。公网 HTTP/HTTPS 和 Tailnet `100.64.0.0/10` 均可使用；loopback 仅在隔离测试中按官方测试开关处理；凭据不写日志。

### 10.3 Cancel

- 仅 submitted/working/input_required/auth_required 可尝试取消。
- 调用 Kimi `:cancel`，可传 `agent_id=main` 和需要的 `include_background`。
- 返回 `cancelled=false` 时保持原状态并返回标准 `TaskNotCancelableError` 或仍在执行的 Task。
- 已终态任务返回标准不可取消错误，绝不伪造 canceled。

## 11. MCP 主控接口

MCP 只提供新 A2A 工具。跨工具统一使用 `TaskRef = {server, workspace_id, task_id}`，其中 workspace_id 作为 A2A tenant；`dispatch_task` 返回完整 TaskRef 和 contextId。A2A Client 必须读取该 workspace_id 对应的专属 Agent Card，不能用默认工作区卡片替代。

- `list_nodes()`：列配置中的 A2A 节点和目录 URL。
- `list_workspaces(server)`：列工作区及 Agent Card。
- `list_sessions(server, workspace_id, ...)`：列已有会话。
- `dispatch_task(server, workspace_id, prompt, context_id?, reference_task_ids?, message_id, model?)`：非阻塞 SendMessage。
- `reply_task(task: TaskRef, prompt, ...)`：终态后在同 context 创建 refinement Task；input-required 时续原 Task。
- `get_task(task: TaskRef, history_length?)`：标准 GetTask。
- `wait_tasks(tasks: TaskRef[], mode=any|all, timeout_seconds)`：跨节点并发 GetTask，任一终态或 input-required 按 mode 返回。
- `respond_interaction(task: TaskRef, interaction_id, response)`：结构化审批/问题应答。
- `cancel_task(task: TaskRef)`：标准 CancelTask。

主控不再提供 `ask_remote`、旧 `check_remote`、旧 `cwd` 参数或 `remote-calls.json` 关联记录。MCP 返回的权威数据均来自从机 A2A TaskStore；主控重启后凭完整 TaskRef 直接恢复查询。

MCP 的 tools/call 改为有界并发处理，stdout 仅用锁保证单行消息完整。`dispatch_task` 不阻塞，`wait_tasks` 内部并发查询多个从机，长时间等待不妨碍 ping 和其他工具调用。

## 12. 持久化与恢复

从机 daemon 数据目录新增 A2A 存储，采用带跨进程锁和原子写入的持久化 TaskStore：

- Task、status、history、Artifact 或其 Kimi 引用
- tenant/context/task/message/prompt/turn 映射
- messageId 去重记录与内容指纹
- 事件序号
- push notification configs
- 必要的交互映射

内容较大的完整对话仍以 Kimi Web 为源，TaskStore 保存 A2A 状态和可重建结果的引用。写失败必须在发送远程副作用前返回错误；发送后的状态更新失败通过恢复流程对账。

恢复规则：

- daemon 重启后重新加载未终态 Task，通过 prompt_id/turn_id 查询 Kimi。
- 对发送结果不明确的 Task，用相同 prompt_id 查询或幂等重试。
- 主控 MCP 重启后凭 taskId 继续 GetTask，无需重建会话。
- Kimi 会话被删除时 Task 进入 failed，并保留可诊断原因。
- 外部人工修改会话不回写已终态 Task；进行中的 Task 只跟踪自己的 prompt/turn。

## 13. 安全边界

- A2A Server 默认与 mesh 一样仅允许回环和 Tailscale `100.64.0.0/10`；首期部署为 tailnet 内 HTTP。
- 不对公网开放。需要跨不受信网络时，另行配置 TLS 和 A2A 标准认证后再暴露。
- 工作区列表完全来自本机 Kimi Web 已注册工作区，不提供任意路径浏览或任意 cwd 执行。
- tenant、context、session 归属在每次 SendMessage/Get/List/Cancel/交互应答时校验。
- Kimi Web token 仅保存在从机并用于本机调用，不进入 Agent Card、A2A 消息、MCP 输出或日志。
- 审批默认保持人工决定；自动审批只能由从机明确的 permission mode 配置启用。
- ListTasks 与目录接口只展示同一信任边界内允许的资源。

## 14. 错误与边界情况

| 场景 | 行为 |
|---|---|
| 从机离线 | MCP 返回目标不可达；已有远端 Task 状态不变 |
| 工作区不存在 | Agent Card/目录请求返回明确 not found |
| context 不属于 tenant | 拒绝 SendMessage，不创建新会话替代 |
| 重复 messageId | 相同内容返回原 Task，不同内容报错 |
| prompt 响应丢失 | 使用相同 prompt_id 对账或幂等重试 |
| 会话正忙 | 使用 Kimi queue，Task 保持 submitted/working |
| 等待超时 | 只结束本次等待，远程任务继续 |
| MCP 客户端取消等待 | 停止本地等待，不调用远程 CancelTask |
| 远程 CancelTask | 调 Kimi `:cancel`，按结果迁移 |
| 审批/问题 | input_required，主控显示详情，可从主控或从机处理 |
| 人工追加对话 | 进行中不混淆 prompt 关联；终态 Task 保持不变 |
| 历史会话接管 | 接受已有 contextId，只跟踪接管后的新 prompt |
| 不支持的内容或操作 | 返回对应标准 A2A 错误 |

## 15. 代码组织

预计新增或调整：

- `daemon/src/a2a_server.rs`：Axum/Tokio Server、Agent Card、tenant 路由、事件总线。
- `daemon/src/a2a_executor.rs`：A2A AgentExecutor 与 Kimi Web 适配。
- `daemon/src/a2a_store.rs`：持久化 TaskStore、去重、分页和 push configs。
- `daemon/src/a2a_client.rs`：主控 A2A Client 封装。
- `daemon/src/kimi_web_api.rs`：本机 Kimi Web API 类型与调用。
- `daemon/src/remote_agent.rs`：删除，旧直连协议和关联记录逻辑不再保留。
- `daemon/src/mcp.rs`：全新 A2A 工具和有界并发。
- `daemon/src/main.rs`：`serve` 启动 A2A Server。
- `daemon/Cargo.toml`：官方 `a2a-lf`、`a2a-server-lf`、`a2a-client-lf`、Tokio/Axum 所需依赖；不引入 gRPC/SLIMRPC。

现有 mesh 继续使用 tiny_http 和 48720；A2A 使用独立端口 48721，避免为本次迁移重写 mesh。实现后删除 `mcp.rs` 顶部“无 list_sessions、单 worker”等旧注释并更新相关文档。

## 16. 验证与验收

### 16.1 单元与协议测试

- Agent Card 的 tenant、接口、版本和能力声明。
- Send/Get/List 的过滤、historyLength、includeArtifacts、游标分页和排序。
- Task 终态不可变、context/tenant 归属、input-required 同 task 续答、终态后新 task。
- messageId 去重、prompt_id 幂等恢复、旧回复不误判。
- SSE 首帧、顺序、多订阅者、终态关闭和断线重订。
- Push CRUD、认证头、至少一次投递、重复通知和删除幂等。
- Cancel 成功、失败和终态不可取消。
- approval/question 全类型映射与应答。
- 工作区/会话目录分页和已有会话接管。

### 16.2 互操作验证

使用官方 `a2acli` 和另一官方语言 SDK 分别完成：

1. 发现工作区 Agent Card。
2. SendMessage 创建任务。
3. GetTask/ListTasks 查询。
4. SendStreamingMessage 和 Subscribe 接收事件。
5. input-required 应答。
6. CancelTask。
7. Push config CRUD 与 webhook 接收。

### 16.3 真实端到端验收

- 主控一次向两台从机派发任务，两边并行执行，主控汇总结果。
- 从机 Kimi Web 显示完全相同的用户指令、工具执行和 assistant 回复。
- 主控看到完整审批并在主控批准；从机 Web 同步显示审批结束。
- 在从机 Web 人工追加一轮后，主控继续同 context 工作，结果归属正确。
- 主控发现并接管一个已有工作区会话。
- 主控 MCP 重启、从机 daemon 重启后均能恢复任务查询。
- 新 MCP 工具列表只包含本设计的 A2A 工具。

## 17. 实施顺序

1. 引入官方 SDK，完成单工作区 Agent Card、Executor 和持久化 TaskStore 骨架。
2. 打通 SendMessage/GetTask/ListTasks，使用 workspace_id 和幂等 prompt。
3. 实现完整任务状态机、多轮、终态后 refinement 和已有 context 接管。
4. 实现 SSE、Subscribe、Cancel 和 Push 全量语义。
5. 实现工作区/会话目录及审批/问题应答。
6. 用全新 A2A 工具替换现有 MCP 实现，加入并发派发与批量等待。
7. 增加跨机协作 Skill，完成官方 SDK 互操作与真实三机验收。

每个阶段保持现有 mesh 和 Kimi Web 服务管理可用；完整 A2A 能力以第 16 节全部通过作为完成标准。
