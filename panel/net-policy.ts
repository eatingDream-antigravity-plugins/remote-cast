// Client-side adaptive bandwidth (EWMA + asymmetric hysteresis), input coalescing, locale & epoch helpers.
export type QualityTier = "ultra" | "low" | "medium" | "high";
export type QualityMode = "auto" | QualityTier;
export type PanelLang = "en" | "zh-CN";
export type RttBand = "ok" | "wn" | "er";
export type NetworkGrade = "good" | "mid" | "weak";
export type BridgeErrorKey = "b_closed" | "b_timeout" | "b_init" | "b_notools" | "b_busy" | "b_generic";

export interface TabInfo {
  targetId: string;
  title?: string;
  url?: string;
  [k: string]: unknown;
}

export interface DialogInfo {
  type?: string;
  targetId?: string;
  message?: string;
  url?: string;
  defaultPrompt?: string;
  [k: string]: unknown;
}

export interface PageInfo {
  title?: string;
  url?: string;
  viewportWidth?: number;
  viewportHeight?: number;
  [k: string]: unknown;
}

export interface PortFileInfo {
  valid?: boolean;
  fallback?: boolean;
  port?: number;
  [k: string]: unknown;
}

export interface FramePayload {
  connected?: boolean;
  activeTargetId?: string | null;
  recovered?: boolean;
  popupSwitched?: boolean;
  tabs?: TabInfo[];
  tabsHash?: string;
  noTabs?: boolean;
  epoch?: number;
  connectionMode?: string;
  paused?: boolean;
  standby?: boolean;
  mode?: string;
  pauseEpoch?: number;
  screencastPausedIdle?: boolean;
  dialog?: DialogInfo | null;
  page?: PageInfo;
  crisp?: boolean;
  format?: string;
  changed?: boolean;
  unchanged?: boolean;
  imageDataUrl?: string;
  seq?: number;
  frameHash?: string;
  imageBytes?: number;
  serverMs?: number;
  qualityApplied?: string;
  portFile?: PortFileInfo;
  error?: string;
  errorCode?: string;
  recoverable?: boolean;
  staleTarget?: boolean;
  ok?: boolean;
  cancelled?: boolean;
  unconfirmed?: boolean;
  settings?: Record<string, unknown>;
  settingsGen?: number;
  settingsPath?: string;
  settingsError?: string;
  rttMs?: number;
  bootTs?: number;
  [k: string]: unknown;
}

export interface PanelState {
  on: boolean;
  cm: string;
  cr: boolean;
  fm: string;
  tabs: TabInfo[];
  th: string;
  aid: string | null;
  ep: number;
  tep: number;
  pe: number;
  pg: PageInfo;
  seq: number;
  fh: string;
  by: number;
  uc: boolean;
  nv: boolean;
  st: boolean;
  pa: boolean;
  id: boolean;
  dlg: DialogInfo | null;
  nt: boolean;
}

export interface InputEventPayload {
  action: string;
  targetId?: string;
  targetEpoch?: number;
  x?: number;
  y?: number;
  button?: string;
  buttons?: number;
  clickCount?: number;
  modifiers?: number;
  text?: string;
  pressEnter?: boolean;
  deltaX?: number;
  deltaY?: number;
  key?: string;
  repeat?: number;
  accept?: boolean;
  promptText?: string;
  url?: string;
  [k: string]: unknown;
}

export interface SampleInput {
  totalMs: number;
  serverMs?: number;
  imageBytes?: number;
  now?: number;
}

export interface SampleResult {
  netRttMs: number;
  ewmaRttMs: number;
  effectiveTier: QualityTier;
  tierChanged: boolean;
}

export interface PollTimingInput {
  idleMs?: number;
  inputBusy?: boolean;
  screencastIdle?: boolean;
  hidden?: boolean;
  errCount?: number;
  settled?: boolean;
}

export interface PollTimingResult {
  waitMs: number;
  nextDelayMs: number;
}

export interface ObserverEventTargetLike {
  addEventListener?(ev: string, fn: (...args: any[]) => void, op?: AddEventListenerOptions | boolean): void;
  removeEventListener?(ev: string, fn: (...args: any[]) => void, op?: EventListenerOptions | boolean): void;
}

