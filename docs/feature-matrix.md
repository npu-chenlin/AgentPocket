# 功能矩阵

“支持”表示该组件已有对应入口或实现；不表示三个组件共享完全相同的界面。

| 功能 | Android | Desktop | Daemon |
| --- | :---: | :---: | :---: |
| 打开 Kimi Code / dsh / OpenCode Web | 支持 | 支持（主窗口内嵌视图） | — |
| 保存、编辑、删除服务连接 | 支持 | 支持 | 读取同机共享配置 |
| 拖拽排序服务连接 | 支持 | — | — |
| 自动识别 Kimi / dsh / OpenCode | 支持 | 支持 | 状态探测支持 |
| 在线状态与活跃会话 | 支持 | 支持 | `status` 一次性探测 |
| 完成、失败、等待回答、等待审批通知 | 支持 | 支持 | — |
| 后台持续监听 | Android 服务 | 托盘常驻 | — |
| 悬浮入口与表情反馈 | 支持 | — | — |
| 手机配对 / 服务连接同步 | 扫码 | 生成/接收二维码 | — |
| 节点发现 | — | 支持 | `peers` |
| A2A 工作区发现、跨节点派发、会话续接和任务回调（Kimi Code） | — | — | `a2a` CLI、A2A v1 服务 |
| A2A 并发等待、审批回复和任务取消 | — | — | `wait` / `respond` / `cancel` |
| 拉取/推送 Kimi 配置 | — | 支持 | `pull` / `push` |
| Kimi Code CLI 查询/升级 | — | 节点面板触发 | `kimi` |
| Kimi Web 状态与重启 | — | 节点面板触发 | `kimi-web status/restart` |
| Kimi Web 启用与停用 | — | — | `kimi-web enable/disable` |
| 更新方式 | 应用内检查并提示 APK 更新 | 随 Release 提供安装包 | 每 24 小时检查、可手动更新 |

## 不属于当前范围

- AgentPocket 不替代 Kimi Code、dsh 或 OpenCode 的模型调用、工作区创建和会话执行逻辑。
- Android 当前不能新建 dsh 工作区；请在电脑浏览器中创建后再从手机使用已有会话。
- Daemon 不是通用服务器监控平台，也不会替用户管理 Tailscale、系统防火墙或所有 Agent 类型。
