import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { describe, it } from "node:test";
import {
  AdaptiveBandwidthController,
  applyFramePayloadState,
  applyOptimisticTabClose,
  coalesceInputEvents,
  isSafeImageUrl,
  isTargetErrorText,
  parsePanelLocaleTag,
  resolvePanelLang,
  resolveStageAspect,
  rttBand,
  setupRevealObservers,
  shouldApplyFrameResponse,
} from "./net-policy.ts";
import type { FramePayload, PanelState } from "./net-policy.ts";
import {
  App,
  applyDocumentTheme,
  applyHostContext,
  applyHostFonts,
  applyHostStyleVariables,
  LATEST_PROTOCOL_VERSION,
  parseColorLum,
} from "./kit/bridge.ts";
import type { BridgeStyleTarget } from "./kit/bridge.ts";

const __dirname = path.dirname(fileURLToPath(import.meta.url));

describe("Remote Cast panel net-policy.ts", () => {
  it("adapts quality with EWMA (alpha=0.25) and asymmetric hysteresis (2 slow downgrade / 3 fast upgrade)", () => {
    const net = new AdaptiveBandwidthController("auto");
    assert.equal(net.getEffectiveQuality(), "low");

    let s = net.recordSample({ totalMs: 260, serverMs: 200, imageBytes: 15_000, now: 1000 });
    assert.equal(s.netRttMs, 60);
    assert.equal(s.effectiveTier, "high");

    // Single slow jitter spike must NOT downgrade immediately
    s = net.recordSample({ totalMs: 650, serverMs: 100, imageBytes: 18_000, now: 2000 });
    assert.equal(s.effectiveTier, "high");

    // Second consecutive slow sample downgrades cleanly to low
    s = net.recordSample({ totalMs: 700, serverMs: 100, imageBytes: 18_000, now: 3000 });
    assert.equal(s.effectiveTier, "low");
    assert.equal(net.getWheelCoalesceMs(), 75);

    // Continued extreme RTT (2 consecutive ultra-slow samples) steps down to ultra
    s = net.recordSample({ totalMs: 1800, serverMs: 100, imageBytes: 18_000, now: 3500 });
    s = net.recordSample({ totalMs: 1800, serverMs: 100, imageBytes: 18_000, now: 3800 });
    assert.equal(s.effectiveTier, "ultra");
    assert.equal(net.getNetworkGrade(), "weak");
    assert.equal(net.getTypeBatchMs(), 60);

    // Single fast sample must NOT upgrade immediately
    s = net.recordSample({ totalMs: 120, serverMs: 50, imageBytes: 10_000, now: 4000 });
    assert.equal(s.effectiveTier, "ultra");

    // High RTT (>100ms) keeps server waitMs at 0 so maxInFlight=1 is never held open
    assert.equal(net.computePollTiming({ idleMs: 1500, settled: true }).waitMs, 0);

    // Sustained fast samples (>= 3 consecutive under upgrade threshold after cooldown) step up one tier
    for (let i = 0; i < 6; i++) {
      s = net.recordSample({ totalMs: 90, serverMs: 40, imageBytes: 10_000, now: 12_000 + i * 200 });
    }
    assert.equal(s.effectiveTier, "low");

    net.setMode("high");
    assert.equal(net.getEffectiveQuality(), "high");

    // Single severe jitter spike (40, 2000, 40ms) MUST NOT downgrade to low; fast link (<100ms) allows 1400ms settled long-poll
    const spikeNet = new AdaptiveBandwidthController("auto");
    assert.equal(spikeNet.computePollTiming({ idleMs: 500 }).waitMs, 0, "cold uncalibrated controller must keep waitMs === 0");
    assert.equal(spikeNet.recordSample({ totalMs: 40, serverMs: 0, imageBytes: 10_000, now: 1000 }).effectiveTier, "high");
    assert.equal(spikeNet.computePollTiming({ idleMs: 1500, settled: true }).waitMs, 1400);
    assert.equal(spikeNet.recordSample({ totalMs: 2000, serverMs: 0, imageBytes: 10_000, now: 2000 }).effectiveTier, "high");
    assert.equal(spikeNet.recordSample({ totalMs: 40, serverMs: 0, imageBytes: 10_000, now: 3000 }).effectiveTier, "high");

    // Payload-transfer discount: 0-byte baseline (220ms) prevents an 80KB base64 image download (650ms) from inflating ewmaRttMs
    const wanNet = new AdaptiveBandwidthController("auto");
    const base = wanNet.recordSample({ totalMs: 225, serverMs: 5, imageBytes: 0, now: 1000 });
    assert.equal(base.netRttMs, 220);
    assert.equal(base.ewmaRttMs, 220);
    const heavy = wanNet.recordSample({ totalMs: 670, serverMs: 20, imageBytes: 80_000, now: 1400 });
    assert.equal(heavy.netRttMs, 220, "payload transfer overhead must be discounted against 0-byte RTT baseline");
    assert.equal(heavy.ewmaRttMs, 220);
  });

  it("coalesces type, scroll, mousemove, repeatable key, switch_tab, and duplicate close_tab only for matching target+epoch", () => {
    const out = coalesceInputEvents([
      { action: "type", text: "h", pressEnter: false },
      { action: "type", text: "i", pressEnter: false },
      { action: "scroll", x: 10, y: 20, deltaX: 0, deltaY: 120 },
      { action: "scroll", x: 15, y: 25, deltaX: 0, deltaY: 180 },
      { action: "mousemove", x: 1, y: 2 },
      { action: "mousemove", x: 50, y: 60 },
      { action: "key", key: "Backspace" },
      { action: "key", key: "Backspace" },
      { action: "key", key: "Backspace" },
      { action: "switch_tab", targetId: "t1" },
      { action: "switch_tab", targetId: "t2" },
      { action: "close_tab", targetId: "t3" },
      { action: "close_tab", targetId: "t3" },
    ]);
    assert.deepEqual(out, [
      { action: "type", text: "hi", pressEnter: false },
      { action: "scroll", x: 15, y: 25, deltaX: 0, deltaY: 300 },
      { action: "mousemove", x: 50, y: 60 },
      { action: "key", key: "Backspace", repeat: 3 },
      { action: "switch_tab", targetId: "t2" },
      { action: "close_tab", targetId: "t3" },
    ]);

    const isolated = coalesceInputEvents([
      { action: "type", text: "a", pressEnter: false, targetId: "t1", targetEpoch: 1 },
      { action: "type", text: "b", pressEnter: false, targetId: "t1", targetEpoch: 2 },
      { action: "scroll", x: 1, y: 1, deltaX: 0, deltaY: 50, targetId: "t1", targetEpoch: 2 },
      { action: "scroll", x: 2, y: 2, deltaX: 0, deltaY: 50, targetId: "t2", targetEpoch: 2 },
    ]);
    assert.equal(isolated.length, 4, "events with differing targetId or targetEpoch must never coalesce");
  });

  it("enforces stale-frame filtering, optimistic tab close, and background payload state", () => {
    // Stale epoch & mismatched target filtering vs external close recovery
    assert.equal(
      shouldApplyFrameResponse({
        reqEpoch: 2,
        currentEpoch: 3,
        currentTargetId: "t2",
        payload: { activeTargetId: "t1", changed: true },
      }).apply,
      false
    );
    assert.equal(
      shouldApplyFrameResponse({
        reqEpoch: 3,
        currentEpoch: 3,
        currentTargetId: "t2",
        payload: { activeTargetId: "t1", tabs: [{ targetId: "t1" }, { targetId: "t2" }] },
      }).apply,
      false
    );
    assert.equal(
      shouldApplyFrameResponse({
        reqEpoch: 3,
        currentEpoch: 3,
        currentTargetId: "t2",
        payload: { activeTargetId: "t1", tabs: [{ targetId: "t1" }] },
      }).apply,
      true
    );

    // Optimistic tab close (active, non-active, last) & target-gone classification
    const tabs = [{ targetId: "t1" }, { targetId: "t2" }, { targetId: "t3" }];
    const a = applyOptimisticTabClose(tabs, "t2", "t2");
    assert.equal(a.wasActive, true);
    assert.equal(a.activeTargetId, "t3");

    const na = applyOptimisticTabClose(tabs, "t2", "t3");
    assert.equal(na.wasActive, false);
    assert.equal(na.activeTargetId, "t2");

    const last = applyOptimisticTabClose([{ targetId: "t1" }], "t1", "t1");
    assert.equal(last.wasActive, true);
    assert.equal(last.activeTargetId, null);

    assert.equal(isTargetErrorText("No target with given id found"), true);
    assert.equal(isTargetErrorText("Chrome CDP connection closed"), false);

    // Background state & frame payload updates preserve userPaused and unchanged 0-churn behavior
    const state: PanelState = {
      on: true, ep: 1, tep: 1, pe: 0, cm: "", cr: false, fm: "", aid: "t1",
      tabs: [{ targetId: "t1", title: "One" }], th: "th1",
      pg: { url: "https://a.test" }, seq: 5, fh: "fh5", by: 1200, uc: false,
      pa: false, st: true, id: true, dlg: null, nt: false, nv: true,
    };

    const paintUnchanged = applyFramePayloadState(state, {
      connected: true,
      activeTargetId: "t1",
      tabs: [{ targetId: "t1", title: "One" }, { targetId: "t2", title: "Two" }],
      tabsHash: "th2",
      changed: false,
      unchanged: true,
      screencastPausedIdle: true,
    }, 1, 45);
    assert.equal(paintUnchanged, false);
    assert.equal(state.uc, true);
    assert.equal(state.fh, "fh5");
    assert.equal(state.by, 1200);
    assert.equal(state.tabs.length, 2);
    assert.equal(state.th, "th2");
    assert.equal(state.id, true);

    const paintChanged = applyFramePayloadState(state, {
      connected: true,
      activeTargetId: "t2",
      tabs: [{ targetId: "t1", title: "One" }, { targetId: "t2", title: "Two" }],
      tabsHash: "th2",
      page: { title: "Two", url: "https://b.test" },
      seq: 8,
      frameHash: "fh8",
      imageBytes: 2400,
      imageDataUrl: "data:image/jpeg;base64,AAAA",
      changed: true,
      unchanged: false,
      screencastPausedIdle: false,
      popupSwitched: true,
    }, 1, 55);
    assert.equal(paintChanged, true);
    assert.equal(state.uc, false);
    assert.equal(state.seq, 8);
    assert.equal(state.fh, "fh8");
    assert.equal(state.by, 2400);
    assert.equal(state.aid, "t2");
    assert.equal(state.id, false);
    assert.equal(state.pg.url, "https://b.test");

    state.pa = true;
    state.st = false;
    state.pe = 1;
    // Legacy payload without pauseEpoch preserves local paused state on live poll (totalMs > 0)
    const paintWhilePaused = applyFramePayloadState(state, {
      connected: true,
      activeTargetId: "t2",
      paused: false,
      screencastPausedIdle: false,
      changed: false,
      unchanged: true,
    }, 1, 30);
    assert.equal(paintWhilePaused, false);
    assert.equal(state.pa, true);
    assert.equal(state.id, false);

    // Stale pauseEpoch <= S.pe is ignored on live poll
    applyFramePayloadState(state, {
      connected: true,
      activeTargetId: "t2",
      paused: false,
      pauseEpoch: 1,
      changed: false,
      unchanged: true,
    }, 1, 40);
    assert.equal(state.pa, true);
    assert.equal(state.pe, 1);

    // Newer server pauseEpoch > S.pe reconciles paused/resumed deterministically on live poll!
    applyFramePayloadState(state, {
      connected: true,
      activeTargetId: "t2",
      paused: false,
      pauseEpoch: 2,
      changed: false,
      unchanged: true,
    }, 1, 45);
    assert.equal(state.pa, false);
    assert.equal(state.st, true);
    assert.equal(state.pe, 2);

    applyFramePayloadState(state, {
      connected: true,
      activeTargetId: "t2",
      paused: true,
      pauseEpoch: 3,
      changed: false,
      unchanged: true,
    }, 1, 50);
    assert.equal(state.pa, true);
    assert.equal(state.st, false);
    assert.equal(state.pe, 3);
  });

  it("ships clean, responsive Remote Cast panel bundle without internal jargon", () => {
    const html = fs.readFileSync(path.join(__dirname, "dist", "panel.html"), "utf8");
    const stageSrc = fs.readFileSync(path.join(__dirname, "stage.ts"), "utf8");
    const viewSrc = fs.readFileSync(path.join(__dirname, "chrome-view.ts"), "utf8");

    // Zero internal jargon (exclude internal SSR boot placeholder token)
    const htmlNoBoot = html.replace(/__CHROME_STREAM_BOOT__/g, "");
    for (const jargon of ["SHA-1", "0600 Unix Socket", "Local Loopback", "CDP", "CHROME_STREAM_"]) {
      assert.ok(!htmlNoBoot.includes(jargon), `panel.html must not expose internal jargon: ${jargon}`);
    }

    assert.ok(!/\b(?:inner|outer)HTML\b/.test(stageSrc), "stage.ts must not use innerHTML/outerHTML");
    assert.ok(!/\b(?:inner|outer)HTML\b/.test(viewSrc), "chrome-view.ts must not use innerHTML/outerHTML");
    assert.equal(LATEST_PROTOCOL_VERSION, "2026-01-26");
    assert.equal(typeof App, "function");
    assert.equal(typeof applyDocumentTheme, "function");
    assert.equal(typeof applyHostContext, "function");
    assert.equal(typeof applyHostFonts, "function");

    const styleMatch = html.match(/<style>([\s\S]*?)<\/style>/);
    assert.ok(styleMatch, "panel.html must have inline <style>");
    const css = styleMatch[1];
    assert.ok(!/(?:^|[},])\.wn\{/.test(css), "standalone .wn box rule must not collide with .ed.wn/.rd.wn dots");

    // Stage, dimming, and capability invariants
    assert.ok(css.includes("filter:brightness(.7)"), "stage canvas dimming must use filter:brightness(.7)");
    assert.ok(css.includes("container-type:size") && css.includes("100cqw") && css.includes("100cqh"));
    assert.ok(css.includes("max-width:calc(100vw - 16px)") || css.includes("max-width:calc(100vw-16px)"));
    assert.ok(html.includes("createImageBitmap"));
    assert.ok(html.includes("IntersectionObserver"));
    assert.ok(html.includes("pointerenter"));
    assert.ok(html.includes("pageshow"));
    assert.ok(html.includes("displayMode"));
    assert.ok(html.includes("containerDimensions"));
    assert.ok(!html.includes("S.on||S.pf?.valid") && !html.includes("S.on || S.pf?.valid"), "must never auto-dial Chrome when disconnected");

    // RTT telemetry dot thresholds: ok <80ms, wn <200ms, er >=200ms
    assert.equal(rttBand(0), "ok");
    assert.equal(rttBand(42), "ok");
    assert.equal(rttBand(79), "ok");
    assert.equal(rttBand(80), "wn");
    assert.equal(rttBand(199), "wn");
    assert.equal(rttBand(200), "er");
    assert.equal(rttBand(520), "er");
  });

  it("ignores transparent or low-alpha --color-background-primary and parses alpha in parseColorLum()", () => {
    const props = new Map<string, string>();
    const fakeEl: BridgeStyleTarget = {
      style: {
        setProperty(k: string, v: string) {
          props.set(k, v);
        },
      },
    };

    for (const bad of [
      "",
      "   ",
      "transparent",
      "Transparent",
      "rgba(0, 0, 0, 0)",
      "rgba(255, 255, 255, 0)",
      "rgba(20, 19, 17, 0.5)",
      "rgba(20, 19, 17, 0.89)",
      "rgb(0 0 0 / 0)",
      "rgb(255 255 255 / 50%)",
      "#00000000",
      "#0B0D1280",
      "#0000",
      "hsla(0, 0%, 100%, 0)",
    ]) {
      props.clear();
      applyHostStyleVariables(
        {
          "--color-background-primary": bad,
          "--color-text-primary": "#F2F4F8",
        },
        fakeEl
      );
      assert.equal(
        props.has("--color-background-primary"),
        false,
        `expected --color-background-primary=${JSON.stringify(bad)} to be ignored`
      );
      assert.equal(props.get("--color-text-primary"), "#F2F4F8");
    }

    for (const ok of ["#0B0D12", "#F8FAFD", "#0B0D12ff", "rgb(11, 13, 18)", "rgba(11, 13, 18, 0.95)", "rgb(248 250 253 / 95%)"]) {
      props.clear();
      applyHostStyleVariables({ "--color-background-primary": ok }, fakeEl);
      assert.equal(props.get("--color-background-primary"), ok, `expected opaque ${ok} to be applied`);
    }

    assert.equal(parseColorLum("transparent"), null);
    assert.equal(parseColorLum("rgba(255, 255, 255, 0)"), null);
    assert.equal(parseColorLum("rgba(255, 255, 255, 0.49)"), null);
    assert.equal(parseColorLum("rgb(255 255 255 / 40%)"), null);
    assert.equal(parseColorLum("#ffffff00"), null);
    assert.equal(parseColorLum("#ffffff40"), null);
    assert.ok((parseColorLum("rgba(255, 255, 255, 0.5)") ?? 0) > 0.9);
    assert.ok((parseColorLum("#0B0D12ff") ?? 1) < 0.1);
    assert.ok((parseColorLum("#F8FAFD") ?? 0) > 0.9);
  });

  it("resolves bilingual locale and computes RTT-adaptive idle/hidden poll timings", () => {
    assert.equal(parsePanelLocaleTag("C"), null);
    assert.equal(parsePanelLocaleTag("POSIX"), null);
    assert.equal(parsePanelLocaleTag("zh_TW"), "zh-CN");
    assert.equal(parsePanelLocaleTag("ja-JP"), "en");
    assert.equal(resolvePanelLang({ saved: "en", hostLocale: "zh-CN", navLang: "zh-CN" }), "en");
    assert.equal(resolvePanelLang({ saved: "", hostLocale: "zh-Hans-CN", navLang: "en-US" }), "zh-CN");
    assert.equal(resolvePanelLang({ saved: "", hostLocale: "", navLang: "fr-FR", bootLocale: "zh-CN" }), "en");
    assert.equal(resolvePanelLang({}), "en");

    const net = new AdaptiveBandwidthController("auto");
    assert.deepEqual(net.computePollTiming({ idleMs: 15000, inputBusy: false, screencastIdle: true }), {
      waitMs: 0,
      nextDelayMs: 4000,
    });

    // Uncalibrated / fast RTT (< 140ms)
    assert.deepEqual(net.computePollTiming({ hidden: true, idleMs: 0 }), { waitMs: 0, nextDelayMs: 2000 });
    assert.equal(net.computeOfflinePollDelay({ hidden: true }), 3000);
    assert.equal(net.computeOfflinePollDelay({ hidden: false }), 3000);

    // Fast calibrated (60ms) + error backoff
    net.recordSample({ totalMs: 160, serverMs: 100, imageBytes: 5000, now: 1000 });
    assert.deepEqual(net.computePollTiming({ hidden: true }), { waitMs: 0, nextDelayMs: 2000 });
    assert.deepEqual(net.computePollTiming({ hidden: true, errCount: 1 }), { waitMs: 0, nextDelayMs: 4000 });
    assert.deepEqual(net.computePollTiming({ hidden: true, errCount: 2 }), { waitMs: 0, nextDelayMs: 8000 });

    // Medium RTT (200ms)
    const netMed = new AdaptiveBandwidthController("auto");
    netMed.recordSample({ totalMs: 250, serverMs: 50, imageBytes: 5000, now: 1000 });
    assert.deepEqual(netMed.computePollTiming({ hidden: true }), { waitMs: 0, nextDelayMs: 4000 });
    assert.equal(netMed.computeOfflinePollDelay({ hidden: true }), 5000);

    // Slow RTT (500ms)
    const netSlow = new AdaptiveBandwidthController("auto");
    netSlow.recordSample({ totalMs: 550, serverMs: 50, imageBytes: 5000, now: 1000 });
    assert.deepEqual(netSlow.computePollTiming({ hidden: true }), { waitMs: 0, nextDelayMs: 8000 });
    assert.equal(netSlow.computeOfflinePollDelay({ hidden: true }), 7500);

    // Ultra-slow RTT (900ms) + error backoff cap
    const netUltra = new AdaptiveBandwidthController("auto");
    netUltra.recordSample({ totalMs: 950, serverMs: 50, imageBytes: 5000, now: 1000 });
    assert.deepEqual(netUltra.computePollTiming({ hidden: true }), { waitMs: 0, nextDelayMs: 12000 });
    assert.deepEqual(netUltra.computePollTiming({ hidden: true, errCount: 3 }), { waitMs: 0, nextDelayMs: 30000 });
    assert.equal(netUltra.computeOfflinePollDelay({ hidden: true }), 10000);
    assert.equal(netUltra.computeOfflinePollDelay({ hidden: true, errCount: 2 }), 30000);

    // WAN 300ms active & medium watch (<15s) keeps minimal delay (sustaining >= 3 fps) instead of r * 3 stalls,
    // while deep idle (>=30s), screencastIdle, errors, and offline probes enforce the r * 3 weak-net floor.
    const net300 = new AdaptiveBandwidthController("auto");
    net300.recordSample({ totalMs: 300, serverMs: 0, imageBytes: 5000, now: 1000 });
    assert.equal(net300.computePollTiming({ idleMs: 800 }).waitMs, 0);
    assert.ok(net300.computePollTiming({ idleMs: 800 }).nextDelayMs <= 30, "active WAN interaction must not sleep 160-300ms after RPC");
    assert.ok(net300.computePollTiming({ idleMs: 6000, settled: false }).nextDelayMs <= 35, "medium watch on 300ms WAN must sustain >= 3 fps");
    assert.ok(net300.computePollTiming({ idleMs: 1500, settled: true }).nextDelayMs <= 240);
    assert.ok(net300.computePollTiming({ idleMs: 30_000 }).nextDelayMs >= 900);
    assert.ok(net300.computePollTiming({ idleMs: 4000, errCount: 1 }).nextDelayMs >= 900);
    assert.ok(net300.computePollTiming({ idleMs: 15_000, screencastIdle: true }).nextDelayMs >= 900);
    assert.ok(net300.computeOfflinePollDelay({ hidden: false }) >= 900);

    const netExtreme = new AdaptiveBandwidthController("auto");
    netExtreme.recordSample({ totalMs: 6000, serverMs: 0, imageBytes: 5000, now: 1000 });
    assert.equal(netExtreme.computePollTiming({ idleMs: 30_000 }).nextDelayMs, 15000);
    assert.equal(netExtreme.computeOfflinePollDelay({ hidden: false }), 15000);
  });

  it("wires reveal observers (ResizeObserver, IntersectionObserver, hostContext, pointerenter), throttles, and tears down cleanly", () => {
    const makeEmitter = () => {
      const listeners = new Map<string, Array<{ fn: (arg?: any) => void; opts?: AddEventListenerOptions | boolean }>>();
      return {
        listeners,
        addEventListener(ev: string, fn: (arg?: any) => void, opts?: AddEventListenerOptions | boolean) {
          if (!listeners.has(ev)) listeners.set(ev, []);
          listeners.get(ev)!.push({ fn, opts });
        },
        removeEventListener(ev: string, fn: (arg?: any) => void) {
          const arr = listeners.get(ev);
          if (!arr) return;
          listeners.set(ev, arr.filter((x) => x.fn !== fn));
        },
        emit(ev: string, arg?: unknown) {
          for (const item of [...(listeners.get(ev) || [])]) item.fn(arg);
        },
      };
    };

    const rootEl = { ...makeEmitter(), clientWidth: 0, clientHeight: 0 };
    const fakeDoc = { ...makeEmitter(), documentElement: rootEl, visibilityState: "hidden" };
    const fakeWin = makeEmitter();
    let baseHostCtxCalls = 0;
    const fakeApp = {
      onhostcontextchanged: (_delta: Record<string, unknown>) => {
        baseHostCtxCalls += 1;
      },
    };

    let roCb: ((entries: ReadonlyArray<{ contentRect?: { width: number; height: number } }>) => void) | null = null;
    let roDisconnected = false;
    let roTarget: unknown = null;
    class FakeRO {
      constructor(cb: (entries: ReadonlyArray<{ contentRect?: { width: number; height: number } }>) => void) { roCb = cb; }
      observe(el: unknown) { roTarget = el; }
      disconnect() { roDisconnected = true; }
    }

    let ioCb: ((entries: ReadonlyArray<{ isIntersecting?: boolean }>) => void) | null = null;
    let ioOpts: { threshold?: number } | undefined;
    let ioDisconnected = false;
    let ioTarget: unknown = null;
    class FakeIO {
      constructor(cb: (entries: ReadonlyArray<{ isIntersecting?: boolean }>) => void, opts?: { threshold?: number }) { ioCb = cb; ioOpts = opts; }
      observe(el: unknown) { ioTarget = el; }
      disconnect() { ioDisconnected = true; }
    }

    let tNow = 1000, lastFetchAt = 1000, reveals = 0, hides = 0;
    const stop = setupRevealObservers({
      rootDoc: fakeDoc,
      rootWin: fakeWin,
      bridgeApp: fakeApp,
      onReveal: () => { reveals += 1; },
      onHide: () => { hides += 1; },
      getLastFetchAt: () => lastFetchAt,
      clock: () => tNow,
      ResizeObs: FakeRO,
      IntersectionObs: FakeIO,
    });

    assert.equal(roTarget, rootEl);
    assert.equal(ioTarget, rootEl);
    assert.deepEqual(ioOpts, { threshold: 0 });

    // ResizeObserver: collapsed -> visible triggers reveal; already visible resize does not; rapid edge throttled within 250ms
    roCb!([{ contentRect: { width: 0, height: 0 } }]);
    assert.equal(reveals, 0);
    roCb!([{ contentRect: { width: 420, height: 600 } }]);
    assert.equal(reveals, 1);
    tNow += 300;
    roCb!([{ contentRect: { width: 520, height: 640 } }]);
    assert.equal(reveals, 1);

    // IntersectionObserver: !wasVis -> isIntersecting triggers reveal; throttle suppresses immediate duplicate
    ioCb!([{ isIntersecting: false }]);
    assert.equal(reveals, 1);
    ioCb!([{ isIntersecting: true }]);
    assert.equal(reveals, 2);
    tNow += 100;
    ioCb!([{ isIntersecting: false }, { isIntersecting: true }]);
    assert.equal(reveals, 2);
    tNow += 300;
    ioCb!([{ isIntersecting: false }]);
    ioCb!([{ isIntersecting: true }]);
    assert.equal(reveals, 3);

    // hostContextChanged triggers only for containerDimensions / displayMode
    fakeApp.onhostcontextchanged({ theme: "dark" });
    assert.equal(baseHostCtxCalls, 1);
    assert.equal(reveals, 3);
    tNow += 300;
    fakeApp.onhostcontextchanged({ containerDimensions: { width: 480 } });
    assert.equal(baseHostCtxCalls, 2);
    assert.equal(reveals, 4);
    tNow += 300;
    fakeApp.onhostcontextchanged({ displayMode: "fullscreen" });
    assert.equal(reveals, 5);

    // pointerenter: passive:true, only fires when stale > 900ms
    const ptrEntries = rootEl.listeners.get("pointerenter")!;
    assert.equal(ptrEntries.length, 1);
    assert.deepEqual(ptrEntries[0].opts, { passive: true });
    lastFetchAt = tNow - 500;
    tNow += 300;
    rootEl.emit("pointerenter");
    assert.equal(reveals, 5);
    lastFetchAt = tNow - 950;
    rootEl.emit("pointerenter");
    assert.equal(reveals, 6);

    // visibilitychange, focus, pageshow
    fakeDoc.visibilityState = "hidden";
    fakeDoc.emit("visibilitychange");
    assert.equal(hides, 1);
    tNow += 300;
    fakeDoc.visibilityState = "visible";
    fakeDoc.emit("visibilitychange");
    assert.equal(reveals, 7);
    tNow += 300;
    fakeWin.emit("focus");
    assert.equal(reveals, 8);
    tNow += 300;
    fakeWin.emit("pageshow");
    assert.equal(reveals, 9);

    // Teardown cleanly disconnects observers and removes listeners
    stop();
    assert.equal(roDisconnected, true);
    assert.equal(ioDisconnected, true);
    assert.equal(fakeDoc.listeners.get("visibilitychange")!.length, 0);
    assert.equal(fakeWin.listeners.get("focus")!.length, 0);
    assert.equal(fakeWin.listeners.get("pageshow")!.length, 0);
    assert.equal(rootEl.listeners.get("pointerenter")!.length, 0);
    fakeApp.onhostcontextchanged({ displayMode: "inline" });
    assert.equal(reveals, 9);
    assert.equal(baseHostCtxCalls, 4);
  });

  it("resolveStageAspect locks viewport aspect across all quality tiers without zoom jitter", () => {
    for (const [imgW, imgH] of [
      [800, 500],
      [798, 500],
      [960, 600],
      [1152, 720],
      [1440, 900],
      [2880, 1800],
    ]) {
      assert.equal(resolveStageAspect(1440, 900, imgW, imgH), 1.6);
    }

    assert.equal(resolveStageAspect(400, 850, 245, 520), 0.4706);
    assert.equal(resolveStageAspect(1280, 800, 419, 520), +(419 / 520).toFixed(4));
    assert.equal(resolveStageAspect(0, 0, 960, 600), 1.6);
    assert.equal(resolveStageAspect(0, 0, 0, 0), 0);
  });

  it("isSafeImageUrl allows only base64 raster jpeg/webp/png data URLs", () => {
    assert.equal(isSafeImageUrl("data:image/jpeg;base64,/9j/4AAQ"), true);
    assert.equal(isSafeImageUrl("data:image/webp;base64,UklGRg=="), true);
    assert.equal(isSafeImageUrl("data:image/png;base64,iVBORw0KGgo="), true);
    assert.equal(isSafeImageUrl("DATA:IMAGE/PNG;BASE64,iVBORw0KGgo="), true);
    assert.equal(isSafeImageUrl("data:image/svg+xml;base64,PHN2Zz4="), false);
    assert.equal(isSafeImageUrl("data:image/svg+xml,<svg/>"), false);
    assert.equal(isSafeImageUrl("data:image/png,not-base64"), false);
    assert.equal(isSafeImageUrl("data:text/html,<script>alert(1)</script>"), false);
    assert.equal(isSafeImageUrl("https://example.com/a.png"), false);
  });
});
