import { describe, expect, it } from "vitest";

import { parseFrame } from "./kimi";
import { ProtocolState } from "./state";

function frame(body: Record<string, unknown>): string {
  return JSON.stringify(body);
}

function parse(state: ProtocolState, body: Record<string, unknown>) {
  return parseFrame("s1", frame(body), new Date("2026-01-01T00:00:00Z"), state);
}

/** session 帧的便捷构造：change 默认 updated。 */
function sessionFrame(
  session: Record<string, unknown>,
  change = "updated",
): Record<string, unknown> {
  return { type: "session", change, session, event_created_at: "2026-01-01T00:00:00Z" };
}

/** 让会话进入已知状态（等价于基线里已有它），后续帧才能按跃迁判定。 */
function seedSession(state: ProtocolState, id: string, activity = "turn"): void {
  parse(state, sessionFrame({ id, title: "会话", activity, updated_at: "u0" }, "created"));
}

describe("session 帧：创建与更新", () => {
  it("created 填入标题并置忙，但不产出通知", () => {
    const state = new ProtocolState();
    const events = parse(
      state,
      sessionFrame({ id: "sess-9", title: "重构登录", activity: "turn", updated_at: "u1" }, "created"),
    );
    expect(events).toHaveLength(0);
    expect(state.titles.get("sess-9")).toBe("重构登录");
    expect(state.busy.has("sess-9")).toBe(true);
  });

  it("标题缺失或为字符串 null 时回落占位", () => {
    const state = new ProtocolState();
    parse(state, sessionFrame({ id: "a", title: "null", activity: "idle", updated_at: "u1" }, "created"));
    parse(state, sessionFrame({ id: "b", activity: "idle", updated_at: "u1" }, "created"));
    expect(state.titles.get("a")).toBe("点击查看 Kimi 会话");
    expect(state.titles.get("b")).toBe("点击查看 Kimi 会话");
  });

  it("archived 与 deleted 清掉该会话全部状态", () => {
    for (const change of ["archived", "deleted"]) {
      const state = new ProtocolState();
      seedSession(state, "s");
      parse(state, sessionFrame({ id: "s", title: "会话", activity: "idle", updated_at: "u2" }, change));
      expect(state.titles.has("s")).toBe(false);
      expect(state.busy.has("s")).toBe(false);
    }
  });
});

describe("session 帧：审批与提问只在跃迁时提醒", () => {
  const withPending = (pending: string) =>
    sessionFrame({ id: "s", title: "会话", activity: "turn", pending_interaction: pending, updated_at: "u1" });

  it("首次进入审批态提醒一次", () => {
    const state = new ProtocolState();
    seedSession(state, "s");
    const events = parse(state, withPending("approval"));
    expect(events).toHaveLength(1);
    expect(events[0].kind).toBe("approvalRequired");
    expect(events[0].eventKey).toBe("approval:u1");
  });

  it("重复推送不重复提醒", () => {
    const state = new ProtocolState();
    seedSession(state, "s");
    parse(state, withPending("approval"));
    expect(parse(state, withPending("approval"))).toHaveLength(0);
  });

  it("从审批切到提问再提醒", () => {
    const state = new ProtocolState();
    seedSession(state, "s");
    parse(state, withPending("approval"));
    const events = parse(state, withPending("question"));
    expect(events).toHaveLength(1);
    expect(events[0].kind).toBe("questionRequired");
  });

  it("回到 none 不提醒", () => {
    const state = new ProtocolState();
    seedSession(state, "s");
    parse(state, withPending("approval"));
    expect(parse(state, withPending("none"))).toHaveLength(0);
  });

  it("基线里已带审批态的会话不重放通知", () => {
    const state = new ProtocolState();
    parse(
      state,
      sessionFrame(
        { id: "s", title: "会话", activity: "turn", pending_interaction: "approval", updated_at: "u0" },
        "created",
      ),
    );
    expect(parse(state, withPending("approval"))).toHaveLength(0);
  });
});

describe("session 帧：回合结束通知", () => {
  const ended = (outcome: string) =>
    sessionFrame({ id: "s", title: "会话", activity: "idle", last_turn_outcome: outcome, updated_at: "u2" });

  it("turn 转 idle 且 outcome 是 completed 时产出完成", () => {
    const state = new ProtocolState();
    seedSession(state, "s");
    const events = parse(state, ended("completed"));
    expect(events).toHaveLength(1);
    expect(events[0].kind).toBe("completed");
    expect(events[0].eventKey).toBe("turn:u2");
    expect(events[0].sessionId).toBe("s");
  });

  it("failed 与 interrupted 都按失败提醒", () => {
    for (const outcome of ["failed", "interrupted"]) {
      const state = new ProtocolState();
      seedSession(state, "s");
      const events = parse(state, ended(outcome));
      expect(events[0].kind).toBe("failed");
    }
  });

  it("从未见过活动的会话直接变 idle 不通知", () => {
    const state = new ProtocolState();
    expect(parse(state, ended("completed"))).toHaveLength(0);
  });

  it("background 不算回合结束（主回合早已离开 turn）", () => {
    const state = new ProtocolState();
    parse(
      state,
      sessionFrame({ id: "s", title: "会话", activity: "background", updated_at: "u1" }, "created"),
    );
    const events = parse(state, ended("completed"));
    expect(events).toHaveLength(0);
  });
});

