---
name: cross-device-a2a
description: Orchestrate independent agents on other AgentPocket devices with parallel dispatch, multi-turn continuation, approvals, and result collection.
---

# Cross-device A2A

Use the AgentPocket MCP tools to coordinate a star topology: the local agent dispatches and aggregates; each remote node executes in its own Kimi workspace.

1. Call `list_nodes`, then `list_workspaces` for each selected node. Pick the workspace Agent whose name matches the work.
2. To continue existing work, call `list_sessions` and pass the returned session ID as `context_id`. Otherwise omit `context_id` to create a new Kimi session.
3. Call `dispatch_task` once per independent worker. These calls return immediately; save each complete TaskRef, which contains server, workspace_id, and task_id.
4. Call `wait_tasks` with the full TaskRef array. Use `any` when one result unblocks the next step and `all` when aggregating. A timeout returns current states and never cancels remote work.
5. On an `input_required` task, show the full approval or question payload to the user before calling `respond_interaction`. Never guess an approval decision. The interaction response is submitted through the task's A2A channel.
6. For a terminal task, call `reply_task` to create a refinement in the same context. It automatically references the old task. Do not try to reopen a terminal task.
7. Read Artifacts and result references from `get_task`; let the agents agree on Git branches, shared files, or returned values for each task.
8. Call `cancel_task` only when the user explicitly asks to stop remote work. A `wait_tasks` timeout or cancelled local wait leaves the remote task running.
9. If a duplicate message is rejected while the original is running, use the original TaskRef with `get_task` or wait instead of resubmitting it.

Remote Kimi sessions are ordinary Kimi Web sessions. The user can inspect or manually answer them on the worker. Avoid sending a simultaneous prompt to a session that the user has taken over.
