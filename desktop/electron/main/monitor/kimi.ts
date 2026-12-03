/**
 * Kimi 2.8 监控。
 *
 * 流程：拉版本 → 拉会话基线 → 连 WebSocket。全局 session 帧驱动忙碌、待交互
 * 与通知；非 idle 会话逐个 subscribe，靠 item/task/turns 帧补充活动行与后台
 * 任务数。订阅会补发整页 turns，所以只订非 idle 会话，转 idle 立即退订。
 * 心跳由服务端每 10 秒 ping 一次驱动，回 pong 即可，无需客户端主动心跳。
 */

import { randomUUID } from "node:crypto";

import { serverBaseUrl, type ServerConfig } from "../model";
import { isBusyActivity, parseFrame } from "../protocol/kimi";
import type { ProtocolState } from "../protocol/state";
import { PinTracker, type MonitorContext } from "./manager";

const DEFAULT_TITLE = "点击查看 Kimi 会话";

function wsUrl(server: ServerConfig): string {
  const base = serverBaseUrl(server);
  const scheme = base.protocol === "https:" ? "wss" : "ws";
  return `${scheme}://${base.host}/api/v1/ws`;
}

/**
 * Kimi 把 Bearer 令牌放在 WebSocket 子协议名里（`kimi-code.bearer.<token>`）。
 * Node 的全局 WebSocket 第二参数只接受子协议名，正好对得上。
 */
function wsProtocol(server: ServerConfig): string | string[] | undefined {
  return server.token ? `kimi-code.bearer.${server.token}` : undefined;
}

function authHeaders(server: ServerConfig): Record<string, string> {
  return server.token ? { Authorization: `Bearer ${server.token}` } : {};
}

async function fetchJson(
  server: ServerConfig,
  url: string,
  token: { isCancelled: boolean },
): Promise<unknown> {
  if (token.isCancelled) throw new Error("cancelled");
  const response = await fetch(url, {
    headers: authHeaders(server),
    signal: AbortSignal.timeout(10_000),
  });
  if (!response.ok) {
    throw new Error(`HTTP ${response.status} ${url}`);
  }
  return response.json();
}

async function fetchTextOrNull(
  server: ServerConfig,
  url: string,
  token: { isCancelled: boolean },
): Promise<string | null> {
  if (token.isCancelled) return null;
  try {
    const response = await fetch(url, {
      headers: authHeaders(server),
      signal: AbortSignal.timeout(10_000),
    });
    if (!response.ok) return null;
    return await response.text();
  } catch {
    return null;
  }
}

/**
 * 从 `/api/v1/meta` 的响应里取版本号。
 *
 * 字段是 `server_version` 不是 `version`。写错不会报错，只会静默变成 null，
 * 看起来像"这个服务没提供版本信息"——所以这条单独导出并测。
 */
export function parseServerVersion(json: string): string | null {
  const value = JSON.parse(json) as { data?: { server_version?: unknown } };
  const version = value.data?.server_version;
  return typeof version === "string" ? version : null;
}

/**
 * 版本号只是展示信息，拿不到不影响监控。
 */
async function fetchVersion(
  server: ServerConfig,
  base: URL,
  context: MonitorContext,
): Promise<void> {
  const text = await fetchTextOrNull(server, new URL("/api/v1/meta", base).toString(), context.token);
  if (text === null) return;
  let version: string | null;
  try {
    version = parseServerVersion(text);
  } catch (error) {
    throw new Error(`meta 返回的不是合法 JSON: ${(error as Error).message}`);
  }
  context.state.serverVersion = version;
}

/**
 * 拉会话基线，重置本地状态。解析失败要报错，不能当成"没有会话"。
 *
 * 基线只有粗粒度状态：忙碌由全局 session 帧后续校准，后台任务数要等订阅后的
 * task.list 补发，这里都先按列表拍平的字段填。
 */
async function fetchBaseline(
  server: ServerConfig,
  base: URL,
  context: MonitorContext,
): Promise<void> {
  const url = new URL("/api/v1/sessions", base);
  url.searchParams.append("archived", "false");
  url.searchParams.append("page_size", "100");

  const value = (await fetchJson(server, url.toString(), context.token)) as {
    data?: { items?: unknown[] };
  };
  const items = value?.data?.items;
  if (!Array.isArray(items)) {
    throw new Error("会话列表缺少 data.items");
  }

  const { state } = context;
  state.titles.clear();
  state.busy.clear();
  state.rawBusy.clear();
  state.mainTurnInactive.clear();
  state.bgRunning.clear();
  state.activities.clear();

  for (const raw of items) {
    const item = raw as Record<string, unknown>;
    const id = typeof item.id === "string" ? item.id : null;
    if (id === null) throw new Error("会话条目缺少 id");

    const rawTitle = typeof item.title === "string" ? item.title : "";
    state.titles.set(id, rawTitle.length === 0 || rawTitle === "null" ? DEFAULT_TITLE : rawTitle);

    const activity = typeof item.activity === "string" ? item.activity : "idle";
    const pending = typeof item.pending_interaction === "string" ? item.pending_interaction : "none";
    if (isBusyActivity(activity)) {
      state.rawBusy.add(id);
      if (activity === "background") state.mainTurnInactive.add(id);
      state.applyEffectiveBusy(id);
      if (state.busy.has(id)) {
        state.activityFor(id).pending =
          pending === "approval" || pending === "question" ? pending : null;
      }
    }
  }

  state.baselineComplete = true;
}

