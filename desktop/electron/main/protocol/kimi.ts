/**
 * Kimi 2.8 WebSocket 协议。
 *
 * 全局 `session` 帧是忙碌、待交互与回合结果的唯一来源；订阅会话后的
 * `item.*` / `task.*` / `turns` 帧只用来补充活动行与后台任务数。
 * 哪些帧产生通知、忙碌怎么算，直接决定用户看到的"正在做什么"和提醒时机。
 */

import type { AgentEvent, AgentEventKind, ProtocolState } from "./state";

const DEFAULT_TITLE = "点击查看 Kimi 会话";

/** 命令预览：取首个非空行并截断，避免把整段脚本塞进界面。 */
function commandPreview(inputText: string): string {
  const firstLine =
    inputText
      .split(/\r?\n/)
      .map((line) => line.trim())
      .find((line) => line.length > 0) ?? "";
  const MAX = 80;
  // 按码点而不是 UTF-16 码元计数，否则含 emoji 的命令会算错长度。
  const characters = [...firstLine];
  return characters.length > MAX ? `${characters.slice(0, MAX).join("")}…` : firstLine;
}

const SUBAGENT_TOOLS = new Set(["Agent", "AgentSwarm", "Task"]);

function displayName(name: string): string {
  return SUBAGENT_TOOLS.has(name) ? "子代理" : name;
}

function toolDisplay(name: string, command: string | null | undefined): string {
  return command ? `${name} · ${command}` : name;
}

function str(value: unknown): string {
  return typeof value === "string" ? value : "";
}

function titleOf(title: string): string {
  return title.length === 0 || title === "null" ? DEFAULT_TITLE : title;
}

/** display 按工具种类给出不同的可读摘要，取第一个非空值；没有 display 时用原始输入。 */
function toolPreview(item: Record<string, unknown>): string {
  const display = item.display as Record<string, unknown> | undefined;
  if (!display) return commandPreview(str(item.input_text));
  switch (str(display.kind)) {
    case "command": return commandPreview(str(display.command));
    case "search": return commandPreview(str(display.query));
    case "url_fetch": return commandPreview(str(display.url));
    case "file_io": return commandPreview(str(display.path));
    case "skill_call": return commandPreview(str(display.args));
    default: return commandPreview(str(display.summary));
  }
}

/** 能从 item 得到活动行的三种类型；其他类型返回 null。 */
function itemActivityText(item: Record<string, unknown>): string | null {
  switch (str(item.type)) {
    case "tool_call": {
      const name = displayName(str(item.name) || "工具");
      const preview = toolPreview(item);
      return toolDisplay(name, preview.length > 0 ? preview : null);
    }
    case "reasoning":
      return "思考中";
    case "assistant_message":
      return "输出中";
    default:
      return null;
  }
}

/** 事件去重键：同一状态重发时键相同，通知不会重复。 */
function eventKey(session: Record<string, unknown>, frame: Record<string, unknown>): string {
  return str(session.updated_at) || str(frame.event_created_at);
}

/**
 * 全局 session 帧：唯一的忙碌/待交互/回合结果来源。
 *
 * 只在**观察到跃迁**时提醒：基线里已存在的状态不通知，否则重连会把旧状态
 * 重放成一轮假通知。
 */
function handleSessionFrame(
  serverId: string,
  frame: Record<string, unknown>,
  now: Date,
  state: ProtocolState,
): AgentEvent[] {
  const session = frame.session as Record<string, unknown> | undefined;
  const id = str(session?.id);
  if (!session || id.length === 0) return [];

  const change = str(frame.change);
  if (change === "deleted" || change === "archived") {
    state.removeSession(id);
    return [];
  }

  const activity = str(session.activity) || "idle";
  const pending = str(session.pending_interaction) || "none";
  const outcome = str(session.last_turn_outcome);

  // 跃迁判定要在覆盖旧状态之前取。
  const seen = state.titles.has(id);
  const previousPending = state.activities.get(id)?.pending ?? null;
  const wasTurn = state.rawBusy.has(id) && !state.mainTurnInactive.has(id);

  state.titles.set(id, titleOf(str(session.title)));
  if (isBusyActivity(activity)) {
    state.rawBusy.add(id);
    if (activity === "background") state.mainTurnInactive.add(id);
    else state.mainTurnInactive.delete(id);
  } else {
    state.rawBusy.delete(id);
    state.mainTurnInactive.delete(id);
    state.bgRunning.delete(id);
  }
  state.applyEffectiveBusy(id);
  // 待审批/待回答在活动行优先展示，none 时回落相位文本。
  if (state.busy.has(id)) {
    state.activityFor(id).pending =
      pending === "approval" || pending === "question" ? pending : null;
  }

  const events: AgentEvent[] = [];
  if (seen) {
    const key = eventKey(session, frame);
    if (previousPending !== pending) {
      const kind: AgentEventKind | null =
        pending === "approval"
          ? "approvalRequired"
          : pending === "question"
            ? "questionRequired"
            : null;
      if (kind) {
        const prefix = kind === "approvalRequired" ? "approval" : "question";
        events.push(buildEvent(serverId, id, kind, `${prefix}:${key}`, now, state));
      }
    }
    // 主回合离开 turn 即结束；interrupted 与 failed 都按失败提醒。
    if (wasTurn && activity !== "turn") {
      const kind: AgentEventKind =
        outcome === "failed" || outcome === "interrupted" ? "failed" : "completed";
      events.push(buildEvent(serverId, id, kind, `turn:${key}`, now, state));
    }
  }
  return events;
}

