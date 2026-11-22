/**
 * 手机配对：在本机起一个小 HTTP 服务，让手机扫码取配置。
 * 二维码内容格式是手机端 SyncClient.parseLink 的契约：
 * agentpocket://sync?host=<ip>&port=<port>&token=<uuid>。
 */

import { randomUUID } from "node:crypto";
import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import { networkInterfaces } from "node:os";

import QRCode from "qrcode";

import type { ConfigStore } from "./config-store";

/** 配对窗口：太短扫不完，太长有风险。 */
const SESSION_TTL_MS = 10 * 60 * 1000;

/** 手机上传配置的体积上限，防止配对窗口被当免费对象存储。 */
const MAX_BODY_BYTES = 1024 * 1024;

export interface SyncOption {
  label: string;
  address: string;
  url: string;
  qrSvg: string;
}

export interface SyncInfo {
  options: SyncOption[];
  selected: string;
}

/** 配对过程中的事件回调，由调用方接到渲染进程。 */
export interface SyncCallbacks {
  /** 手机取走配置后触发。 */
  onFetched?: () => void;
  /** 手机推来配置后触发，参数为请求体原文。 */
  onReceived?: (content: string) => void;
}

interface Running {
  server: Server;
  expiresAt: number;
  /** 配对成功或过期后自动关停。 */
  timer: NodeJS.Timeout;
}

let running: Running | null = null;

function localAddresses(): { label: string; address: string }[] {
  const found: { label: string; address: string }[] = [];
  for (const [name, addresses] of Object.entries(networkInterfaces())) {
    for (const address of addresses ?? []) {
      // 跳过回环与 IPv6 链路本地，手机连不上。
      if (address.family !== "IPv4" || address.internal) continue;
      found.push({ label: name, address: address.address });
    }
  }
  // Tailscale 地址排前面：同一 Tailnet 的手机通常走它。
  found.sort((a, b) => Number(b.label.includes("tailscale")) - Number(a.label.includes("tailscale")));
  return found;
}

/** 生成配对 URL 的二维码 SVG。内容是本机配对服务，不请求外部服务。 */
async function qrSvg(url: string): Promise<string> {
  return QRCode.toString(url, { type: "svg", margin: 1, width: 200 });
}

function readBody(request: IncomingMessage): Promise<string> {
  return new Promise((resolve, reject) => {
    const chunks: Buffer[] = [];
    let size = 0;
    request.on("data", (chunk: Buffer) => {
      size += chunk.length;
      if (size > MAX_BODY_BYTES) {
        reject(new Error("请求体过大"));
        request.destroy();
        return;
      }
      chunks.push(chunk);
    });
    request.on("end", () => resolve(Buffer.concat(chunks).toString("utf-8")));
    request.on("error", reject);
  });
}

export async function startServer(store: ConfigStore, callbacks: SyncCallbacks = {}): Promise<SyncInfo> {
  // 先清掉上一次残留的会话。stopServer 在没在运行时会抛错，这里属于正常路径，忽略。
  try {
    stopServer();
  } catch {
    // 没在跑就无需清理。
  }

  const token = randomUUID();
  const port = await new Promise<number>((resolve, reject) => {
    const probe = createServer();
    probe.listen(0, "0.0.0.0", () => {
      const address = probe.address();
      const chosen = typeof address === "object" && address ? address.port : 0;
      probe.close(() => resolve(chosen));
    });
    probe.on("error", reject);
  });

  const server = createServer((request, response) => {
    void handleRequest(store, token, request, response, callbacks).catch((error: unknown) => {
      if (!response.headersSent) {
        response.writeHead(500, { "Content-Type": "text/plain; charset=utf-8" });
      }
      response.end(error instanceof Error ? error.message : String(error));
    });
  });

  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(port, "0.0.0.0", resolve);
  });

  const expiresAt = Date.now() + SESSION_TTL_MS;
  // 到期自动关停。这里直接清状态而不走 stopServer，避免把"正常到期"
  // 记成一次失败。
  const timer = setTimeout(() => {
    const current = running;
    if (!current) return;
    running = null;
    clearTimeout(current.timer);
    current.server.close();
  }, SESSION_TTL_MS);
  running = { server, expiresAt, timer };

  const options: SyncOption[] = await Promise.all(
    localAddresses().map(async ({ label, address }) => {
      const url = `agentpocket://sync?host=${address}&port=${port}&token=${token}`;
      return { label, address, url, qrSvg: await qrSvg(url) };
    }),
  );

  if (options.length === 0) {
    // 没有可用网卡就别留个空服务挂着。
    const current = running;
    running = null;
    clearTimeout(current.timer);
    current.server.close();
    throw new Error("本机没有可用的 IPv4 地址，手机无法配对");
  }

  return { options, selected: options[0].address };
}

async function handleRequest(
  store: ConfigStore,
  token: string,
  request: IncomingMessage,
  response: ServerResponse,
  callbacks: SyncCallbacks,
): Promise<void> {
  const url = new URL(request.url ?? "/", `http://localhost:${request.socket.localPort}`);

  if (url.pathname !== "/config") {
    response.writeHead(404, { "Content-Type": "text/plain; charset=utf-8" });
    response.end("未找到");
    return;
  }

  // 手机端用 X-Sync-Token 请求头带凭证；query 参数兼容旧版二维码。
  const headerToken = request.headers["x-sync-token"];
  const headerOk = Array.isArray(headerToken) ? headerToken.includes(token) : headerToken === token;
  if (!headerOk && url.searchParams.get("token") !== token) {
    response.writeHead(403, { "Content-Type": "text/plain; charset=utf-8" });
    response.end("配对码无效");
    return;
  }

  if (request.method === "GET") {
    const config = await store.load();
    // 只发交换格式，绝不把桌面本地设置带走。
    response.writeHead(200, { "Content-Type": "application/json; charset=utf-8" });
    response.end(store.exportText(config));
    callbacks.onFetched?.();
    return;
  }

  if (request.method === "POST") {
    const body = await readBody(request);
    try {
      await store.previewImportText(body);
    } catch (error) {
      response.writeHead(400, { "Content-Type": "text/plain; charset=utf-8" });
      response.end(error instanceof Error ? error.message : String(error));
      return;
    }
    response.writeHead(202, { "Content-Type": "text/plain; charset=utf-8" });
    response.end();
    callbacks.onReceived?.(body);
    return;
  }

  response.writeHead(405, { "Content-Type": "text/plain; charset=utf-8" });
  response.end("方法不允许");
}

/** 关停配对服务。没在跑时抛错——调用方多半是想确认它确实停了。 */
export function stopServer(): void {
  if (!running) throw new Error("配对服务没有在运行");
  const current = running;
  running = null;
  clearTimeout(current.timer);
  current.server.close();
}
