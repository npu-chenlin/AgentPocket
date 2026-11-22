/**
 * 手机配对服务。
 *
 * 契约来自 Android 端 SyncClient：
 * - 二维码内容必须是 agentpocket://sync?host=<ip>&port=<port>&token=<uuid>，
 *   否则手机端 parseLink 拒绝并报「不是有效的服务连接同步二维码」；
 * - 手机端用 X-Sync-Token 请求头带凭证（旧版二维码也接受 ?token= query）；
 * - GET /config 下发配置，POST /config 接收手机推来的配置。
 *
 * startServer 开头会先清掉上一次残留的会话；它曾经直接复用 stopServer，
 * 而 stopServer 在没在运行时会抛错——导致冷启动后的第一次配对必然失败。
 * 这里也盯住这个回归。
 */

import { afterEach, describe, expect, it, vi } from "vitest";

import { startServer, stopServer, type SyncCallbacks, type SyncInfo } from "./sync";
import type { ConfigStore } from "./config-store";

function fakeStore(): ConfigStore {
  return {
    load: async () => ({}) ,
    exportText: () => "[]",
    previewImportText: async (content: string) => {
      if (!content.includes("servers")) throw new Error("configuration JSON is invalid");
      return {};
    },
  } as unknown as ConfigStore;
}

afterEach(() => {
  try {
    stopServer();
  } catch {
    // 没在跑就无需清理。
  }
});

/** 从二维码 URL 里拆出手机端要用的参数。 */
function link(info: SyncInfo): { scheme: string; host: string; address: string; port: string; token: string } {
  const url = new URL(info.options[0].url);
  return {
    scheme: url.protocol.replace(":", ""),
    host: url.host,
    address: url.searchParams.get("host") ?? "",
    port: url.searchParams.get("port") ?? "",
    token: url.searchParams.get("token") ?? "",
  };
}

describe("startServer", () => {
  it("冷启动第一次就能起服务，且二维码是真 QR 矩阵而不是文字占位", async () => {
    const info = await startServer(fakeStore());
    expect(info.options.length).toBeGreaterThan(0);
    for (const option of info.options) {
      expect(option.qrSvg).toContain("<path");
      expect(option.qrSvg).not.toContain("<text");
    }
  });

  it("二维码是手机端认的 agentpocket://sync 格式", async () => {
    const info = await startServer(fakeStore());
    const qr = link(info);
    expect(qr.scheme).toBe("agentpocket");
    expect(qr.host).toBe("sync");
    expect(qr.address).toBe(info.options[0].address);
    expect(Number(qr.port)).toBeGreaterThan(0);
    expect(qr.token.length).toBeGreaterThan(0);
  });

  it("重复启动会顶掉上一次会话，而不是报错", async () => {
    await startServer(fakeStore());
    await expect(startServer(fakeStore())).resolves.toBeDefined();
  });
});

describe("token 校验", () => {
  it("X-Sync-Token 请求头与 ?token= query 都认，缺失或错误则 403", async () => {
    const info = await startServer(fakeStore());
    const qr = link(info);
    const base = `http://127.0.0.1:${qr.port}/config`;

    const byHeader = await fetch(base, { headers: { "X-Sync-Token": qr.token } });
    expect(byHeader.status).toBe(200);

    const byQuery = await fetch(`${base}?token=${qr.token}`);
    expect(byQuery.status).toBe(200);

    expect((await fetch(base)).status).toBe(403);
    expect((await fetch(base, { headers: { "X-Sync-Token": "wrong" } })).status).toBe(403);
  });
});

describe("配置传输", () => {
  it("GET /config 下发交换格式并触发 onFetched", async () => {
    const onFetched = vi.fn();
    const callbacks: SyncCallbacks = { onFetched };
    const info = await startServer(fakeStore(), callbacks);
    const qr = link(info);

    const response = await fetch(`http://127.0.0.1:${qr.port}/config`, {
      headers: { "X-Sync-Token": qr.token },
    });
    expect(response.status).toBe(200);
    expect(await response.text()).toBe("[]");
    expect(onFetched).toHaveBeenCalledOnce();
  });

  it("POST /config 校验通过后 202 并触发 onReceived", async () => {
    const onReceived = vi.fn();
    const info = await startServer(fakeStore(), { onReceived });
    const qr = link(info);

    const response = await fetch(`http://127.0.0.1:${qr.port}/config`, {
      method: "POST",
      headers: { "X-Sync-Token": qr.token, "Content-Type": "application/json" },
      body: JSON.stringify({ schema: 1, servers: [] }),
    });
    expect(response.status).toBe(202);
    expect(onReceived).toHaveBeenCalledWith(JSON.stringify({ schema: 1, servers: [] }));
  });

  it("POST /config 内容非法时 400 且不触发 onReceived", async () => {
    const onReceived = vi.fn();
    const info = await startServer(fakeStore(), { onReceived });
    const qr = link(info);

    const response = await fetch(`http://127.0.0.1:${qr.port}/config`, {
      method: "POST",
      headers: { "X-Sync-Token": qr.token },
      body: "not json",
    });
    expect(response.status).toBe(400);
    expect(onReceived).not.toHaveBeenCalled();
  });

  it("未知路径 404", async () => {
    const info = await startServer(fakeStore());
    const qr = link(info);
    const response = await fetch(`http://127.0.0.1:${qr.port}/nope`, {
      headers: { "X-Sync-Token": qr.token },
    });
    expect(response.status).toBe(404);
  });
});

describe("stopServer", () => {
  it("没在跑时抛错——sync:stop 的调用方需要确认它确实停了", () => {
    expect(() => stopServer()).toThrow("配对服务没有在运行");
  });

  it("运行中可以正常关停", async () => {
    await startServer(fakeStore());
    expect(() => stopServer()).not.toThrow();
    expect(() => stopServer()).toThrow("配对服务没有在运行");
  });
});