function command(type: "subscribe" | "unsubscribe", sessionId: string): string {
  return JSON.stringify({ type, request_id: randomUUID(), session_id: sessionId });
}

/**
 * 订阅跟上原始忙碌集合：新忙起来的补订，闲下去的退订。
 * 只订非 idle 会话——订阅会补发整页 turns，空闲会话订了也只是浪费。
 */
function syncSubscriptions(socket: WebSocket, state: ProtocolState): void {
  for (const id of state.rawBusy) {
    if (!state.subscribed.has(id)) {
      socket.send(command("subscribe", id));
      state.subscribed.add(id);
    }
  }
  for (const id of [...state.subscribed]) {
    if (!state.rawBusy.has(id)) {
      socket.send(command("unsubscribe", id));
      state.subscribed.delete(id);
    }
  }
}

async function runOnce(context: MonitorContext): Promise<void> {
  const { server, state, token } = context;
  const base = serverBaseUrl(server);

  await fetchVersion(server, base, context);
  await fetchBaseline(server, base, context);

  const pins = new PinTracker(context.pinned);
  pins.emitFinished(context);
  context.emitStatus({ connected: false, error: null });

  const socket = new WebSocket(wsUrl(server), wsProtocol(server));
  await waitForOpen(socket, token);
  context.emitStatus({ connected: true, error: null });

  state.subscribed.clear();
  syncSubscriptions(socket, state);

  try {
    for (;;) {
      if (token.isCancelled) break;
      const message = await nextText(socket, token);
      if (message === null) break; // 连接关闭

      handleMessage(message, context, socket);
      pins.emitFinished(context);

      // 会话事件可能改变了忙碌集合，订阅跟着对齐。
      syncSubscriptions(socket, state);
      context.emitStatus({ connected: true, error: null });
    }
  } finally {
    socket.close();
  }
}

function waitForOpen(socket: WebSocket, token: { isCancelled: boolean }): Promise<void> {
  return new Promise((resolve, reject) => {
    if (token.isCancelled) {
      reject(new Error("cancelled"));
      return;
    }
    socket.addEventListener("open", () => resolve(), { once: true });
    socket.addEventListener("error", () => reject(new Error("WebSocket 连接失败")), {
      once: true,
    });
  });
}

/** 等下一条文本帧；连接关闭返回 null。 */
function nextText(socket: WebSocket, token: { isCancelled: boolean }): Promise<string | null> {
  return new Promise((resolve, reject) => {
    if (token.isCancelled) {
      reject(new Error("cancelled"));
      return;
    }
    const cleanup = () => {
      socket.removeEventListener("message", onMessage);
      socket.removeEventListener("close", onClose);
      socket.removeEventListener("error", onError);
    };
    const onMessage = (event: MessageEvent) => {
      if (typeof event.data === "string") {
        cleanup();
        resolve(event.data);
      }
    };
    const onClose = () => {
      cleanup();
      resolve(null);
    };
    const onError = () => {
      cleanup();
      reject(new Error("WebSocket 错误"));
    };
    socket.addEventListener("message", onMessage);
    socket.addEventListener("close", onClose);
    socket.addEventListener("error", onError);
  });
}

function handleMessage(
  text: string,
  context: MonitorContext,
  socket: WebSocket,
): void {
  let message: Record<string, unknown>;
  try {
    message = JSON.parse(text) as Record<string, unknown>;
  } catch (error) {
    throw new Error(`WebSocket 帧不是合法 JSON: ${(error as Error).message}`);
  }

  const type = typeof message.type === "string" ? message.type : "";

  switch (type) {
    case "ping": {
      // 服务端每 10 秒 ping，20 秒收不到任何消息就断开，必须回 pong。
      socket.send(JSON.stringify({ type: "pong" }));
      return;
    }
    case "response": {
      // 命令回执；subscribe/unsubscribe 失败不致命，下一条 session 帧会再驱动一次同步。
      return;
    }
    default: {
      for (const event of parseFrame(context.server.id, text, new Date(), context.state)) {
        context.emitEvent(event);
      }
    }
  }
}

export async function runKimi(context: MonitorContext): Promise<void> {
  await runOnce(context);
}
