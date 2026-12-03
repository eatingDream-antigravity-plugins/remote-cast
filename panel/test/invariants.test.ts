import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  AdaptiveBandwidthController,
  coalesceInputEvents,
  isSafeImageUrl,
  resolveStageAspect,
  shouldApplyFrameResponse,
} from "../net-policy.ts";
import type { FramePayload, InputEventPayload } from "../net-policy.ts";
import { createRpcScheduler } from "../rpc-scheduler.ts";
import type { ScheduledTool, ScheduledToolResult } from "../rpc-scheduler.ts";
import { paintFrameToCanvas } from "../chrome-dom.ts";

// Deterministic Mulberry32 PRNG for reproducible panel property tests.
function makeRng(seed: number): () => number {
  let s = seed >>> 0;
  return () => {
    s = (s + 0x6d2b79f5) >>> 0;
    let t = Math.imul(s ^ (s >>> 15), 1 | s);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

// ============================================================================
// I2 — Two-Lane Panel Concurrency Bounded BFS State Model + Negative Self-Test
// ============================================================================

interface I2State {
  normalInFlight: number;
  cancelInFlight: number;
  connectInFlight: boolean;
  hiLen: number;
  queuedConnects: number;
  hasBg: boolean;
  destroyed: boolean;
}

type I2Action =
  | "EnqueueFrame"
  | "EnqueueInput"
  | "EnqueueConnect"
  | "CompleteNormal"
  | "TriggerCancelBypass"
  | "CompleteCancel"
  | "Clear"
  | "Destroy";

const ALL_I2_ACTIONS: readonly I2Action[] = [
  "EnqueueFrame",
  "EnqueueInput",
  "EnqueueConnect",
  "CompleteNormal",
  "TriggerCancelBypass",
  "CompleteCancel",
  "Clear",
  "Destroy",
];

function i2Key(s: I2State): string {
  return `${s.normalInFlight}|${s.cancelInFlight}|${+s.connectInFlight}|${s.hiLen}|${s.queuedConnects}|${+s.hasBg}|${+s.destroyed}`;
}

function stepI2(s: I2State, act: I2Action, injectNormalConcurrencyBug: boolean): I2State | null {
  const n: I2State = { ...s };
  const startNextNormal = (): void => {
    if (n.destroyed || n.normalInFlight >= 1) return;
    if (n.hiLen > 0) {
      n.hiLen -= 1;
      n.normalInFlight += 1;
      if (n.queuedConnects > 0) {
        n.queuedConnects -= 1;
        n.connectInFlight = true;
      }
    } else if (n.hasBg) {
      n.hasBg = false;
      n.normalInFlight += 1;
    }
  };

  switch (act) {
    case "EnqueueFrame":
      if (n.destroyed) return null;
      n.hasBg = true;
      startNextNormal();
      return n;
    case "EnqueueInput":
      if (n.destroyed || n.hiLen >= 3) return null;
      if (injectNormalConcurrencyBug && n.normalInFlight === 1) {
        // Deliberately broken mutant: forgets serial lock and launches a 2nd normal RPC!
        n.normalInFlight += 1;
        return n;
      }
      n.hiLen += 1;
      startNextNormal();
      return n;
    case "EnqueueConnect":
      if (n.destroyed || n.hiLen >= 3) return null;
      n.hiLen += 1;
      n.queuedConnects += 1;
      startNextNormal();
      return n;
    case "CompleteNormal":
      if (n.normalInFlight === 0) return null;
      n.normalInFlight -= 1;
      n.connectInFlight = false;
      startNextNormal();
      return n;
    case "TriggerCancelBypass":
      if (n.destroyed || n.cancelInFlight >= 1 || (!n.connectInFlight && n.queuedConnects === 0)) {
        return null;
      }
      // Emergency cancel drops queued connect/launch jobs AND runs immediately on bypass lane!
      n.hiLen = Math.max(0, n.hiLen - n.queuedConnects);
      n.queuedConnects = 0;
      n.cancelInFlight += 1;
      return n;
    case "CompleteCancel":
      if (n.cancelInFlight === 0) return null;
      n.cancelInFlight -= 1;
      return n;
    case "Clear":
      if (n.hiLen === 0 && !n.hasBg) return null;
      n.hiLen = 0;
      n.queuedConnects = 0;
      n.hasBg = false;
      return n;
    case "Destroy":
      if (n.destroyed) return null;
      n.destroyed = true;
      n.hiLen = 0;
      n.queuedConnects = 0;
      n.hasBg = false;
      return n;
  }
}

function runI2Bfs(
  maxDepth: number,
  injectBug: boolean
): { ok: true; states: number; transitions: number } | { ok: false; trace: I2Action[]; reason: string } {
  const init: I2State = {
    normalInFlight: 0,
    cancelInFlight: 0,
    connectInFlight: false,
    hiLen: 0,
    queuedConnects: 0,
    hasBg: false,
    destroyed: false,
  };
  const visited = new Set<string>([i2Key(init)]);
  const queue: Array<{ s: I2State; trace: I2Action[] }> = [{ s: init, trace: [] }];
  let transitions = 0;

  while (queue.length > 0) {
    const cur = queue.shift()!;
    if (cur.trace.length >= maxDepth) continue;
    for (const act of ALL_I2_ACTIONS) {
      const next = stepI2(cur.s, act, injectBug);
      if (!next) continue;
      transitions += 1;
      const trace = [...cur.trace, act];
      if (next.normalInFlight > 1) {
        return { ok: false, trace, reason: `I2 violation: normalInFlight=${next.normalInFlight} > 1` };
      }
      if (act === "TriggerCancelBypass" && next.queuedConnects !== 0) {
        return { ok: false, trace, reason: "I2 violation: cancel bypass left queued connect jobs" };
      }
      if (act === "TriggerCancelBypass" && next.cancelInFlight !== 1) {
        return { ok: false, trace, reason: "I2 violation: cancel bypass failed to preempt immediately" };
      }
      const k = i2Key(next);
      if (!visited.has(k)) {
        visited.add(k);
        queue.push({ s: next, trace });
      }
    }
  }
  return { ok: true, states: visited.size, transitions };
}

describe("I2 panel two-lane concurrency, 1000-frame ImageBitmap 0-leak, and PBT", () => {
  it("I2 bounded BFS passes production model, catches mutant in negative self-test, and replays on createRpcScheduler", async () => {
    const prod = runI2Bfs(7, false);
    assert.equal(prod.ok, true);
    if (prod.ok) {
      assert.ok(prod.states >= 40, `expected rich I2 state graph, got ${prod.states}`);
      assert.ok(prod.transitions >= 200, `expected >=200 I2 transitions, got ${prod.transitions}`);
    }

    // Negative self-test: broken scheduler allowing normalInFlight === 2 MUST be caught!
    const mutant = runI2Bfs(5, true);
    assert.equal(mutant.ok, false, "I2 model checker must catch injected normalInFlight > 1 bug");
    if (!mutant.ok) {
      assert.match(mutant.reason, /normalInFlight=2/);
    }

    // Production replay on real createRpcScheduler:
    // Verify normal lane maintains maxNormalInFlight === 1 while cancelBypass preempts a hanging connect!
    let destroyed = false;
    let activeNormal = 0;
    let maxNormalObserved = 0;
    let activeCancel = 0;
    const resolvers = new Map<string, Array<(r: ScheduledToolResult) => void>>();

    const sched = createRpcScheduler({
      callTool: (tool: ScheduledTool, args: Record<string, unknown>) =>
        new Promise((resolve) => {
          const isCancel = tool === "disconnect" && args.mode === "revoke";
          if (isCancel) {
            activeCancel += 1;
          } else {
            activeNormal += 1;
            if (activeNormal > maxNormalObserved) maxNormalObserved = activeNormal;
          }
          const key = isCancel ? "cancel" : tool;
          const list = resolvers.get(key) ?? [];
          list.push((r) => {
            if (isCancel) activeCancel -= 1;
            else activeNormal -= 1;
            resolve(r);
          });
          resolvers.set(key, list);
        }),
      isDestroyed: () => destroyed,
      canCallTools: () => true,
      shouldDropLongPoll: () => false,
      retryDelayMs: 5,
    });

    // Launch a hanging connect, enqueue 2 frames (bg coalesces to 1) + 1 queued launch + 1 input.
    const pConn = sched.call("connect", { mode: "personal" });
    const pFrame1 = sched.call("frame", { waitMs: 300 });
    const pFrame2 = sched.call("frame", { waitMs: 300 }); // supersedes pFrame1!
    const pQueuedLaunch = sched.call("launch", {});
    const pInput = sched.call("input", { events: [{ action: "click", x: 1, y: 2 }] });

    assert.equal(sched.getMetrics().normalInFlight, 1, "normal lane must stay single-flight");
    assert.equal(maxNormalObserved, 1, "active normal RPCs must never exceed 1");
    assert.equal(await pFrame1, undefined, "superseded bg frame must resolve undefined");

    // Trigger emergency cancelBypass WHILE connect is STILL hanging!
    const pCancel = sched.cancelBypass({ mode: "revoke" });
    // Queued launch MUST be immediately cancelled (resolved undefined), NOT wait for connect!
    const launchRes = await Promise.race([
      pQueuedLaunch,
      new Promise<string>((r) => setTimeout(() => r("STILL_PENDING"), 50)),
    ]);
    assert.equal(launchRes, undefined, "cancelBypass must immediately drain queued launch");
    assert.equal(sched.getMetrics().normalInFlight, 1, "normal lane still at 1");
    assert.equal(sched.getMetrics().cancelInFlight, 1, "cancel bypass runs concurrently in its own lane");

    // Resolve cancelBypass BEFORE hanging connect finishes!
    resolvers.get("cancel")!.shift()!({ ok: true, structuredContent: { ok: true, connected: false } });
    const cancelRes = await pCancel;
    assert.equal(cancelRes?.structuredContent?.connected, false);

    // Now finish the hanging connect, queued input, and coalesced frame -> maxNormalInFlight === 1 throughout!
    resolvers.get("connect")!.shift()!({ ok: true, structuredContent: { ok: false, cancelled: true } });
    await pConn;
    await new Promise((r) => setTimeout(r, 0));
    resolvers.get("input")!.shift()!({ ok: true, structuredContent: { ok: true } });
    await pInput;
    await new Promise((r) => setTimeout(r, 0));
    resolvers.get("frame")!.shift()!({ ok: true, structuredContent: { connected: true, changed: false } });
    await pFrame2;

    const metrics = sched.getMetrics();
    assert.equal(maxNormalObserved, 1, "production normal lane MUST never exceed 1 in-flight");
    assert.equal(metrics.maxNormalInFlight, 1);
    assert.equal(metrics.maxCancelInFlight, 1);
    assert.equal(metrics.normalInFlight, 0);
    assert.equal(metrics.cancelInFlight, 0);
    destroyed = true;
    sched.clear();
  });

  it("1,000 continuous frames ImageBitmap lifecycle achieves exactly 0 leaks (including superseded frames and drawImage throws)", async () => {
    const g = globalThis as unknown as {
      createImageBitmap?: (src: unknown) => Promise<{ width: number; height: number; close(): void }>;
    };
    const prevCreate = g.createImageBitmap;
    let created = 0;
    let closed = 0;
    const live = new Set<number>();
    const pendingBitmaps: Array<() => void> = [];

    g.createImageBitmap = () =>
      new Promise((resolve) => {
        const id = ++created;
        live.add(id);
        const bmp = {
          width: 640,
          height: 360,
          close() {
            if (live.delete(id)) closed += 1;
          },
        };
        pendingBitmaps.push(() => resolve(bmp));
      });

    try {
      let drawCalls = 0;
      let throwCount = 0;
      let currentGen = 0;
      let paintedCount = 0;
      const fakeCanvas = {
        width: 0,
        height: 0,
        getContext() {
          return {
            imageSmoothingEnabled: false,
            imageSmoothingQuality: "low",
            drawImage() {
              drawCalls += 1;
              // Inject exceptions on every 50th frame to prove finally { src.close?.() } holds!
              if (drawCalls % 50 === 0) {
                throwCount += 1;
                throw new Error("Simulated GPU context lost during drawImage");
              }
            },
          };
        },
      } as unknown as HTMLCanvasElement;

      const sampleUrl = "data:image/jpeg;base64,/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAA==";
      for (let i = 1; i <= 1000; i++) {
        currentGen = i;
        paintFrameToCanvas({
          url: sampleUrl,
          gen: i,
          viewport: [1280, 800],
          isCurrent: (gen) => gen === currentGen,
          getCanvas: () => fakeCanvas,
          onResize: () => {},
          onPainted: () => {
            paintedCount += 1;
          },
        });
        // Every 7th frame, supersede the previous pending bitmap before resolving (out-of-order burst)!
        if (i % 7 !== 0) {
          while (pendingBitmaps.length > 0) pendingBitmaps.shift()!();
          await Promise.resolve();
          await Promise.resolve();
        }
      }
      while (pendingBitmaps.length > 0) pendingBitmaps.shift()!();
      await new Promise((r) => setTimeout(r, 10));

      assert.equal(created, 1000, "must allocate 1,000 ImageBitmaps across 1,000 continuous frames");
      assert.equal(closed, 1000, "must close all 1,000 ImageBitmaps without a single leak");
      assert.equal(live.size, 0, `ImageBitmap leak detected: ${live.size} unclosed`);
      assert.ok(throwCount >= 10, `expected >=10 injected drawImage throws, got ${throwCount}`);
      assert.ok(paintedCount > 700, `expected >700 successful paints, got ${paintedCount}`);
    } finally {
      g.createImageBitmap = prevCreate;
    }
  });

  it("PBT: coalesceInputEvents, AdaptiveBandwidthController, shouldApplyFrameResponse, and isSafeImageUrl invariants", () => {
    const rng = makeRng(0x5EED_CAFE);
    const actions = ["mousemove", "scroll", "type", "key", "click", "switch_tab", "close_tab"];
    const keys = ["Backspace", "ArrowDown", "Enter", "Escape", "Tab", "a"];

    // 300 randomized event batches for coalesceInputEvents.
    for (let trial = 0; trial < 300; trial++) {
      const len = Math.floor(rng() * 60);
      const raw: InputEventPayload[] = [];
      for (let i = 0; i < len; i++) {
        const action = actions[Math.floor(rng() * actions.length)];
        const targetId = rng() < 0.7 ? "t1" : "t2";
        const targetEpoch = rng() < 0.8 ? 1 : 2;
        const ev: InputEventPayload = { action, targetId, targetEpoch };
        if (action === "mousemove") {
          ev.x = Math.floor(rng() * 1280);
          ev.y = Math.floor(rng() * 800);
          ev.buttons = rng() < 0.5 ? 0 : 1;
        } else if (action === "scroll") {
          ev.x = 500;
          ev.y = 400;
          ev.deltaX = Math.floor((rng() - 0.5) * 2000);
          ev.deltaY = Math.floor((rng() - 0.5) * 2000);
        } else if (action === "type") {
          ev.text = "x";
          ev.pressEnter = rng() < 0.2;
        } else if (action === "key") {
          ev.key = keys[Math.floor(rng() * keys.length)];
          ev.repeat = 1 + Math.floor(rng() * 5);
        }
        raw.push(ev);
      }

      const out = coalesceInputEvents(raw);
      assert.ok(out.length <= raw.length, "coalescing must never increase batch length");
      const seenClose = new Set<string>();
      for (const ev of out) {
        if (ev.action === "scroll") {
          assert.ok((ev.deltaX ?? 0) >= -1600 && (ev.deltaX ?? 0) <= 1600);
          assert.ok((ev.deltaY ?? 0) >= -1600 && (ev.deltaY ?? 0) <= 1600);
        }
        if (ev.action === "key" && ev.repeat !== undefined) {
          assert.ok(ev.repeat >= 1 && ev.repeat <= 20, `key repeat exceeded 20: ${ev.repeat}`);
        }
        if (ev.action === "close_tab" && ev.targetId) {
          const k = `${ev.targetId}:${ev.targetEpoch || 0}`;
          assert.ok(!seenClose.has(k), `duplicate close_tab survived coalescing: ${k}`);
          seenClose.add(k);
        }
      }
    }

    // AdaptiveBandwidthController EWMA + asymmetric hysteresis property check.
    const ctrl = new AdaptiveBandwidthController("auto");
    let now = 10_000;
    for (let i = 0; i < 200; i++) {
      now += 100 + Math.floor(rng() * 2000);
      const totalMs = 5 + Math.floor(rng() * 1400);
      const serverMs = Math.floor(rng() * 40);
      const imageBytes = rng() < 0.5 ? 0 : Math.floor(rng() * 80_000);
      const res = ctrl.recordSample({ totalMs, serverMs, imageBytes, now });
      assert.ok(Number.isFinite(res.ewmaRttMs) && res.ewmaRttMs >= 1);
      assert.equal(ctrl.canLongPoll(), ctrl.ewmaRttMs > 0 && ctrl.ewmaRttMs <= 100);
    }

    // Stale epoch / target guard & aspect stability & image URL safety.
    for (let i = 0; i < 100; i++) {
      const payload: FramePayload = { activeTargetId: "t-old", tabs: [{ targetId: "t-cur" }, { targetId: "t-old" }] };
      assert.equal(
        shouldApplyFrameResponse({ reqEpoch: 1, currentEpoch: 2, currentTargetId: "t-cur", payload }).reason,
        "stale_epoch"
      );
      assert.equal(
        shouldApplyFrameResponse({ reqEpoch: 2, currentEpoch: 2, currentTargetId: "t-cur", payload }).reason,
        "stale_target"
      );
      const ar = resolveStageAspect(1280, 800, 640 + (i % 10), 400);
      assert.ok(ar > 1.5 && ar < 1.7);
    }
    for (const bad of ["data:image/svg+xml;base64,PHN2Zz4=", "javascript:alert(1)", "https://evil.test/x.png", ""]) {
      assert.equal(isSafeImageUrl(bad), false);
    }
    for (const good of ["data:image/jpeg;base64,QUFB", "data:image/webp;base64,QUFB", "data:image/png;base64,QUFB"]) {
      assert.equal(isSafeImageUrl(good), true);
    }
  });
});