export interface ObserverRootElementLike extends ObserverEventTargetLike {
  clientWidth?: number;
  clientHeight?: number;
}

export interface ObserverDocLike extends ObserverEventTargetLike {
  documentElement?: ObserverRootElementLike | null;
  visibilityState?: string;
}

export interface ObserverBridgeAppLike {
  onhostcontextchanged?: ((delta: any, merged: any) => unknown) | null;
}

export interface RevealObserversOptions {
  rootDoc?: ObserverDocLike | null;
  rootWin?: ObserverEventTargetLike | null;
  bridgeApp?: ObserverBridgeAppLike | null;
  onReveal?: () => void;
  onHide?: () => void;
  getLastFetchAt?: () => number;
  clock?: () => number;
  staleMs?: number;
  throttleMs?: number;
  ResizeObs?:
    | (new (
        cb: (entries: ReadonlyArray<{ contentRect?: { width: number; height: number } }>) => void
      ) => { observe(el: unknown): void; disconnect?(): void })
    | null;
  IntersectionObs?:
    | (new (
        cb: (entries: ReadonlyArray<{ isIntersecting?: boolean }>) => void,
        opts?: { threshold?: number }
      ) => { observe(el: unknown): void; disconnect?(): void })
    | null;
}

const TIERS: readonly QualityTier[] = ["ultra", "low", "medium", "high"];
const { max: mx, min: mn, round: rd, abs: ab } = Math;
const isA = Array.isArray;
const nFin = Number.isFinite;
const clamp = (v: number, lo: number, hi: number): number => mx(lo, mn(hi, v));
const eb = (c: number): number => (c > 0 ? mn(4, 1 << mn(c, 2)) : 1);
const tierVal = (r: number, u: number, l: number, m: number, h: number): number =>
  r >= 750 ? u : r >= 350 ? l : r >= 140 ? m : h;
const tierIdx = (t: QualityTier): number => TIERS.indexOf(t);

export const REP: Set<string> = new Set(
  "Backspace Delete ArrowUp ArrowDown ArrowLeft ArrowRight PageUp PageDown Tab".split(" ")
);

export const isTargetErrorText = (m: unknown): boolean =>
  /no target with given id|target closed|session with given id not found|inspected target navigated or closed|target.*destroyed/i.test(
    String(m || "")
  );

export const isBusyErrorText = (m: unknown): boolean =>
  /too many concurrent|server busy|relay busy/i.test(String(m || ""));

export const rttBand = (ms: unknown): RttBand => {
  const n = +(ms as number);
  return !nFin(n) || n <= 0 ? "ok" : n >= 200 ? "er" : n >= 80 ? "wn" : "ok";
};

export const parsePanelLocaleTag = (raw: unknown): PanelLang | null => {
  const s = String(raw || "").trim().toLowerCase().replace(/_/g, "-");
  if (!s || /^(c|posix|utf-8|auto)$/.test(s)) return null;
  return /^zh($|-)|-(hans|hant)/.test(s) ? "zh-CN" : "en";
};

export const resolvePanelLang = ({
  saved = "",
  hostLocale = "",
  navLang = "",
  bootLocale = "",
}: {
  saved?: string;
  hostLocale?: string;
  navLang?: string;
  bootLocale?: string;
} = {}): PanelLang =>
  [saved, hostLocale, navLang, bootLocale].map(parsePanelLocaleTag).find(Boolean) || "en";

export const mapBridgeErrorKey = (raw: unknown): BridgeErrorKey => {
  const s = String(raw || "").trim();
  if (/^closed$|\bnot connected\b/i.test(s)) return "b_closed";
  if (/^timeout\b/i.test(s)) return "b_timeout";
  if (/bad init|bad protocol|unsupported protocol|parent unavailable/i.test(s)) return "b_init";
  if (/no servertools|no tool access|servertools/i.test(s)) return "b_notools";
  if (isBusyErrorText(s)) return "b_busy";
  return "b_generic";
};

