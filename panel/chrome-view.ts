// Shared mountable Remote Cast view module (standalone panel + Agy Deck embedded tab).
// Zero App()/localStorage dependency, pure DOM createElement, scoped under .rc-scope.

import type { ThemePreference } from "./kit/bridge.ts";
import {
  AdaptiveBandwidthController, applyFramePayloadState, applyOptimisticTabClose,
  coalesceInputEvents, isBusyErrorText, isNoTabsPayload, isSafeImageUrl, isTargetErrorText,
  mapBridgeErrorKey, resolvePanelLang, resolveStageAspect, rttBand,
} from "./net-policy.ts";
import type {
  FramePayload, InputEventPayload, PanelLang, PanelState, PortFileInfo, QualityMode, TabInfo,
} from "./net-policy.ts";
import { I18N } from "./i18n.ts";
import type { I18nDict } from "./i18n.ts";
import { createRpcScheduler } from "./rpc-scheduler.ts";
import {
  buildChromeDomTree, CFG_SPECS, createDomHelpers, DIALOG_LABEL_KEYS, DIALOG_TYPES,
  PAGE_ACTIONS, paintFrameToCanvas, parseHostTheme, parseThemePref, QUALITY_KEYS, SVG_ICONS,
} from "./chrome-dom.ts";
import type {
  BootPayload, CfgState, ChromeLogicalTool, ChromeToolResult, ChromeViewHandle, ChromeViewHost,
} from "./chrome-dom.ts";
import { bindStageInputs } from "./chrome-input.ts";

export type {
  BootPayload, CfgState, ChromeLogicalTool, ChromeToolResult, ChromeViewHandle, ChromeViewHost,
};

type Tm = ReturnType<typeof setTimeout> | number;
const numVal = (v: unknown): number => +(v as number) || 0;

