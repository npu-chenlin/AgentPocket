/**
 * 手机配对服务。
 *
 * startServer 开头会先清掉上一次残留的会话；它曾经直接复用 stopServer，
 * 而 stopServer 在没在运行时会抛错——导致冷启动后的第一次配对必然失败，
 * 报「配对服务没有在运行」。这里盯住这个回归。
 */

import { afterEach, describe, expect, it } from "vitest";

import { startServer, stopServer } from "./sync";
import type { ConfigStore } from "./config-store";

function fakeStore(): ConfigStore {
  return {
    load: async () => ({}) ,
    exportText: () => "[]",
  } as unknown as ConfigStore;
}

afterEach(() => {
  try {
    stopServer();
  } catch {
    // 没在跑就无需清理。
  }
});

describe("startServer", () => {
  it("冷启动第一次就能起服务，且二维码是真 QR 矩阵而不是文字占位", async () => {
    const info = await startServer(fakeStore());
    expect(info.options.length).toBeGreaterThan(0);
    for (const option of info.options) {
      expect(option.qrSvg).toContain("<path");
      expect(option.qrSvg).not.toContain("<text");
    }
  });

  it("重复启动会顶掉上一次会话，而不是报错", async () => {
    await startServer(fakeStore());
    await expect(startServer(fakeStore())).resolves.toBeDefined();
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