/** 会话是否还在跑：turn 是主回合活跃，background 是只剩后台任务。 */
export function isBusyActivity(activity: string): boolean {
  return activity === "turn" || activity === "background";
}

/** 订阅回执里的后补数据：最后一个仍在跑的回合的末尾 item 就是当前活动行。 */
function seedActivity(frame: Record<string, unknown>, state: ProtocolState): void {
  const sessionId = str(frame.session_id);
  const turns = Array.isArray(frame.turns) ? frame.turns : [];
  const last = turns[turns.length - 1] as Record<string, unknown> | undefined;
  if (!last || str(last.status) !== "running") return;
  const items = Array.isArray(last.items) ? last.items : [];
  for (let i = items.length - 1; i >= 0; i--) {
    const text = itemActivityText(items[i] as Record<string, unknown>);
    if (text !== null) {
      if (sessionId.length > 0 && state.busy.has(sessionId)) {
        state.activityFor(sessionId).display = text;
      }
      return;
    }
  }
}

/** task.list 替换整组运行中任务，task 增量维护单个任务的运行状态。 */
function handleTaskFrame(frame: Record<string, unknown>, state: ProtocolState): void {
  const sessionId = str(frame.session_id);
  if (sessionId.length === 0) return;

  const running = new Set(state.bgRunning.get(sessionId) ?? []);
  if (str(frame.type) === "task.list") {
    running.clear();
    const tasks = Array.isArray(frame.tasks) ? frame.tasks : [];
    for (const raw of tasks) {
      const task = raw as Record<string, unknown>;
      const taskId = str(task.task_id);
      if (taskId.length > 0 && str(task.status) === "running") running.add(taskId);
    }
  } else {
    const taskId = str(frame.task_id);
    if (taskId.length === 0) return;
    if (str(frame.status) === "running") running.add(taskId);
    else running.delete(taskId);
  }

  if (running.size > 0) state.bgRunning.set(sessionId, running);
  else state.bgRunning.delete(sessionId);
  state.applyEffectiveBusy(sessionId);
}

function buildEvent(
  serverId: string,
  sessionId: string | null,
  kind: AgentEventKind,
  eventKey: string,
  now: Date,
  state: ProtocolState,
): AgentEvent {
  const title = sessionId ? (state.titles.get(sessionId) ?? null) : null;
  return {
    serverId,
    sessionId,
    sessionTitle: title,
    kind,
    eventKey,
    body: null,
    occurredAt: now,
  };
}

/** 解析一帧服务端推送，返回需要提醒用户的事件。 */
export function parseFrame(
  serverId: string,
  text: string,
  now: Date,
  state: ProtocolState,
): AgentEvent[] {
  // 解析失败要暴露出来：静默丢弃协议帧只会让问题变得无从查起。
  let message: unknown;
  try {
    message = JSON.parse(text);
  } catch (error) {
    throw new Error(`kimi frame is not valid JSON: ${(error as Error).message}`);
  }
  if (typeof message !== "object" || message === null || Array.isArray(message)) {
    throw new Error("kimi frame must be a JSON object");
  }
  const frame = message as Record<string, unknown>;
  const eventType = str(frame.type);

  // 只关心主 agent：子代理的回合事件一律忽略。
  const agentId = str(frame.agent_id);
  if (agentId.length > 0 && agentId !== "main") return [];

  switch (eventType) {
    case "session":
      return handleSessionFrame(serverId, frame, now, state);

    case "item.started":
    case "item.ended": {
      const sessionId = str(frame.session_id);
      const item = frame.item as Record<string, unknown> | undefined;
      if (!item || sessionId.length === 0 || !state.rawBusy.has(sessionId)) return [];
      const text = itemActivityText(item);
      if (text !== null) state.activityFor(sessionId).display = text;
      return [];
    }

    case "turns":
      seedActivity(frame, state);
      return [];

    case "task.list":
    case "task":
      handleTaskFrame(frame, state);
      return [];

    // 命令回执、心跳与各类状态快照都不驱动界面。
    case "response":
    case "ping":
    case "interaction":
    case "agent":
    case "context":
    case "goal":
    case "todo":
    case "notice":
    case "turn.started":
    case "turn.ended":
    case "item.delta":
      return [];

    default:
      return [];
  }
}