export function mountChromeView(root: HTMLElement, host: ChromeViewHost): ChromeViewHandle {
  const doc = host.doc, win = host.win ?? (typeof window === "undefined" ? undefined : window);
  const embedded = host.embedded, nav = typeof navigator === "undefined" ? undefined : navigator;
  const net = new AdaptiveBandwidthController("auto"), boot: BootPayload = host.initialBoot ?? {};
  const isMac = /mac/i.test(nav?.platform || nav?.userAgent || "");

  const cleanups: Array<() => void> = [];
  let destroyed = false;
  const on = (n: EventTarget | null | undefined, ev: string, fn: (e: any) => void, o?: AddEventListenerOptions | boolean): void => {
    (n as any)?.addEventListener?.(ev, fn, o);
    if (n === doc || n === win) cleanups.push(() => (n as any)?.removeEventListener?.(ev, fn, o));
  };
  const ck = (n: EventTarget | null | undefined, fn: (e: any) => void): void => on(n, "click", fn);
  const pd = (e: { preventDefault(): void }): void => e.preventDefault();
  const sp = (e: { stopPropagation(): void }): void => e.stopPropagation();
  const bumpErr = (n: number): number => Math.min(4, n + 1);
  const pNow = (): number => (typeof performance !== "undefined" ? performance.now() : Date.now());
  const nowMs = (): number => Date.now();
  const sTm = (f: () => void, m?: number): Tm => globalThis.setTimeout(f, m);
  const cTm = (i: Tm): void => { if (i && i !== -1) globalThis.clearTimeout(i as ReturnType<typeof setTimeout>); };
  const hid = (): boolean => (host.isHidden ? host.isHidden() : doc.visibilityState === "hidden");
  const actv = (): boolean => (host.isActive ? host.isActive() : true);

  const dom = createDomHelpers(doc, embedded);
  const { D, sa, sA, tx, hd, tg, tog, disN, h } = dom;

  const bootEp = numVal(boot.epoch) || 1;
  const S: PanelState = {
    on: !!boot.connected, cm: boot.connectionMode || "", cr: !!boot.crisp, fm: boot.format || "",
    tabs: Array.isArray(boot.tabs) ? boot.tabs : [], th: boot.tabsHash || "",
    aid: boot.activeTargetId || null, ep: bootEp, tep: bootEp, pe: numVal(boot.pauseEpoch),
    pg: boot.page || {}, seq: host.useSwr ? 0 : boot.seq || 0, fh: host.useSwr ? "" : boot.frameHash || "",
    by: host.useSwr ? 0 : boot.imageBytes || 0, uc: false, nv: false, st: !boot.paused,
    pa: !!boot.paused, id: !!boot.screencastPausedIdle, dlg: boot.dialog || null,
    nt: !!(boot.connected && isNoTabsPayload(boot)),
  };

  let cfg: CfgState = {
    lang: "auto", defaultQuality: "auto", defaultConnectMode: "auto",
    bgPollIntervalSec: 0, idlePauseSec: 12, theme: "system", lastHostTheme: "dark",
    ...(boot.settings as Partial<CfgState> | undefined),
  };
  let cfgPath = boot.settingsPath || "settings.json", cfgGen = +(boot.settingsGen ?? 0) || 0, cfgErr = boot.settingsError || "";
  let thP: ThemePreference = host.initialTheme ?? parseThemePref(cfg.theme);
  let lht: "light" | "dark" = host.savedHostTheme ?? parseHostTheme(cfg.lastHostTheme), oht = lht, thIn = 0, thLk = 0;
  let hostLoc: string | null = host.hostLocale ?? null, savedLg = host.savedLangChoice || "";
  const pickLg = (hl = hostLoc): PanelLang => resolvePanelLang({
    saved: cfg.lang && cfg.lang !== "auto" ? cfg.lang : savedLg,
    hostLocale: hl || "", navLang: nav?.language || "", bootLocale: boot.locale || host.rawBootLocale || "",
  });
  let curLg: PanelLang = host.initialLang ?? pickLg(), T: I18nDict = I18N[curLg] || I18N.en;
  let portF: PortFileInfo | null = boot.portFile || null, tabSig = "", qApp = boot.qualityApplied || "low";
  let errCode: string | null = null, errRaw: string | null = null, errDet = 0, cErr = false, hadTabs = S.tabs.length > 0;
  let isCn: string | 0 = 0, isCnCancel = 0, connGen = 0, isDisc = 0, isPa = 0, isSw = 0;
  let isSb = !!(boot.connected && (boot.standby === true || (boot.paused === true && boot.standby !== false)));
  let qMode: QualityMode = (QUALITY_KEYS.includes(cfg.defaultQuality) ? cfg.defaultQuality : "auto") as QualityMode;
  let lastMode = "personal", dlgKey = "", imeOn = false, popOn = false, setOn = false;
  let qIn: Array<[InputEventPayload, string | null, number]> = [], inB = 0, inT: Tm = 0, pB = 0, pT: Tm = 0;
  let oT: Tm = 0, oB = 0, urg = 0, act = nowMs(), tT: Tm = 0, dropTimers = (): void => {};
  let pErr = 0, offErr = 0, offUrg = 0, pollSeq = 0;
  let lastFetchAt = boot.connected ? (host.freshBoot ? +(boot.bootTs || nowMs()) : nowMs()) : 0, lastForceAt = 0;
  let pGen = 0, painted = 0, started = 0, synced = 0;
  let ready = host.initialReady ? 1 : 0, canTools = host.initialCanCallTools ? 1 : 0;
  let tSig = "", lAr = 0, fTimes: number[] = [], fpsVal = 0, saveT: Tm = 0;
  const closing = new Set<string>(), tMap = new Map<string, HTMLElement>();
  let lNodes: HTMLElement[] = [], gNodes: HTMLElement[] = [], qBtns: HTMLElement[] = [];
  let lgBtns: HTMLElement[] = [], thBtns: HTMLElement[] = [];

  const syncNetCfg = (): void => {
    net.bgPollIntervalSec = +cfg.bgPollIntervalSec || 0;
    const wc = +(cfg.wheelCoalesceMs ?? 0);
    if (wc >= 20) net.wheelCoalesceMs = wc;
  };
  net.setMode(qMode);
  syncNetCfg();

  const vp = (): [number, number] => [+(S.pg.viewportWidth ?? 0) || 1280, +(S.pg.viewportHeight ?? 0) || 800];
  const qName = (q: string): string => T[`q_${QUALITY_KEYS.includes(q) ? q : "low"}`] || q;
  const qEff = (): QualityMode => net.getEffectiveQuality();
  const qLbl = (): string => { const e = qName(qApp || qEff()); return qMode === "auto" ? T.ap + e : e; };
  const qArgs = (): { qualityPreset: string; rttMs: number } => ({ qualityPreset: qEff(), rttMs: net.ewmaRttMs || 0 });
  const ksgArgs = (): { knownSettingsGen?: number } => (cfgGen > 0 ? { knownSettingsGen: cfgGen } : {});
  const canCall = (): boolean => !!ready && !!canTools && !destroyed;
  const eRaw = (e: unknown): string => typeof e === "string" ? e : (e as { message?: string } | null)?.message || String(e || "");
  const eCode = (d: FramePayload | null | undefined, fb?: string): string | null => d?.errorCode ? `e_${d.errorCode}` : fb || null;
  const isTE = (e: unknown): boolean => isTargetErrorText((e as { message?: string } | null)?.message);

  const rpcSc = createRpcScheduler({
    callTool: host.callTool, isDestroyed: () => destroyed, canCallTools: () => !!canTools,
    shouldDropLongPoll: () => !net.canLongPoll() || inB > 0 || qIn.length > 0, setTimer: sTm,
  });

  const sendIn = (events: InputEventPayload[], targetId?: string, targetEpoch?: number, extra?: Record<string, unknown>) =>
    rpcSc.call("input", {
      ...(targetId ? { targetId } : {}),
      ...(Number.isFinite(targetEpoch) && targetEpoch! > 0 ? { targetEpoch } : {}),
      events, ...extra,
    });
  const dropIn = (): void => { qIn = []; cTm(inT); inT = 0; dropTimers(); };
  const evIn = (action: string, o: Record<string, unknown> = {}, imm = 1, tid = S.aid, tep = S.tep): void =>
    pushIn({ action, ...o }, imm, tid, tep);
  const kyIn = (key: string, modifiers?: number, imm: number | boolean = 1): void =>
    evIn("key", modifiers ? { key, modifiers } : { key }, imm ? 1 : 0);
  const isRec = (d: FramePayload | null | undefined): boolean => Boolean(d?.recovered || isTargetErrorText(d?.error));
  const focusSt = (): void => (D.si || D.st)?.focus?.({ preventScroll: true });
  const toast = (m: string): void => {
    if (!m || !D.ts) return;
    tx(D.ts, m); tg(D.ts, "on", 1); cTm(tT); tT = sTm(() => tg(D.ts, "on", 0), 1600);
  };
  const setPf = (d: FramePayload | null | undefined): void => {
    if (!d) return;
    if (d.portFile) portF = d.portFile;
    if (d.connectionMode) S.cm = d.connectionMode;
    const e = numVal(d.epoch); if (e > 0) S.tep = e;
    syncCfg(d);
  };
  const syncTabList = (d: FramePayload | null | undefined): void => {
    if (!Array.isArray(d?.tabs)) return;
    S.tabs = d.tabs; if (d.tabs.length > 0) hadTabs = true; S.th = d.tabsHash || "";
    setMeta(S.tabs.find((t) => t.targetId === S.aid)); uTabs();
  };
  const clsP = (): void => { if (popOn) setPop(false); if (setOn) setSet(false); };
  const bumpPe = (d: FramePayload): void => { const pe = +(d.pauseEpoch ?? NaN); if (Number.isFinite(pe) && pe >= S.pe) S.pe = pe; };
  const syncPe = (d: FramePayload | null | undefined, fb?: boolean): number => {
    const pe = +(d?.pauseEpoch ?? NaN), g = Number.isFinite(pe) && pe > S.pe;
    if (g) S.pe = pe;
    if (typeof d?.paused === "boolean" && (g || fb)) { S.pa = d.paused; S.st = !S.pa; return g ? 1 : 0; }
    return 0;
  };
  const clrTm = (w: number | boolean): void => { if (w) { cTm(pT); pT = 0; } else { cTm(oT); oT = 0; } };
  const saveSwr = (): void => {
    const pf = portF ? { valid: !!portF.valid, fallback: !!portF.fallback, port: portF.port ?? null } : null;
    const st = { ...cfg } as Record<string, unknown>; delete st.portFile; delete st.userDataDir;
    host.onSaveSwr?.({
      connected: S.on, connectionMode: S.cm || null, tabs: S.tabs, tabsHash: S.th, activeTargetId: S.aid,
      page: S.pg, qualityApplied: qApp, paused: S.pa, standby: isSb, noTabs: S.nt, portFile: pf, settings: st,
    } as unknown as BootPayload);
  };
  const hideCvs = (): void => {
    pGen++; painted = 0;
    const v = D.vc;
    if (v) {
      if (v.width || v.height) { v.getContext?.("2d")?.clearRect?.(0, 0, v.width, v.height); v.width = v.height = 0; }
      hd(v, 1); v.className = "c";
    }
    hd(D.ph, 0); hd(D.pb, 1);
  };
  const liveSched = (): void => { if (!destroyed && S.on && !isSb && S.st && !S.pa && !isDisc) sched(nextMs(0), 0); };

  const setErr = (code?: string | null, raw?: unknown, st?: number | boolean): void => {
    errCode = code || null; errRaw = raw ? eRaw(raw) : null; cErr = !!st && !!(code || raw); errDet = 0;
    syncBnr(); syncDots();
  };
  const setPErr = (d: FramePayload | null | undefined, fb?: string, st?: number | boolean): void =>
    !d?.errorCode && !d?.error ? setErr() : setErr(eCode(d, fb || (isBusyErrorText(d?.error) ? "b_busy" : undefined)), d.error, st);
  const setBErr = (err: unknown, st?: number | boolean): void => { const r = eRaw(err); setErr(mapBridgeErrorKey(r), r, st); };
  const setSb = (d: FramePayload, live?: boolean): void => {
    S.on = isSb = S.pa = true; S.st = S.id = false; S.nt = isNoTabsPayload(d); setPf(d); if (live) bumpPe(d);
  };
  const chkConn = (d: FramePayload | null | undefined): boolean => {
    if (d?.connected === false && !isRec(d)) { goOff(eCode(d, "e_conn_lost"), d.error, d.portFile); return true; }
    return false;
  };

  const bumpFps = (hit: number | boolean): void => {
    const t = nowMs(); if (hit) fTimes.push(t);
    while (fTimes.length && t - fTimes[0] > 1500) fTimes.shift();
    fpsVal = fTimes.length ? Math.min(60, Math.round(fTimes.length / 1.5)) : 0;
  };
  const fitStage = (nw = painted ? D.vc.width : 0, nh = painted ? D.vc.height : 0): void => {
    const a = resolveStageAspect(+(S.pg.viewportWidth ?? 0), +(S.pg.viewportHeight ?? 0), nw, nh);
    if (a && a !== lAr) { lAr = a; D.vw?.style?.setProperty("--ar", String(a)); D.st?.style?.setProperty("--ar", String(a)); }
  };
  const paint = (url: string): void => {
    if (destroyed || !isSafeImageUrl(url)) return;
    paintFrameToCanvas({
      url, gen: ++pGen, viewport: vp(),
      isCurrent: (g) => !destroyed && S.on && !isSb && g === pGen && !(embedded && (hid() || !actv())),
      getCanvas: () => D.vc, onResize: fitStage,
      onPainted: () => { painted = 1; bumpFps(1); hd(D.vc, 0); hd(D.ph, 1); setSw(0); uSt(); },
    });
  };
  const setPop = (o: boolean): void => { popOn = !!o; if (popOn) setSet(false); hd(D.pp, !popOn); sA(D.bq, "e", popOn); };
  const setSet = (o: boolean): void => {
    setOn = !!o; if (setOn) setPop(false); hd(D.sw, !setOn); sA(D.bg, "e", setOn); sA(D.bg0, "e", setOn);
    if (setOn) syncCfgUi();
  };
  const setIme = (o: boolean): void => {
    imeOn = !!o; hd(D.im, !imeOn); sA(D.bi, "e", imeOn); tg(D.st, "im", imeOn); tg(D.bi, "on", imeOn);
    if (imeOn) D.ti?.focus?.();
  };

  const syncBnr = (): void => {
    const txt = !errCode && !errRaw ? "" : T[errCode || ""] || (curLg === "zh-CN" ? T.b_generic : errRaw || T.b_generic);
    const det = !!(errRaw && errRaw !== txt), live = S.on && !isSb;
    const g = live && S.dlg && typeof S.dlg === "object" ? S.dlg : null;
    const show = (m: number): void => "dp di dk do er eb dx bn".split(" ").forEach((k, i) => hd(D[k], !(m & (1 << i))));
    const raw = errRaw || "";
    if (g) {
      const tp = g.type || "alert", key = `${g.targetId || ""}:${tp}:${g.message || ""}`;
      tg(D.bn, "wn", 1); tx(D.dp, T[DIALOG_LABEL_KEYS[Math.max(0, DIALOG_TYPES.indexOf(tp))]]);
      tx(D.dm, g.message || g.url || ""); hd(D.ed, 1);
      show(137 | (tp === "prompt" ? 2 : 0) | (tp !== "alert" ? 4 : 0));
      if (key !== dlgKey) {
        dlgKey = key;
        if (tp === "prompt") { D.di.value = g.defaultPrompt || ""; sTm(() => !destroyed && D.di?.focus?.(), 0); }
      }
    } else if (live && txt) {
      tg(D.bn, "wn", 0); tx(D.dm, txt); tx(D.ed, raw); hd(D.ed, !(det && errDet));
      show(208 | (det ? 32 : 0)); dlgKey = "";
    } else { hd(D.bn, 1); hd(D.ed, 1); dlgKey = ""; }
    const od = !live && det; tx(D.om, txt); tx(D.od2, raw); hd(D.ob2, !od); hd(D.od2, !(od && errDet)); hd(D.oe, !txt);
  };
  const syncDots = (): void => {
    const he = !!(errCode || errRaw), ok = !!portF?.valid;
    if (D.ld) D.ld.className = "ed " + (!S.on ? "" : he ? "er" : S.pa || S.id ? "wn" : S.nt ? "" : "ok");
    const oc = "ed " + (he ? "er" : isCn || isSb ? "wn" : ok ? "ok" : "");
    if (D.od) D.od.className = oc; if (D.o0) D.o0.className = oc;
    tg(D.op, "ok", !isSb && ok && !he); tg(D.op, "wn", isSb && !he); tg(D.op, "er", he);
  };
  const setSw = (v: number): void => { isSw = v ? 1 : 0; tg(D.vc, "sw", isSw); hd(D.lb, !(S.nv || isSw)); };
  const sUrl = (u: string): void => { if (D.ui && doc.activeElement !== D.ui) D.ui.value = u || ""; };
  const setMeta = (m: TabInfo | undefined): void => { if (m) { S.pg = { ...S.pg, title: m.title || "", url: m.url || "" }; sUrl(m.url || ""); } };
  const rstF = (th?: number): void => { S.seq = 0; S.fh = ""; S.cr = false; if (th) S.th = ""; };
  const clr2 = (): void => { clrTm(1); clrTm(0); };
  const syncPh = (): void => {
    if (S.nt) {
      setSw(0); S.nv = false; hideCvs(); tx(D.pm, hadTabs ? T.wc : T.nt0); tx(D.ps, hadTabs ? T.wcb : T.nt0b);
      hd(D.ps, 0); hd(D.pa2, 0); return;
    }
    hd(D.ps, 1); hd(D.pa2, 1);
    if (painted) {
      const dim = !!(S.pa || S.id); hd(D.ph, 1); hd(D.vc, 0); tg(D.vc, "pa", dim); tx(D.pb, S.pa ? T.pp : T.ip); hd(D.pb, !dim);
    } else { tx(D.pm, S.pa ? T.pd : T.ld); hd(D.ph, 0); hd(D.pb, 1); }
  };
  const syncPauseUi = (): void => {
    const lbl = S.pa ? T.rs : T.pa, dis = !canCall(), b = D.bp;
    if (b) { tg(b, "wp", S.pa); sA(b, "p", S.pa); sA(b, "l", lbl); b.title = lbl; b.disabled = Boolean(isPa || isDisc || dis); }
    tx(D.bt, lbl); disN(isDisc || dis, "dc", "n3", "n4", "rv"); sa(D.pi, "d", SVG_ICONS[S.pa ? 2 : 1]);
    syncDots(); syncPh(); uSt();
  };

  const schedOffP = (ms = net.computeOfflinePollDelay({ hidden: hid(), errCount: offErr })): void => {
    clrTm(0);
    if (!destroyed && !hid() && actv() && ms >= 0 && (!S.on || isSb) && !isCn && !isDisc && canCall()) {
      oT = sTm(() => { oT = 0; void probeOff(); }, ms);
    }
  };
  const probeOff = async (): Promise<void> => {
    if (destroyed || (S.on && !isSb) || isCn || isDisc || oB || !canCall() || !actv()) return;
    oB = 1; const seq = ++pollSeq, t0 = pNow();
    try {
      const d = await reqFrame(0, 0, 0);
      if (destroyed || seq !== pollSeq || isCn || isDisc) return;
      lastFetchAt = nowMs(); offErr = d?.error ? bumpErr(offErr) : 0;
      if (!d?.screencastPausedIdle) net.recordSample({ totalMs: Math.round(pNow() - t0), serverMs: d?.serverMs || 0, imageBytes: 0 });
      if (d?.connected === false) {
        if (isSb) { isSb = false; goOff(eCode(d), d.error, d.portFile); return; }
        setPf(d); uOff(); saveSwr();
      } else if (d?.connected === true && (d.paused || d.standby)) {
        const wasSb = isSb; setSb(d); syncPe(d, true); syncTabList(d); wasSb ? uOff() : sView(); saveSwr();
      } else if (d?.connected) { isSb = false; act = nowMs(); onPoll(d, 0, S.ep); liveSched(); return; }
      else if (d) { setPf(d); if (!S.on) uOff(); }
    } catch { if (destroyed || seq !== pollSeq) return; offErr = bumpErr(offErr); }
    finally { oB = 0; if (!destroyed && (!S.on || isSb) && !isCn && !isDisc) schedOffP(offUrg ? 20 : undefined); offUrg = 0; }
  };
  const goOff = (code?: string | null, raw?: unknown, pf?: PortFileInfo): void => {
    pollSeq++; S.on = S.pa = S.id = S.nt = S.cr = S.nv = isSb = false; isDisc = isPa = isSw = 0; cErr = hadTabs = false;
    S.dlg = null; S.st = true; S.th = S.cm = S.fm = ""; errCode = code || null; errRaw = raw ? eRaw(raw) : null;
    errDet = 0; fTimes = []; fpsVal = 0; if (pf) portF = pf;
    dropIn(); clrTm(1); sView(); saveSwr(); schedOffP();
  };
  const uOff = (): void => {
    const ok = !!portF?.valid, cnAct = isCn === "personal" || isCn === "launch";
    if (isSb) {
      tx(D.op, T.sbb); tx(D.ob, isCn === "resume" ? T.rsg : T.rsb); tx(D.orv, isDisc === 2 ? T.tdc : T.rvl); tx(D.ont, T.sbn);
      hd(D.ol, 1); hd(D.orv, 0); hd(D.ocn, 1); hd(D.dt, 1);
    } else {
      tx(D.op, ok ? (portF?.fallback ? T.rse : T.rmy) : T.nf);
      tx(D.ob, isCn === "personal" ? T.cn : T.cm); tx(D.ol, isCn === "launch" ? T.cn : T.os);
      tx(D.ocn, isCnCancel ? T.ca_ing : T.ca_cn); tx(D.ont, isCn === "personal" ? T.cn_hint : T.oss);
      hd(D.ol, 0); hd(D.orv, 1); hd(D.ocn, !cnAct); hd(D.dt, 0);
      if (!ok && D.dt && !D.dt.dataset.u) D.dt.open = true;
    }
    syncBnr(); disN(isCn || isDisc || !canCall(), "ob", "ol", "orv");
    disN(isCnCancel || !cnAct || !canCall(), "ocn"); syncDots();
  };
  const sView = (): void => {
    const off = !S.on || isSb; hd(D.vo, !off); hd(D.vn, off);
    if (!off) { clrTm(0); syncBnr(); syncPauseUi(); fitStage(); }
    else { clsP(); clrTm(1); hideCvs(); setSw(0); uOff(); }
  };

  const renderGuide = (): void => {
    if (!gNodes[0]) return;
    tx(gNodes[0], T.s1);
    const [a, b] = T.s2.split("$0");
    gNodes[1].replaceChildren(doc.createTextNode(a), h("code", "t=chrome://inspect/#remote-debugging"), doc.createTextNode(b || ""));
    tx(gNodes[2], T.s3.replace(/\*/g, ""));
  };
  const syncCfgUi = (): void => {
    for (const [id, , k] of CFG_SPECS) if (D[id]) D[id].value = String(cfg[k] ?? "");
    if (!embedded) tog(thBtns, "th", thP, "p");
    tx(D.sp2, `${T.sf}: ${cfgPath}`); if (D.sp2) D.sp2.title = cfgPath; hd(D.se, !cfgErr); tx(D.se, cfgErr ? T.sfb : "");
  };
  const putCfg = (p: Partial<CfgState>): void => { cfg = { ...cfg, ...p }; syncNetCfg(); saveSwr(); };
  const chkLg = (hl = hostLoc): void => { if (embedded) return; const nl = pickLg(hl); if (nl !== curLg) { curLg = nl; applyLangUi(); } };
  const syncCfg = (d: FramePayload, quiet?: number): void => {
    if (d.settingsPath) cfgPath = d.settingsPath;
    const ne = d.settingsError || "", ec = ne !== cfgErr; cfgErr = ne;
    const g = numVal(d.settingsGen);
    if (d.settings && typeof d.settings === "object" && (!g || g > cfgGen || quiet)) {
      const ext = !quiet && cfgGen > 0 && g > cfgGen && !saveT;
      if (g > cfgGen) cfgGen = g;
      putCfg(d.settings as Partial<CfgState>);
      if (cfg.lastHostTheme) lht = parseHostTheme(cfg.lastHostTheme);
      if (!embedded && !thLk && cfg.theme) { const nt = parseThemePref(cfg.theme); if (nt !== thP) { thP = nt; host.onThemeChange?.(nt); } }
      chkLg();
      if (setOn || ec || quiet) syncCfgUi();
      if (ext) toast(T.trl);
    } else if (ec && setOn) syncCfgUi();
  };
  const applyLangUi = (): void => {
    T = I18N[curLg] || I18N.en;
    if (!embedded) doc.documentElement.lang = curLg;
    for (const n of lNodes) {
      const ds = n.dataset, vi = T[ds.i || ""], va = T[ds.a || ""], vp0 = T[ds.p || ""], vt = T[ds.t || ""];
      if (vi) tx(n, vi);
      if (va) { sA(n, "l", va); if (n.tagName === "BUTTON" && !vt) n.title = va; }
      if (vt) n.title = vt; if (vp0) (n as HTMLInputElement).placeholder = vp0;
    }
    if (!embedded) tog(lgBtns, "lg", curLg, "p");
    for (const [, n] of tMap) sA(n.lastChild as Element | null, "l", T.ct);
    tabSig = ""; uTabs(); renderGuide(); uOff(); syncBnr(); syncPauseUi(); syncCfgUi();
  };
  const setSS = (m: string, c = ""): void => { tx(D.ss, m); if (D.ss) D.ss.className = c; };
  const saveCfg = async (patch: Record<string, unknown>, quiet?: number): Promise<boolean> => {
    if (!quiet) putCfg(patch as Partial<CfgState>);
    if ("lang" in patch) { const lv = String(patch.lang); savedLg = lv === "auto" ? "" : lv; host.onLangChange?.(lv, curLg); chkLg(); }
    if ("defaultQuality" in patch && typeof patch.defaultQuality === "string" && QUALITY_KEYS.includes(patch.defaultQuality)) {
      setQ(patch.defaultQuality, 1);
    }
    if (!canCall()) return false;
    const failSv = () => { saveT = 0; setSS(T.svf, "erc"); };
    if (!quiet) { setSS(T.sv); cTm(saveT); saveT = -1; }
    try {
      const r = await rpcSc.call("config", { action: "update", patch });
      if (destroyed) return false;
      if (r?.ok) {
        syncCfg(r, 1);
        if (!quiet) { setSS(T.svd, "hd"); saveT = sTm(() => { saveT = 0; setSS(""); }, 1800); }
        return true;
      }
      if (!quiet) failSv();
    } catch { if (!destroyed && !quiet) failSv(); }
    return false;
  };

  const mountDom = (): void => {
    const built = buildChromeDomTree({
      root, embedded, isMac, portValid: !!portF?.valid, qMode, curLg, thP, dom, ck,
      onSelectQuality: (v) => setQ(v),
      onSelectLang: (lg) => { if (curLg !== lg) { curLg = lg; applyLangUi(); void saveCfg({ lang: lg }); } },
      onSelectTheme: (v) => {
        const g = ++thLk; thP = v; host.onThemeChange?.(v); syncCfgUi();
        void saveCfg({ theme: v }).then(() => { if (thLk === g) thLk = 0; });
      },
    });
    gNodes = built.gNodes; qBtns = built.qBtns; lgBtns = built.lgBtns;
    thBtns = built.thBtns; lNodes = built.lNodes;
    applyLangUi();

    const sendTx = (pressEnter: boolean): void => {
      const v = D.ti.value;
      if (v || pressEnter) { D.ti.value = ""; toast(T.ts); evIn("type", { text: v, pressEnter }); }
    };
    const openNT = (): void => { S.nt = S.id = false; S.ep++; rstF(1); setSw(1); evIn("new_tab", { url: cfg.newTabUrl || "chrome://newtab" }); };
    const finPa = (sb: boolean): void => { if (sb) { uOff(); schedOffP(); } else { syncPauseUi(); askUrg(1); } };
    const doDisc = async (mode: "standby" | "revoke" = "standby"): Promise<void> => {
      if (isDisc || !S.on || !canCall()) return;
      const rev = mode === "revoke"; clsP(); isDisc = rev ? 2 : 1; S.ep++; dropIn(); clr2();
      isSb ? uOff() : syncPauseUi(); toast(rev ? T.tdc : T.tsbi);
      try {
        const d = await rpcSc.call("disconnect", { mode }), okU = d && d.ok !== false && !d.unconfirmed;
        if (destroyed) return;
        if (d?.connected === false && okU) { isSb = false; clrSt(); rstF(1); goOff(null, null, d.portFile); toast(T.td); return; }
        if (!rev && d?.connected === true && (d.paused || d.standby) && okU) {
          pollSeq++; isDisc = 0; setSb(d, true); setErr(); sView(); saveSwr(); schedOffP(); toast(T.tsb); return;
        }
        setPErr(d, "ed", 1);
      } catch (e) { if (!destroyed) setBErr(e, 1); }
      isDisc = 0; if (!destroyed) finPa(isSb);
    };
    const sendPa = async (want: boolean, sb?: boolean): Promise<void> => {
      if (!S.on || isDisc || !canCall() || (sb ? isCn || isPa : isPa)) return;
      const clrSb = () => (sb ? ((isCn = 0), (isSb = false), true) : false);
      const fail = (d?: FramePayload | null, e?: unknown) => {
        if (sb) isCn = 0; else isPa = 0;
        e ? setBErr(e, 1) : setPErr(d, "ep", 1); finPa(!!sb);
      };
      if (sb) { isCn = "resume"; setErr(); clrTm(0); uOff(); } else { isPa = 1; syncPauseUi(); if (want) clrTm(1); }
      try {
        const d = await sendIn([{ action: want ? "pause" : "resume" }]);
        if (destroyed) return;
        if (chkConn(d)) { if (clrSb()) schedOffP(); return; }
        if (!d || d.ok === false) return fail(d);
        bumpPe(d); pollSeq++; if (sb) clrSb(); else isPa = 0;
        S.pa = typeof d.paused === "boolean" ? d.paused : want; S.st = !S.pa; S.ep++; S.id = false; act = nowMs(); setErr();
        if (sb) { sView(); uSt(); } else syncPauseUi();
        saveSwr(); toast(S.pa ? T.tpa : T.trs);
        if (sb) { if (!S.pa) { askUrg(1); liveSched(); } else schedOffP(); } else if (S.pa) clrTm(1); else askUrg(1);
      } catch (e) { if (!destroyed) fail(null, e); }
    };
    const ansDlg = (accept: boolean): void => {
      const g = S.dlg;
      if (g) { S.dlg = null; syncBnr(); evIn("dialog", { accept, promptText: g.type === "prompt" ? D.di.value : undefined }); askUrg(1); focusSt(); }
    };
    const resOr = (fn: () => void) => () => void (isSb ? sendPa(false, true) : fn());
    for (const [ks, fn] of [
      ["ob", resOr(() => conn("personal"))],
      ["or", () => (ready ? canCall() && resOr(() => conn(lastMode, 1))() : host.onReconnect?.())],
      ["ol", () => void conn("launch", 1)], ["ocn", () => void cancelConn()],
      ["nt n2", openNT], ["n3 dc", () => void doDisc("standby")], ["n4 rv orv", () => void doDisc("revoke")],
      ["er", () => (ready ? (setErr(), askUrg(1)) : host.onReconnect?.())], ["dx", () => setErr()],
      ["eb ob2", () => { errDet ^= 1; syncBnr(); }],
      ["sn", () => { S.fh = ""; S.cr = S.id = false; act = nowMs(); setPop(false); toast(T.trf); void poll(1); }],
      ["bp", () => void sendPa(!S.pa)],
      ["pb", () => S.on && (S.pa ? void sendPa(false) : ((S.id = false), (act = nowMs()), syncPauseUi(), void poll(1)))],
      ["dk", () => ansDlg(false)], ["do", () => ansDlg(true)], ["bi", () => setIme(!imeOn)],
      ["ty", () => sendTx(false)], ["te", () => sendTx(true)],
      ["bq", (e: Event) => { sp(e); setPop(!popOn); }], ["bg bg0", (e: Event) => { sp(e); setSet(!setOn); }],
      ["sp2", () => {
        if (host.copyText) void host.copyText(cfgPath, T.tcp);
        else { nav?.clipboard?.writeText?.(cfgPath).catch(() => {}); toast(T.tcp); }
      }],
    ] as const) for (const k of ks.split(" ")) ck(D[k], fn);

    for (const [id, , k, num0] of built.cfgItems) {
      on(D[id], "change", () => void saveCfg({ [k]: num0 ? numVal(D[id].value) : D[id].value }));
    }
    const markNav = (): void => { S.nv = true; S.id = false; hd(D.lb, 0); };
    for (const s of "back,← ,bk|forward,→ ,fw|reload,↻ ,rl".split("|")) {
      const [a, p, k] = s.split(",");
      ck(D[k], () => { if (!S.pa) { markNav(); toast(p + T[k]); evIn(a); } });
    }
    const onK = (n: EventTarget, ent: (() => void) | 0, esc: (() => void) | 0): void =>
      on(n, "keydown", (e: KeyboardEvent) => {
        if (ent && e.key === "Enter" && !e.isComposing) { pd(e); ent(); }
        else if (esc && e.key === "Escape") { pd(e); esc(); }
      });
    on(D.dt, "toggle", () => (D.dt.dataset.u = "1"));
    onK(D.di, () => ansDlg(true), () => ansDlg(S.dlg?.type === "alert"));
    on(D.ui, "focus", () => D.ui.select());
    onK(D.ui, 0, () => { D.ui.value = S.pg.url || ""; focusSt(); });
    on(D.uf, "submit", (e: Event) => {
      pd(e); const u = !S.pa && D.ui.value.trim();
      if (u) { markNav(); S.pg = { ...S.pg, url: u }; evIn("navigate", { url: u }); focusSt(); }
    });
    onK(D.ti, () => sendTx(true), () => { setIme(false); focusSt(); });

    dropTimers = bindStageInputs({
      doc, win, root, embedded, nav, D, S, net, isDestroyed: () => destroyed, isActive: actv,
      getVp: vp, focusSt, clsP, sendUnpause: () => void sendPa(false), toast, getDict: () => T,
      evIn, kyIn, on, ck, pd, nowMs, setTimer: sTm, clearTimer: cTm,
      getUiFlags: () => ({ popOn, setOn, isSb, isCn, isCnCancel }),
      setPop, setSet, cancelConn: () => void cancelConn(),
    }).dropTimers;
  };

  const setQ = (v: string, silent?: number): void => {
    if (!QUALITY_KEYS.includes(v)) return;
    qMode = v as QualityMode; net.setMode(v); qApp = qEff(); S.fh = ""; S.cr = S.id = false; act = nowMs();
    tog(qBtns, "q", v); uSt(); if (!silent) toast(`✓ ${qLbl()}`); if (S.on && !isSb) askUrg(1);
  };
  const chgTab = (tid: string | null): void => {
    pollSeq++; dropIn(); S.aid = tid; S.id = false; S.dlg = null; S.ep++; rstF();
    setMeta(S.tabs.find((t) => t.targetId === tid)); syncBnr(); setSw(tid ? 1 : 0);
  };
  const swTab = (tid: string): void => {
    if (tid && tid !== S.aid) { chgTab(tid); uTabs(); uSt(); saveSwr(); evIn("switch_tab", { targetId: tid }, 1, tid, S.tep); }
  };
  const clTab = (tid: string): void => {
    if (!tid || closing.has(tid)) return;
    closing.add(tid); hadTabs = true;
    const tep = S.tep, o = applyOptimisticTabClose(S.tabs, S.aid, tid);
    S.tabs = o.tabs; S.th = ""; S.id = false;
    if (o.wasActive) chgTab(o.activeTargetId);
    if (!o.tabs.length) { S.nt = true; setSw(0); syncPh(); }
    uTabs(); uSt(); saveSwr(); toast(T.tcl); evIn("close_tab", { targetId: tid }, 1, tid, tep);
  };
  const mkTab = (tid: string): HTMLElement => {
    const x = h("b.x", `t=×;@l=${T.ct}`), node = h(".p", "tabindex=0;R=tab", ["s.tt"], x);
    node.dataset.id = tid;
    ck(node, (e: Event) => e.target !== x && swTab(tid));
    on(node, "auxclick", (e: MouseEvent) => e.button === 1 && (pd(e), clTab(tid)));
    on(node, "keydown", (e: KeyboardEvent) => (e.key === "Enter" || e.key === " ") && (pd(e), swTab(tid)));
    ck(x, (e: Event) => { sp(e); clTab(tid); });
    return node;
  };
  const uTabs = (): void => {
    if (!D.tb) return;
    const sig = String(S.aid) + S.tabs.map((t) => `|${t.targetId}:${t.title}:${t.url}`).join("");
    if (sig === tabSig) return;
    tabSig = sig;
    const live = new Set(S.tabs.map((t) => t.targetId));
    for (const [id, n] of tMap) if (!live.has(id)) { n.remove(); tMap.delete(id); }
    let cur = D.tb.firstChild as ChildNode | null;
    for (const t of S.tabs) {
      const id = t.targetId, a = id === S.aid, u = t.url || "";
      let node = tMap.get(id); if (!node) { node = mkTab(id); tMap.set(id, node); }
      tg(node, "on", a); sA(node, "s", a);
      if (node.title !== u) node.title = u; tx(node.firstChild as ChildNode, t.title || u || T.ut);
      if (cur !== node) D.tb.insertBefore(node, cur); cur = node.nextSibling;
    }
  };
  const uSt = (): void => {
    bumpFps(0);
    const rtt = net.ewmaRttMs || net.lastNetRttMs, pend = inB + qIn.length, dm = vp();
    const rm = S.cm === "remote", mode = rm ? T.sc : T.mc, idle = S.pa || S.id || S.nt, b = S.by;
    const kb = !b ? "0 KB" : b < 1024 ? `${b} B` : `${(b / 1024).toFixed(b < 10240 ? 1 : 0)} KB`;
    if (D.sd) D.sd.className = `rd ${S.pa || S.id ? "wn" : S.nt ? "id" : rttBand(rtt)}`;
    tx(D.qm, idle ? (S.pa ? T.pd : S.id ? T.id : T.nt0) : `${rtt ? `${rtt}ms` : "--ms"} · ${qName(qMode)}`);
    tx(D.qf, idle ? "" : ` · ${fpsVal}fps`); hd(D.qh, idle || !S.cr || S.fm !== "webp");
    hd(D.rm, !rm); if (rm) tx(D.rm, T.sb); if (D.rm) D.rm.title = T.sc; hd(D.mn, S.cm !== "personal");
    tx(D.sr, `${S.uc ? T.nc : kb}${pend ? T.qu.replace("{n}", String(pend)) : ""}`);
    tx(D.sv, `${dm[0]}×${dm[1]}`); tx(D.sp, qLbl() + (S.cr ? " · HD" : "")); tx(D.sm, mode); hd(D.lb, !(S.nv || isSw));
  };
  const recover = (m?: string): void => { S.aid = S.dlg = null; rstF(1); if (m) toast(m); askUrg(1); };
  const clrSt = (th = ""): void => { S.aid = S.dlg = null; S.tabs = []; S.th = th; };
  const clrNt = (th = ""): void => { clrSt(th); S.pg = {}; S.nv = false; setSw(0); sUrl(""); rstF(); syncBnr(); uTabs(); syncPh(); };
  const setDlg = (d: FramePayload | null | undefined, sy = 1): void => { if (d && "dialog" in d) { S.dlg = d.dialog || null; if (sy) syncBnr(); } };
  const onPoll = (d: FramePayload | undefined, totalMs: number, reqEpoch = S.ep): void => {
    if (!d || destroyed) return;
    const firstSync = !synced; if (totalMs > 0) synced = 1;
    if (d.connected === false) { setPf(d); isRec(d) ? recover(T.tsw) : goOff(eCode(d), d.error, d.portFile); return; }
    const wasPa = S.pa, oA = S.aid, oE = S.tep, hadBefore = S.tabs.length > 0;
    const paintIt = applyFramePayloadState(S, d, reqEpoch, totalMs);
    if (paintIt === null) { if (S.on && S.st && !S.pa && !isDisc) askUrg(0); return; }
    if (hadBefore || S.tabs.length > 0) hadTabs = true;
    setPf(d);
    const sw = d.popupSwitched || d.recovered;
    if (sw || S.aid !== oA || S.tep !== oE) dropTimers();
    if (totalMs > 0 && !d.screencastPausedIdle) {
      if (net.recordSample({ totalMs, serverMs: d.serverMs || 0, imageBytes: d.changed ? d.imageBytes || 0 : 0 }).tierChanged) qApp = qEff();
    }
    if (d.qualityApplied) qApp = d.qualityApplied;
    sView(); if (wasPa !== S.pa) { syncPauseUi(); if (S.pa) clrTm(1); }
    S.nt ? sUrl("") : d.page && sUrl(d.page.url || "");
    if (sw) { if (!cErr) setErr(); toast(d.popupSwitched ? T.tnt : T.tsc); }
    else if (d.errorCode || d.error || !cErr) setPErr(d);
    uTabs();
    if (S.nt || S.pa || S.dlg) { if (!S.nt) { setSw(0); S.nv = false; } syncPh(); }
    else if (paintIt) paint(d.imageDataUrl!);
    else { fitStage(); if (isSw && painted && S.fh) setSw(0); syncPh(); }
    uSt();
    if (firstSync || !d.unchanged || sw || wasPa !== S.pa || oA !== S.aid || Array.isArray(d.tabs)) saveSwr();
  };
  const pushIn = (ev: InputEventPayload, imm = 1, tid = S.aid, tep = S.tep): void => {
    const wasIdle = S.id; act = nowMs(); S.cr = false;
    if (ev.action !== "pause" && ev.action !== "disconnect") S.id = false;
    qIn.push([ev, tid, tep]);
    wasIdle && !S.id ? syncPauseUi() : uSt();
    if (inB) return;
    const ms = imm ? 0 : net.getTypeBatchMs();
    if (ms <= 0) { cTm(inT); inT = 0; void flIn(); }
    else if (!inT) inT = sTm(() => { inT = 0; void flIn(); }, ms);
  };
  const flIn = async (): Promise<void> => {
    if (destroyed || inB || !qIn.length || !canCall()) return;
    inB = 1;
    const isT = (a: string) => /_tab$/.test(a), [f0, bTid, bTep] = qIn[0], isTab = isT(f0.action);
    let k = 1;
    while (k < 256 && k < qIn.length && isT(qIn[k][0].action) === isTab && qIn[k][1] === bTid && qIn[k][2] === bTep) k++;
    const batch = coalesceInputEvents(qIn.splice(0, k).map((x) => x[0]));
    const closed = batch.filter((e) => e.action === "close_tab" && e.targetId).map((e) => e.targetId as string);
    const needEp = batch.some((e) => PAGE_ACTIONS.has(e.action)), ep = S.ep;
    const sendTid = isTab && batch.length === 1 && batch[0].targetId ? batch[0].targetId : (bTid ?? undefined);
    const wantFrame = !qIn.length && !batch.some((e) => e.action === "pause" || e.action === "disconnect");
    const t0 = pNow(); uSt();
    try {
      const d = await sendIn(batch, sendTid, needEp ? bTep : undefined, wantFrame ? {
        includeFrame: true, sinceSeq: S.seq, lastFrameHash: S.fh || undefined,
        knownTabsHash: S.th || undefined, ...qArgs(), ...ksgArgs(),
      } : undefined);
      if (destroyed) return;
      const totalMs = Math.round(pNow() - t0); synced = 1; lastFetchAt = nowMs();
      if (chkConn(d)) return;
      setPf(d);
      if (d?.staleTarget) {
        dropIn(); if (!cErr) setErr(); toast(T.ttc);
        if (d.activeTargetId !== undefined) S.aid = d.activeTargetId || null;
        syncTabList(d); setDlg(d); rstF(); if (!S.pa) askUrg(1); return;
      }
      if (wantFrame && d && !d.screencastPausedIdle) {
        if (net.recordSample({ totalMs, serverMs: d.serverMs || 0, imageBytes: d.changed ? d.imageBytes || 0 : 0 }).tierChanged) qApp = qEff();
      }
      if (d?.qualityApplied) qApp = d.qualityApplied;
      if (d?.recovered) { if (!cErr) setErr(); toast(T.tsc); }
      else if (d?.errorCode || (d?.error && !isTargetErrorText(d.error))) setPErr(d);
      if (syncPe(d)) syncPauseUi();
      let paintedPiggy = false;
      if (ep === S.ep) {
        setDlg(d);
        if ((S.nt = isNoTabsPayload(d))) clrNt(d?.tabsHash || "");
        else {
          if (d?.activeTargetId && d.activeTargetId !== S.aid) { S.aid = d.activeTargetId; rstF(); }
          syncTabList(d);
          const paintIt = typeof d?.changed === "boolean" ? applyFramePayloadState(S, d, ep, totalMs) : false;
          if (!S.nt && d?.page) sUrl(d.page.url || "");
          if (!S.pa && !S.dlg && paintIt) { paint(d!.imageDataUrl!); paintedPiggy = true; }
          else if (S.pa || S.dlg) syncPh();
        }
      }
      if (!S.nt && !S.pa) {
        if (paintedPiggy) pB ? (urg |= 1) : sched(net.ewmaRttMs >= 180 ? 60 : 30, 0);
        else askUrg(0);
      }
    } catch (err) { if (!destroyed) isTE(err) ? recover() : setBErr(err); }
    finally {
      for (const id of closed) closing.delete(id);
      inB = 0; if (!destroyed) { uSt(); if (qIn.length) void flIn(); }
    }
  };
  const sched = (ms: number, f = 0): void => {
    clrTm(1);
    if (!destroyed && ((!hid() && actv()) || f) && ms >= 0 && S.on && !isSb && !isDisc && (!S.pa || f)) {
      pT = sTm(() => { pT = 0; void poll(f); }, ms);
    }
  };
  const askUrg = (f = 0): void => {
    if (!destroyed && S.on && !isSb && !isDisc && (!S.pa || f) && (actv() || f)) {
      if (pB) urg |= f ? 2 : 1; else sched(20, f);
    }
  };
  const timing = (idleMs: number, inputBusy = 0) => net.computePollTiming({
    idleMs, inputBusy: !!inputBusy, screencastIdle: S.id, hidden: hid(), errCount: pErr, settled: S.cr,
  });
  const nextMs = (idleMs: number, busy = 0): number =>
    !hid() && S.nt ? Math.max(1200, Math.min(15000, Math.round((net.ewmaRttMs || 400) * 3))) : timing(idleMs, busy).nextDelayMs;
  const reqFrame = (f: number, w: number, keep = 1): Promise<FramePayload | undefined> =>
    rpcSc.call("frame", {
      targetId: S.aid || undefined, sinceSeq: !f && keep ? S.seq : 0,
      lastFrameHash: S.fh || undefined, knownTabsHash: S.th || undefined, ...qArgs(), ...ksgArgs(),
      waitMs: f || !net.canLongPoll() || inB || qIn.length ? 0 : w, forceRefresh: !!f,
    });
  const poll = async (f = 0): Promise<void> => {
    if (destroyed || pB || isDisc || isSb || !canCall() || (!f && (S.pa || !actv()))) {
      if (f && pB && !isDisc && !isSb) urg |= 2;
      return;
    }
    pB = 1; const ep = S.ep, seq = ++pollSeq, t0 = pNow();
    try {
      const waitMs = hid() ? 0 : S.nt ? (net.canLongPoll() ? 1000 : 0) : timing(nowMs() - act, inB || qIn.length).waitMs;
      const d = await reqFrame(f, waitMs);
      if (destroyed || seq !== pollSeq) return;
      lastFetchAt = nowMs(); pErr = d?.error && !d?.recovered ? bumpErr(pErr) : 0;
      onPoll(d, Math.round(pNow() - t0), ep);
    } catch (err) {
      if (destroyed || seq !== pollSeq) return;
      pErr = bumpErr(pErr);
      if (isTE(err)) { S.aid = null; rstF(1); urg |= 2; } else setBErr(err);
    } finally {
      pB = 0;
      if (!destroyed && S.on && !isSb && !isDisc) {
        if (S.pa) clrTm(1);
        else if (urg) { sched(20, urg & 2); urg = 0; }
        else if (S.st) sched(nextMs(nowMs() - act, inB || qIn.length), 0);
      }
    }
  };
  const cancelConn = async (): Promise<void> => {
    if (destroyed || isCnCancel || !(isCn === "personal" || isCn === "launch") || !canCall()) return;
    const gen = ++connGen; isCnCancel = 1; setErr(); uOff();
    let d: FramePayload | undefined, failed: unknown = null;
    try {
      const res = await rpcSc.cancelBypass({ mode: "revoke" });
      if (res && !res.superseded) d = res.structuredContent;
      if (!res || res.ok === false || res.isError || d?.ok === false || d?.unconfirmed) {
        failed = d?.error || res?.text || true;
      }
    } catch (e) { failed = e; }
    if (destroyed || gen !== connGen) return;
    isCn = isCnCancel = 0;
    if (failed) {
      const code = d ? eCode(d, "ed") : failed === true ? "ed" : mapBridgeErrorKey(eRaw(failed));
      goOff(code, failed === true ? d?.error : failed, d?.portFile);
      return;
    }
    goOff(null, null, d?.portFile); toast(T.tca);
  };
  const conn = async (mode = "personal", f = 0): Promise<void> => {
    if (destroyed || isCn || !canCall()) return;
    const gen = ++connGen; lastMode = mode; isCn = mode; isCnCancel = 0; pollSeq++; setErr(); clrTm(0);
    if (!S.on) uOff();
    const ep = S.ep, t0 = pNow(), rem = mode === "launch";
    try {
      const c = await rpcSc.call(rem ? "launch" : "connect", !rem && mode !== "auto" ? { ...qArgs(), mode } : qArgs());
      if (destroyed || gen !== connGen) return;
      if (c?.cancelled || c?.errorCode === "connect_cancelled") { isCn = isCnCancel = 0; goOff(null, null, c?.portFile); return; }
      if (!c?.connected) { isCn = isCnCancel = 0; goOff(eCode(c, "e_not_detected"), c?.error, c?.portFile); return; }
      act = nowMs(); S.on = S.st = true; S.pa = S.id = isSb = false; S.pe = +(c.pauseEpoch ?? 0) || 0;
      setPf(c); if (c.activeTargetId) S.aid = c.activeTargetId; syncTabList(c);
      S.dlg = c.dialog || null; S.nt = isNoTabsPayload(c);
      if (S.nt) { isCn = isCnCancel = 0; sView(); saveSwr(); liveSched(); return; }
      const d = await reqFrame(f || 1, 0, 0);
      if (destroyed || gen !== connGen) return;
      isCn = isCnCancel = 0; lastFetchAt = nowMs(); pErr = offErr = 0;
      onPoll(d, Math.round(pNow() - t0), ep); liveSched();
    } catch (err) {
      if (destroyed || gen !== connGen) return;
      isCn = isCnCancel = 0;
      if (S.on && isTE(err)) recover();
      else if (S.on) { sView(); setBErr(err); liveSched(); }
      else goOff(mapBridgeErrorKey(eRaw(err)), eRaw(err));
    }
  };
  const forceNow = (): void => {
    if (destroyed || !ready || !actv()) return;
    const t = nowMs();
    if (t - lastForceAt < 250) {
      if (!hid()) {
        if (S.on && !isSb) { if (!S.pa && !pB && !pT) liveSched(); }
        else if (!isCn && !isDisc && !oB && !oT) schedOffP();
      }
      return;
    }
    lastForceAt = t; pErr = offErr = 0;
    if (S.on && !isSb) {
      if (!S.pa) { act = t; if (S.id) { S.id = false; syncPauseUi(); } clrTm(1); void poll(1); }
    } else if (!isCn && !isDisc) { clrTm(0); if (oB) offUrg = 1; else void probeOff(); }
  };
  const onHide = (): void => { if (ready) { clr2(); urg = offUrg = 0; } };
  const bootPoll = (): void => {
    started = 1; lastForceAt = nowMs();
    if (isSb) schedOffP(); else if (S.on && !S.pa) host.freshBoot ? liveSched() : void poll(0);
  };

  const applyToolResult = (d: FramePayload | undefined, fromSeed = false): void => {
    if (!d || destroyed) return;
    if (fromSeed) {
      S.on = !!d.connected; S.cm = d.connectionMode || S.cm; S.nt = !!(d.connected && isNoTabsPayload(d));
      if (d.activeTargetId !== undefined) S.aid = d.activeTargetId || null;
      setPf(d); syncPe(d, true); syncTabList(d); setDlg(d, 0);
      isSb = !!(d.connected && (d.standby === true || d.mode === "standby" || (d.paused === true && d.standby !== false)));
      sView(); uTabs(); uSt();
      if (S.on && !isSb && !S.pa && !S.nt && d.changed && isSafeImageUrl(d.imageDataUrl)) paint(d.imageDataUrl);
      return;
    }
    const sig = [
      !!d.connected, !!d.paused, !!d.standby, numVal(d.pauseEpoch), !!d.portFile?.valid,
      numVal(d.portFile?.port), d.activeTargetId, d.tabsHash, d.errorCode, d.error,
    ].join("|");
    if (sig === tSig && !d.changed) { if (d.connected && !started && ready) bootPoll(); return; }
    const sbM = d.mode === "standby"; tSig = sig; pollSeq++;
    const wasLive = S.on && !isSb; setPf(d); syncPe(d, !synced || !!d.standby || sbM);
    if (d.activeTargetId && !synced) S.aid = d.activeTargetId;
    syncTabList(d); setDlg(d, 0);
    if (d.connected) {
      if (isCn) { connGen++; isCn = isCnCancel = 0; }
      S.on = true; S.nt = isNoTabsPayload(d); act = lastFetchAt = nowMs();
      isSb = d.standby === true || sbM || (S.pa && (!wasLive || !painted) && d.standby !== false);
      if (d.errorCode || d.error) setPErr(d);
      sView(); uTabs(); uSt(); saveSwr();
      const sameTgt = d.activeTargetId ? d.activeTargetId === S.aid : !S.aid;
      if (d.changed && sameTgt && isSafeImageUrl(d.imageDataUrl) && !S.nt && !isSb && !S.pa) paint(d.imageDataUrl);
      if (ready && actv()) isSb ? schedOffP() : !S.pa && void poll(0);
      return;
    }
    if (!isCn) goOff(eCode(d), d.error, d.portFile);
  };

  mountDom();
  sView();
  if (S.on) {
    if (+(boot.rttMs ?? 0) > 0) net.seedRtt(+(boot.rttMs ?? 0));
    sUrl(S.nt ? "" : S.pg.url || ""); uTabs(); uSt();
    if (!S.nt && !isSb && !host.useSwr && boot.changed && isSafeImageUrl(boot.imageDataUrl)) paint(boot.imageDataUrl);
  }

  return {
    setConnectionState({ ready: r, canCallTools: c }): void {
      ready = r ? 1 : 0; canTools = c ? 1 : 0;
      if (r && !c) setErr("b_notools");
      if (!r || !c) { connGen++; isCn = isCnCancel = 0; pollSeq++; clr2(); rpcSc.clear(); }
      uOff(); syncPauseUi();
    },
    applyToolResult,
    setLang(lg: PanelLang): void { if (lg !== curLg) { curLg = lg; applyLangUi(); } },
    setTheme(pref: ThemePreference): void { thP = pref; syncCfgUi(); },
    syncHostLocale(loc: string | null | undefined): void { hostLoc = loc ?? null; chkLg(hostLoc); },
    persistHostTheme(ht: "light" | "dark"): void {
      oht = ht;
      if (canCall() && !thIn && ht !== lht) {
        thIn = 1;
        void saveCfg({ lastHostTheme: ht }, 1).then((ok) => {
          thIn = 0; if (!destroyed && ok && (lht = ht) !== oht) this.persistHostTheme(oht);
        });
      }
    },
    setChildError(msg: string | null): void {
      if (msg) setErr(null, msg, 1); else if (errRaw && !errCode) setErr();
    },
    forceNow, onHide,
    hasLivePoller: () => !destroyed && S.on && !isSb && !S.pa && (!!pT || !!pB),
    bootPoll,
    getLastFetchAt: () => lastFetchAt,
    getEwmaRttMs: () => net.ewmaRttMs || 0,
    destroy(): void {
      if (destroyed) return;
      destroyed = true; clr2(); cTm(inT); cTm(tT); cTm(saveT); dropTimers(); rpcSc.clear();
      pGen++; pollSeq++;
      for (const fn of cleanups) fn();
      cleanups.length = 0;
      if (embedded) root.replaceChildren?.();
    },
  };
}