export class AdaptiveBandwidthController {
  mode: QualityMode | string;
  effectiveTier: QualityTier;
  ewmaRttMs: number;
  lastNetRttMs: number;
  bgPollIntervalSec: number;
  wheelCoalesceMs: number;
  private _c = false;
  private _f = 0;
  private _s = 0;
  private _u = 0;
  private _b = 0;

  constructor(m: QualityMode | string = "auto") {
    this.mode = m;
    this.effectiveTier = (m === "auto" ? "low" : m) as QualityTier;
    this.ewmaRttMs = 0;
    this.lastNetRttMs = 0;
    this.bgPollIntervalSec = 0;
    this.wheelCoalesceMs = 75;
  }

  seedRtt(rttMs: number): void {
    const r = rd(+rttMs || 0);
    if (r <= 0) return;
    this.lastNetRttMs = this.ewmaRttMs = this._b = r;
    this._c = true;
    if (this.mode === "auto") this.effectiveTier = this._t(r, 0, r);
  }

  canLongPoll(): boolean {
    return this._c && this.ewmaRttMs > 0 && this.ewmaRttMs <= 100;
  }

  setMode(m: string): void {
    this.mode = m === "auto" || TIERS.includes(m as QualityTier) ? m : "auto";
    this._f = this._s = 0;
    this.effectiveTier =
      this.mode !== "auto"
        ? (this.mode as QualityTier)
        : this._c
          ? this._t(this.ewmaRttMs, 0, 0)
          : "low";
  }

  getEffectiveQuality(): QualityTier {
    return (this.mode === "auto" ? this.effectiveTier : this.mode) as QualityTier;
  }

  _t(r: number, b: number, n: number): QualityTier {
    if (r >= 750 || (b >= 14000 && n >= 850)) return "ultra";
    if (r >= 350 || (b >= 14000 && n >= 420)) return "low";
    return r >= 140 ? "medium" : "high";
  }

  recordSample({
    totalMs: tm,
    serverMs: sm = 0,
    imageBytes: ib = 0,
    now: nw = Date.now(),
  }: SampleInput): SampleResult {
    const rawNet = mx(1, rd((+tm || 0) - mx(0, +sm || 0)));
    let net = rawNet;
    if (ib <= 0) {
      this._b = this._b > 0 ? rd(this._b * 0.6 + rawNet * 0.4) : rawNet;
    } else if (this._b > 0 && rawNet > this._b) {
      net = rawNet - mn(rawNet - this._b, rd(ib / 100));
    } else if (this._b <= 0 && ib > 24000) {
      net = mx(1, rawNet - mn(rd(rawNet * 0.6), rd((ib - 24000) / 120)));
    }
    const r = !this._c || this.ewmaRttMs <= 0 ? net : rd(this.ewmaRttMs * 0.75 + net * 0.25);
    const prev = this.effectiveTier;
    this.lastNetRttMs = net;
    this.ewmaRttMs = r;
    if (this.mode === "auto") {
      const want = this._t(r, ib, rawNet);
      if (!this._c) {
        this._c = true;
        this.effectiveTier = want;
        this._f = this._s = 0;
        this._u = nw;
      } else {
        const ci = tierIdx(prev);
        const di = tierIdx(want);
        const ri = tierIdx(this._t(net, ib, rawNet));
        const up = prev === "ultra" ? 520 : prev === "low" ? 240 : 100;
        if (di < ci && ri < ci) {
          this._f = 0;
          if (++this._s >= 2) {
            this.effectiveTier = TIERS[mx(di, ri)];
            this._s = 0;
          }
        } else if (di > ci && ri > ci && r < up && net < up) {
          this._s = 0;
          if (++this._f >= 3 && nw - this._u >= 4000) {
            this.effectiveTier = TIERS[ci + 1];
            this._f = 0;
            this._u = nw;
          }
        } else {
          this._f = this._s = 0;
        }
      }
    } else {
      this._c = true;
    }
    const effectiveTier = this.getEffectiveQuality();
    return { netRttMs: net, ewmaRttMs: r, effectiveTier, tierChanged: prev !== effectiveTier };
  }

  getNetworkGrade(): NetworkGrade {
    const r = this.ewmaRttMs;
    return !this._c || r < 140 ? "good" : r >= 350 ? "weak" : "mid";
  }