describe("忙碌计算", () => {
  it("主回合结束但仍有后台任务时保持忙碌", () => {
    const state = new ProtocolState();
    parse(
      state,
      sessionFrame({ id: "s", title: "会话", activity: "background", updated_at: "u1" }, "created"),
    );
    expect(state.busy.has("s")).toBe(false); // 任务数还没补发，先不算忙
    parse(state, {
      type: "task.list",
      session_id: "s",
      agent_id: "main",
      tasks: [{ task_id: "t1", status: "running" }],
    });
    expect(state.busy.has("s")).toBe(true);
    expect(state.activityText("s")).toBe("主 agent 已完成 · 等 1 个后台任务");
  });

  it("后台任务清空后转为空闲", () => {
    const state = new ProtocolState();
    parse(
      state,
      sessionFrame({ id: "s", title: "会话", activity: "background", updated_at: "u1" }, "created"),
    );
    parse(state, {
      type: "task.list",
      session_id: "s",
      agent_id: "main",
      tasks: [{ task_id: "t1", status: "running" }],
    });
    parse(state, { type: "task", session_id: "s", agent_id: "main", task_id: "t1", status: "ended" });
    expect(state.busy.has("s")).toBe(false);
  });

  it("task.list 替换整组：重复 running 帧不会重复计数", () => {
    const state = new ProtocolState();
    parse(
      state,
      sessionFrame({ id: "s", title: "会话", activity: "background", updated_at: "u1" }, "created"),
    );
    const running = { type: "task", session_id: "s", agent_id: "main", task_id: "t1", status: "running" };
    parse(state, running);
    parse(state, running);
    expect(state.bgRunning.get("s")?.size).toBe(1);
    parse(state, {
      type: "task.list",
      session_id: "s",
      agent_id: "main",
      tasks: [{ task_id: "t2", status: "running" }],
    });
    expect([...(state.bgRunning.get("s") ?? [])]).toEqual(["t2"]);
  });

  it("服务器报 idle 即清除忙碌", () => {
    const state = new ProtocolState();
    seedSession(state, "s");
    expect(state.busy.has("s")).toBe(true);
    parse(state, sessionFrame({ id: "s", title: "会话", activity: "idle", updated_at: "u2" }));
    expect(state.busy.has("s")).toBe(false);
  });
});

