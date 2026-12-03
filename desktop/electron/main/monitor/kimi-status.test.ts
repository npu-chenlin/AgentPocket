import { describe, expect, it } from "vitest";

import { isBusyActivity } from "../protocol/kimi";

/**
 * 会话列表里的 `activity` 是否代表"还在跑"。
 *
 * 用**白名单**而不是"排除 idle"：这个字段是开放集合，将来新增状态时默认
 * 不误报成忙碌——宁可漏报也不误报，误报的会话永远收不到"转为空闲"的后续
 * 事件，会永久钉在活跃列表里。
 */
describe("会话列表 activity 判定", () => {
  it("turn 算忙碌（主回合在跑）", () => {
    expect(isBusyActivity("turn")).toBe(true);
  });

  it("background 算忙碌（主回合结束但还有后台任务）", () => {
    expect(isBusyActivity("background")).toBe(true);
  });

  it("idle 不算忙碌", () => {
    expect(isBusyActivity("idle")).toBe(false);
  });

  it("未知状态一律按没在跑处理", () => {
    // 白名单的意义：服务端将来新增状态时，默认不误报成忙碌。
    for (const unknown of ["", "paused", "queued", "something_new"]) {
      expect(isBusyActivity(unknown)).toBe(false);
    }
  });
});