  private _bg(h: boolean, m: number, fb: number): number {
    const r = this.ewmaRttMs;
    const bg = this.bgPollIntervalSec;
    const d = h && bg === -1 ? -1 : h && bg > 0 ? mn(3e5, bg * 1e3 * m) : mn(3e4, fb * m);
    return d < 0 ? d : mx(d, mn(15e3, rd(r * 3)));
  }

  computePollTiming({
    idleMs: im = 0,
    inputBusy: ib = false,
    screencastIdle: si = false,
    hidden: h = false,
    errCount: ec = 0,
    settled: st = false,
  }: PollTimingInput = {}): PollTimingResult {
    const r = this.ewmaRttMs;
    const m = eb(ec);
    const canWait = this.canLongPoll() && !ib;
    const p = (waitMs: number, nextDelayMs: number): PollTimingResult => ({
      waitMs: canWait ? waitMs : 0,
      nextDelayMs,
    });
    const t3 = (a: number, b: number, c: number): number => (r > 700 ? a : r > 350 ? b : c);
    const fl = (b: number): number => mx(b, mn(15e3, rd(r * 3)));
    if (h) return p(0, this._bg(h, m, tierVal(r, 12e3, 8e3, 4e3, 2e3)));
    if (si && !ib) return p(0, fl(mn(2e4, 4e3 * m)));
    if (ib) return p(140, r >= 180 ? (r > 700 ? 35 : 12) : clamp(rd(r * 0.3), 35, 75));
    if (ec > 0) return p(0, fl(mn(16e3, (im < 4e3 ? 1e3 : im < 15e3 ? 1500 : 2e3) * m)));
    if (im >= 3e4) return p(1400, fl(t3(2400, 1600, 1100)));
    if (st && im >= 1e3) {
      return p(1400, im < 15e3 ? (r >= 180 ? clamp(420 - r, 110, 240) : 180) : t3(650, 420, 260));
    }
    if (im < 4e3) return p(180, r >= 180 ? (r > 700 ? 40 : 12) : 45);
    if (im < 15e3) return p(450, r >= 180 ? (r > 700 ? 75 : clamp(312 - r, 12, 140)) : 140);
    return p(900, t3(650, 420, 260));
  }

  computeOfflinePollDelay({
    hidden: h = false,
    errCount: ec = 0,
  }: { hidden?: boolean; errCount?: number } = {}): number {
    return this._bg(
      h,
      eb(ec),
      tierVal(this.ewmaRttMs, h ? 1e4 : 8e3, h ? 7500 : 6e3, h ? 5e3 : 4500, 3e3)
    );
  }

  getWheelCoalesceMs(): number {
    return clamp(+this.wheelCoalesceMs || 75, 20, 500);
  }

  getTypeBatchMs(): number {
    return this.ewmaRttMs > 350 ? 60 : this.ewmaRttMs > 180 ? 30 : 0;
  }
}

export const coalesceInputEvents = (
  raw: readonly InputEventPayload[] | null | undefined
): InputEventPayload[] => {
  const out: InputEventPayload[] = [];
  const seen = new Set<string>();
  const sameTarget = (a: InputEventPayload, b: InputEventPayload): boolean =>
    (a.targetId || "") === (b.targetId || "") && (a.targetEpoch || 0) === (b.targetEpoch || 0);

  for (const e of raw || []) {
    const a = e?.action;
    if (!a) continue;
    const p = out[out.length - 1];
    if (a === "close_tab") {
      const id = e.targetId;
      const k = `${id || ""}:${e.targetEpoch || 0}`;
      if (id && seen.has(k)) continue;
      if (id) seen.add(k);
      out.push({ ...e });
      continue;
    }
    if (p?.action === "switch_tab" && a === "switch_tab") {
      p.targetId = e.targetId;
      continue;
    }
    const pa = p && p.action === a && sameTarget(p, e) ? a : "";
    if (pa === "mousemove" && (p.buttons || 0) === (e.buttons || 0)) {
      p.x = e.x;
      p.y = e.y;
      if (e.modifiers !== undefined) p.modifiers = e.modifiers;
      else delete p.modifiers;
      continue;
    }
    if (pa === "type" && !p.pressEnter && !e.pressEnter) {
      p.text = (p.text || "") + (e.text || "");
      continue;
    }
    if (pa === "scroll") {
      p.deltaX = clamp((p.deltaX || 0) + (e.deltaX || 0), -1600, 1600);
      p.deltaY = clamp((p.deltaY || 0) + (e.deltaY || 0), -1600, 1600);
      p.x = e.x;
      p.y = e.y;
      continue;
    }
    if (
      pa === "key" &&
      p.key === e.key &&
      (p.modifiers || 0) === (e.modifiers || 0) &&
      e.key &&
      REP.has(e.key)
    ) {
      const n = +(p.repeat ?? 1) + +(e.repeat ?? 1);
      if (n <= 20) {
        p.repeat = n;
        continue;
      }
    }
    out.push({ ...e });
  }
  return out;
};