describe("活动行", () => {
  function seededBusy(): ProtocolState {
    const state = new ProtocolState();
    seedSession(state, "s");
    return state;
  }

  it("tool_call 显示 工具名 · display 摘要", () => {
    const state = seededBusy();
    parse(state, {
      type: "item.started",
      session_id: "s",
      agent_id: "main",
      item: { type: "tool_call", name: "Bash", display: { kind: "command", command: "git push\nsecond line" } },
    });
    expect(state.activityText("s")).toBe("Bash · git push");
  });

  it("display 按种类取字段：search/url_fetch/file_io/skill_call", () => {
    const state = seededBusy();
    const kinds: Array<[string, Record<string, unknown>, string]> = [
      ["search", { kind: "search", query: "kimi 协议" }, "kimi 协议"],
      ["url_fetch", { kind: "url_fetch", url: "https://example.com" }, "https://example.com"],
      ["file_io", { kind: "file_io", path: "/tmp/a" }, "/tmp/a"],
      ["skill_call", { kind: "skill_call", args: "--verbose" }, "--verbose"],
    ];
    for (const [, display, expected] of kinds) {
      parse(state, {
        type: "item.started",
        session_id: "s",
        agent_id: "main",
        item: { type: "tool_call", name: "Tool", display },
      });
      expect(state.activityText("s")).toBe(`Tool · ${expected}`);
    }
  });

  it("没有 display 时回退到 input_text", () => {
    const state = seededBusy();
    parse(state, {
      type: "item.started",
      session_id: "s",
      agent_id: "main",
      item: { type: "tool_call", name: "Bash", input_text: "ls -la" },
    });
    expect(state.activityText("s")).toBe("Bash · ls -la");
  });

  it("没有可用摘要时只显示工具名", () => {
    const state = seededBusy();
    parse(state, {
      type: "item.started",
      session_id: "s",
      agent_id: "main",
      item: { type: "tool_call", name: "Read" },
    });
    expect(state.activityText("s")).toBe("Read");
  });

  it("子代理类工具显示为 子代理", () => {
    const state = seededBusy();
    for (const name of ["Agent", "AgentSwarm", "Task"]) {
      parse(state, {
        type: "item.started",
        session_id: "s",
        agent_id: "main",
        item: { type: "tool_call", name, display: { kind: "summary", summary: "干活" } },
      });
      expect(state.activityText("s")).toBe("子代理 · 干活");
    }
  });

  it("reasoning 是思考中，assistant_message 是输出中", () => {
    const state = seededBusy();
    parse(state, {
      type: "item.started",
      session_id: "s",
      agent_id: "main",
      item: { type: "reasoning" },
    });
    expect(state.activityText("s")).toBe("思考中");
    parse(state, {
      type: "item.started",
      session_id: "s",
      agent_id: "main",
      item: { type: "assistant_message" },
    });
    expect(state.activityText("s")).toBe("输出中");
  });

  it("待审批优先于相位文本", () => {
    const state = seededBusy();
    parse(state, {
      type: "item.started",
      session_id: "s",
      agent_id: "main",
      item: { type: "assistant_message" },
    });
    parse(
      state,
      sessionFrame({ id: "s", title: "会话", activity: "turn", pending_interaction: "approval", updated_at: "u9" }),
    );
    expect(state.activityText("s")).toBe("等待审批");
  });

  it("命令预览截断并加省略号，emoji 按码点计数", () => {
    const state = seededBusy();
    parse(state, {
      type: "item.started",
      session_id: "s",
      agent_id: "main",
      item: { type: "tool_call", name: "Bash", display: { kind: "command", command: "x".repeat(200) } },
    });
    expect(state.activityText("s")).toBe(`Bash · ${"x".repeat(80)}…`);

    parse(state, {
      type: "item.started",
      session_id: "s",
      agent_id: "main",
      item: { type: "tool_call", name: "Bash", display: { kind: "command", command: "🚀".repeat(90) } },
    });
    const text = state.activityText("s")!;
    expect([...text.slice("Bash · ".length)]).toHaveLength(81);
  });

  it("只取首个非空行", () => {
    const state = seededBusy();
    parse(state, {
      type: "item.started",
      session_id: "s",
      agent_id: "main",
      item: { type: "tool_call", name: "Bash", display: { kind: "command", command: "\n\n  echo hi  \n第二行" } },
    });
    expect(state.activityText("s")).toBe("Bash · echo hi");
  });
});

describe("turns 回执补活动行", () => {
  it("最后一个回合仍在跑时，取末尾可展示的 item", () => {
    const state = new ProtocolState();
    seedSession(state, "s");
    parse(state, {
      type: "turns",
      session_id: "s",
      agent_id: "main",
      turns: [
        {
          status: "running",
          items: [
            { type: "tool_call", name: "Bash", display: { kind: "command", command: "make" } },
            { type: "user_message", text: "历史消息" },
          ],
        },
      ],
    });
    expect(state.activityText("s")).toBe("Bash · make");
  });

  it("最后一个回合已结束时不补", () => {
    const state = new ProtocolState();
    seedSession(state, "s");
    parse(state, {
      type: "turns",
      session_id: "s",
      agent_id: "main",
      turns: [{ status: "ended", items: [{ type: "reasoning" }] }],
    });
    expect(state.activityText("s")).toBeNull();
  });
});

describe("子代理帧被忽略", () => {
  it("agent_id 不是 main 的 item/task 一律丢弃", () => {
    const state = new ProtocolState();
    seedSession(state, "s");
    parse(state, {
      type: "item.started",
      session_id: "s",
      agent_id: "agent-0",
      item: { type: "assistant_message" },
    });
    expect(state.activityText("s")).toBeNull();
    parse(state, { type: "task", session_id: "s", agent_id: "agent-0", task_id: "t1", status: "running" });
    expect(state.bgRunning.has("s")).toBe(false);
  });

  it("全局 session 帧没有 agent_id，不受影响", () => {
    const state = new ProtocolState();
    seedSession(state, "s");
    expect(state.busy.has("s")).toBe(true);
  });
});

describe("解析失败要暴露", () => {
  it("非法 JSON 直接抛错", () => {
    const state = new ProtocolState();
    expect(() => parseFrame("s1", "{ 坏掉", new Date(), state)).toThrow(/not valid JSON/);
  });

  it("非对象帧直接抛错", () => {
    const state = new ProtocolState();
    expect(() => parseFrame("s1", "[1,2]", new Date(), state)).toThrow(/must be a JSON object/);
  });
});

describe("心跳与状态快照等噪声帧", () => {
  it("不产出事件也不改变状态", () => {
    const state = new ProtocolState();
    for (const type of [
      "ping",
      "response",
      "interaction",
      "agent",
      "context",
      "goal",
      "todo",
      "notice",
      "turn.started",
      "turn.ended",
      "item.delta",
    ]) {
      expect(parse(state, { type, session_id: "s", agent_id: "main" })).toHaveLength(0);
    }
    expect(state.busy.size).toBe(0);
  });
});