export const shouldApplyFrameResponse = ({
  reqEpoch: re,
  currentEpoch: ce,
  currentTargetId: ct,
  payload: d,
}: {
  reqEpoch: number;
  currentEpoch: number;
  currentTargetId: string | null;
  payload: FramePayload | null | undefined;
}): { apply: boolean; reason: "empty" | "stale_epoch" | "stale_target" | "ok" } => {
  if (!d || typeof d !== "object") return { apply: false, reason: "empty" };
  if (re !== ce) return { apply: false, reason: "stale_epoch" };
  const targetGone = isA(d.tabs) && !d.tabs.some((t) => t.targetId === ct);
  if (d.activeTargetId && ct && d.activeTargetId !== ct && !d.recovered && !d.popupSwitched && !targetGone) {
    return { apply: false, reason: "stale_target" };
  }
  return { apply: true, reason: "ok" };
};

export const applyOptimisticTabClose = (
  tabs: readonly TabInfo[] | null | undefined,
  aid: string | null,
  cid: string
): { tabs: TabInfo[]; activeTargetId: string | null; wasActive: boolean } => {
  const ls = isA(tabs) ? tabs : [];
  const i = ls.findIndex((t) => t.targetId === cid);
  const nt = ls.filter((t) => t.targetId !== cid);
  const wa = aid === cid;
  const fallback = nt[i >= 0 ? mn(i, nt.length - 1) : 0]?.targetId ?? null;
  const activeTargetId = wa || !nt.some((t) => t.targetId === aid) ? fallback : aid;
  return { tabs: nt, activeTargetId, wasActive: wa };
};

export const isNoTabsPayload = (d: FramePayload | null | undefined): boolean =>
  !!(d?.noTabs || (isA(d?.tabs) && !d.tabs.length && !d?.activeTargetId));

export const isSafeImageUrl = (u: unknown): u is string =>
  typeof u === "string" && /^data:image\/(?:jpeg|webp|png);base64,/i.test(u);

export const applyFramePayloadState = (
  S: PanelState,
  d: FramePayload | null | undefined,
  reqEpoch = S.ep,
  totalMs = 0
): boolean | null => {
  if (!d || !shouldApplyFrameResponse({ reqEpoch, currentEpoch: S.ep, currentTargetId: S.aid, payload: d }).apply) {
    return null;
  }
  S.on = true;
  const srvEp = +(d.epoch as number);
  if (nFin(srvEp) && srvEp > 0) S.tep = srvEp;
  if (d.connectionMode) S.cm = d.connectionMode;
  if (typeof d.paused === "boolean") {
    const pe = +(d.pauseEpoch as number);
    const ok = nFin(pe);
    const cur = +S.pe || 0;
    if (ok ? pe > cur || (!totalMs && pe >= cur) : !totalMs) {
      if (ok) S.pe = pe;
      S.st = !(S.pa = d.paused);
    }
  }
  S.id = !S.pa && !!d.screencastPausedIdle;
  S.dlg = d.dialog || null;
  S.nv = false;
  const nt = (S.nt = isNoTabsPayload(d));
  const rst = () => {
    S.seq = 0;
    S.fh = "";
    S.cr = false;
  };
  if (nt) {
    S.aid = S.dlg = null;
    S.tabs = [];
    S.pg = {};
    rst();
  } else {
    if (isA(d.tabs)) S.tabs = d.tabs;
    if (d.activeTargetId) S.aid = d.activeTargetId;
    if (d.page) S.pg = d.page;
  }
  if (d.popupSwitched) rst();
  if (d.tabsHash) S.th = d.tabsHash;
  if (typeof d.crisp === "boolean") S.cr = d.crisp;
  if (d.format) S.fm = d.format;
  const sp = !nt && !!d.changed && isSafeImageUrl(d.imageDataUrl);
  if (sp) {
    S.seq = d.seq || S.seq + 1;
    S.fh = d.frameHash || S.fh;
    S.by = d.imageBytes || S.by;
    S.uc = false;
  } else {
    S.uc = !!(d.unchanged || !d.changed);
    if (d.seq) S.seq = mx(S.seq, d.seq);
    if (d.frameHash) S.fh = d.frameHash;
  }
  return sp;
};

export const resolveStageAspect = (vw: number, vh: number, iw: number, ih: number): number => {
  const va = +vw > 0 && +vh > 0 ? vw / vh : 0;
  const ia = +iw > 0 && +ih > 0 ? iw / ih : 0;
  const a = va ? (ia && ab(ia - va) / va > 0.04 ? ia : va) : ia;
  return a > 0 ? +a.toFixed(4) : 0;
};

export const setupRevealObservers = (o: RevealObserversOptions = {}): (() => void) => {
  const g = globalThis as any;
  const dc = o.rootDoc ?? g.document;
  const wn = o.rootWin ?? g.window;
  const ap = o.bridgeApp;
  const rt = dc?.documentElement;
  const getLF = o.getLastFetchAt || (() => 0);
  const nw = o.clock || Date.now;
  const sm = o.staleMs ?? 900;
  const tm = o.throttleMs ?? 250;
  const RO = o.ResizeObs ?? g.ResizeObserver;
  const IO = o.IntersectionObs ?? g.IntersectionObserver;
  const offs: Array<() => void> = [];
  let lt = -1e15;

  const trig = (): boolean => {
    const t = nw();
    if (t - lt < tm) return false;
    lt = t;
    o.onReveal?.();
    return true;
  };
  const add = (
    tg: any,
    ev: string,
    fn: (...args: any[]) => void,
    op?: AddEventListenerOptions | boolean
  ): void => {
    if (tg?.addEventListener) {
      tg.addEventListener(ev, fn, op);
      offs.push(() => tg.removeEventListener?.(ev, fn, op));
    }
  };
  const obs = (ob: { observe(el: unknown): void; disconnect?(): void }): void => {
    ob.observe(rt);
    offs.push(() => ob.disconnect?.());
  };

  if (RO && rt) {
    const pos = (r?: { width: number; height: number }) =>
      (r ? r.width : rt.clientWidth || 0) > 0 && (r ? r.height : rt.clientHeight || 0) > 0;
    let wc = !pos();
    obs(new RO((es: any[]) => {
      const v = pos(es?.[0]?.contentRect);
      if (wc && v) trig();
      wc = !v;
    }));
  }
  if (IO && rt) {
    let wv = false;
    obs(
      new IO(
        (es: any[]) => {
          for (const e of es || []) {
            const v = !!e?.isIntersecting;
            if (!wv && v) trig();
            wv = v;
          }
        },
        { threshold: 0 }
      )
    );
  }
  add(dc, "visibilitychange", () => {
    const v = dc?.visibilityState;
    const h = (dc as any)?.hidden;
    if (v === "hidden" || h === true) o.onHide?.();
    else if (v === "visible" || h === false) trig();
  });
  add(wn, "focus", trig);
  add(wn, "pageshow", trig);
  add(rt, "pointerenter", () => nw() - getLF() > sm && trig(), { passive: true });
  if (ap) {
    const pv = ap.onhostcontextchanged || null;
    ap.onhostcontextchanged = (c, m) => {
      pv?.(c, m);
      if (c?.containerDimensions || c?.displayMode) trig();
    };
    offs.push(() => (ap.onhostcontextchanged = pv));
  }
  return () => {
    while (offs.length) {
      try {
        offs.pop()?.();
      } catch {}
    }
  };
};
