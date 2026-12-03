// Pointer, drag, wheel, IME, clipboard, and keyboard shortcut bindings for Remote Cast stage.

import type { AdaptiveBandwidthController, PanelState } from "./net-policy.ts";
import type { I18nDict } from "./i18n.ts";
import { BUTTON_MASKS, BUTTON_NAMES, SPECIAL_KEYS } from "./chrome-dom.ts";

type TimerId = ReturnType<typeof setTimeout> | number;

export interface StageInputContext {
  doc: Document;
  win?: Window & typeof globalThis;
  root: HTMLElement;
  embedded: boolean;
  nav?: Navigator;
  D: Record<string, any>;
  S: PanelState;
  net: AdaptiveBandwidthController;
  isDestroyed: () => boolean;
  isActive: () => boolean;
  getVp: () => [number, number];
  focusSt: () => void;
  clsP: () => void;
  sendUnpause: () => void;
  toast: (msg: string) => void;
  getDict: () => I18nDict;
  evIn: (action: string, o?: Record<string, unknown>, imm?: number, tid?: string | null, tep?: number) => void;
  kyIn: (key: string, modifiers?: number, imm?: number | boolean) => void;
  on: (n: EventTarget | null | undefined, ev: string, fn: (e: any) => void, o?: AddEventListenerOptions | boolean) => void;
  ck: (n: EventTarget | null | undefined, fn: (e: any) => void) => void;
  pd: (e: { preventDefault(): void }) => void;
  nowMs: () => number;
  setTimer: (fn: () => void, ms?: number) => TimerId;
  clearTimer: (id: TimerId) => void;
  getUiFlags: () => { popOn: boolean; setOn: boolean; isSb: boolean; isCn: string | 0; isCnCancel: number };
  setPop: (open: boolean) => void;
  setSet: (open: boolean) => void;
  cancelConn: () => void;
}

const clampNum = (v: number, lo: number, hi: number): number => Math.max(lo, Math.min(hi, v));
const modsFromEvent = (e: {
  altKey?: boolean;
  ctrlKey?: boolean;
  metaKey?: boolean;
  shiftKey?: boolean;
}): number => +!!e.altKey | (+!!e.ctrlKey << 1) | (+!!e.metaKey << 2) | (+!!e.shiftKey << 3);

export function bindStageInputs(ctx: StageInputContext): { dropTimers: () => void } {
  const { doc, win, root, embedded, nav, D, S, net, on, ck, pd, nowMs, setTimer, clearTimer } = ctx;
  const tyEv = (t: string, imm = 0): void => ctx.evIn("type", { text: t, pressEnter: false }, imm);

  for (const ch of [...(D.im?.querySelectorAll?.("[data-k],[data-sc]") ?? [])] as HTMLElement[]) {
    ck(ch, async () => {
      if (S.pa) return;
      const { k, sc } = ch.dataset;
      const cb = nav?.clipboard;
      if (sc) {
        const dm = ctx.getVp();
        ctx.evIn("scroll", { x: Math.round(dm[0] / 2), y: Math.round(dm[1] / 2), deltaY: +sc || 360 });
        return;
      }
      if (k === "Paste" && cb?.readText) {
        try {
          const txt = await cb.readText();
          if (txt) {
            ctx.toast(ctx.getDict().tps);
            tyEv(txt);
            return;
          }
        } catch {}
      }
      const T = ctx.getDict();
      ctx.toast(k === "Copy" ? T.tcp : k === "Paste" ? T.tps : `✓ ${ch.textContent}`);
      if (k) ctx.kyIn(k);
    });
  }

  const ptOf = (e: { clientX: number; clientY: number }): { x: number; y: number } | null => {
    const r = D.vc.getBoundingClientRect();
    if (!r.width || !r.height) return null;
    const dm = ctx.getVp();
    const vw = S.pg.viewportWidth || D.vc.width || dm[0];
    const vh = S.pg.viewportHeight || D.vc.height || dm[1];
    return {
      x: Math.round(clampNum((e.clientX - r.left) / r.width, 0, 1) * vw),
      y: Math.round(clampNum((e.clientY - r.top) / r.height, 0, 1) * vh),
    };
  };

  let mM = 0;
  let mN: (typeof BUTTON_NAMES)[number] = "left";
  let mTid: string | null = null;
  let mTep = 0;
  let mvT: TimerId = 0;
  let mv: { p: Record<string, unknown>; t: string | null; e: number } | null = null;
  let lRD = 0;

  const flMv = (): void => {
    clearTimer(mvT);
    mvT = 0;
    if (mv) {
      ctx.evIn("mousemove", mv.p, 0, mv.t, mv.e);
      mv = null;
    }
  };
  const ptrEv = (
    a0: string,
    e: { detail?: number; altKey?: boolean; ctrlKey?: boolean; metaKey?: boolean; shiftKey?: boolean },
    p: { x: number; y: number },
    b: string,
    ex: Record<string, unknown>,
    tid = S.aid,
    tep = S.tep
  ): void =>
    ctx.evIn(
      a0,
      { ...p, button: b, clickCount: clampNum(e.detail || 1, 1, 3), modifiers: modsFromEvent(e) || undefined, ...ex },
      1, tid, tep
    );
  const onV = (ev: string, fn: (e: any) => void, o?: AddEventListenerOptions | boolean): void =>
    on(D.vc, ev, fn, o);
  const bt = (b: number): (typeof BUTTON_NAMES)[number] => BUTTON_NAMES[b] || "left";
  const relDrag = (e: MouseEvent | null): void => {
    if (!mM) return;
    flMv();
    const pn = mN, tid = mTid, tep = mTep;
    mM = 0;
    mTid = null;
    if (tid === S.aid && tep === S.tep) {
      ptrEv("mouseup", e || {}, (e && ptOf(e)) || { x: 0, y: 0 }, e ? bt(e.button) : pn, { buttons: 0 }, tid, tep);
    }
  };

  onV("mousedown", (e: MouseEvent) => {
    const b = e.button;
    if (b > 2) return;
    if (S.pa) { pd(e); ctx.sendUnpause(); return; }
    if (b === 1) pd(e);
    ctx.clsP();
    const p = ptOf(e);
    if (!p) return;
    ctx.focusSt();
    mM = BUTTON_MASKS[b] || 1;
    mN = bt(b);
    mTid = S.aid;
    mTep = S.tep;
    if (b === 2) lRD = nowMs();
    ptrEv("mousedown", e, p, mN, { buttons: mM });
  });
  const onMv = (e: MouseEvent): void => {
    if (S.pa || !S.on) return;
    if (mM && typeof e.buttons === "number" && (e.buttons & mM) === 0) return relDrag(e);
    if (!mM && S.id) return;
    const p = ptOf(e);
    if (p) {
      mv = {
        p: { ...p, button: mM ? mN : "none", buttons: mM, modifiers: modsFromEvent(e) || undefined },
        t: S.aid,
        e: S.tep,
      };
      if (!mvT) mvT = setTimer(flMv, mM ? 32 : net.ewmaRttMs > 350 ? 150 : 75);
    }
  };
  onV("mousemove", onMv);
  if (win) {
    for (const [ev, fn] of [
      ["mousemove", (e: MouseEvent) => mM && e.target !== D.vc && onMv(e)],
      ["mouseup", (e: MouseEvent) => mM && relDrag(e)],
      ["blur", () => mM && relDrag(null)],
    ] as const) on(win, ev, fn);
  }
  onV("auxclick", (e: MouseEvent) => e.button === 1 && pd(e));
  onV("contextmenu", (e: MouseEvent) => {
    pd(e);
    const p = !S.pa && nowMs() - lRD >= 450 && ptOf(e);
    if (p) ptrEv("click", e, p, "right", { clickCount: 1 });
  });

  let wx = 0, wy = 0, wp: { x: number; y: number } | null = null, wT: string | null = null, wE = 0, wt: TimerId = 0;
  onV("wheel", (e: WheelEvent) => {
    pd(e);
    if (S.pa) return;
    const d = e.deltaMode;
    const sc = d === 1 ? 40 : d === 2 ? ctx.getVp()[1] * 0.85 : 1;
    if (!wt || wT !== S.aid || wE !== S.tep) {
      clearTimer(wt);
      wt = 0; wx = wy = 0; wp = null; wT = S.aid; wE = S.tep;
    }
    wx += e.deltaX * sc;
    wy += e.deltaY * sc;
    wp = ptOf(e) || wp;
    if (!wt) {
      wt = setTimer(() => {
        const sx = clampNum(Math.round(wx), -1400, 1400);
        const sy = clampNum(Math.round(wy), -1400, 1400);
        const pt = wp || { x: 500, y: 350 };
        wx = wy = 0; wt = 0;
        if (!ctx.isDestroyed() && (Math.abs(sx) >= 2 || Math.abs(sy) >= 2)) {
          ctx.evIn("scroll", { ...pt, deltaX: sx, deltaY: sy }, 1, wT, wE);
        }
      }, net.getWheelCoalesceMs());
    }
  }, { passive: false });

  let comp = 0, pArm: TimerId = 0, pSentAt = 0;
  const takeSi = (): string => { const v = D.si.value; D.si.value = ""; return v; };

  on(D.st, "focus", () => doc.activeElement === D.st && ctx.focusSt());
  for (const [ev, fn] of [
    ["compositionstart", () => (comp = 1)],
    ["compositionend", (e: CompositionEvent) => {
      comp = 0;
      const v = e.data || takeSi();
      takeSi();
      if (!S.pa && v) tyEv(v, 1);
    }],
    ["beforeinput", (e: InputEvent) => {
      if (comp || e.isComposing || S.pa) return;
      if (e.inputType === "deleteContentBackward") { pd(e); ctx.kyIn("Backspace", 0, 0); }
      else if (e.inputType === "insertLineBreak") { pd(e); ctx.kyIn("Enter"); }
    }],
    ["input", () => !comp && !S.pa && D.si.value && tyEv(takeSi())],
  ] as const) on(D.si, ev, fn);

  on(D.st, "keydown", (e: KeyboardEvent) => {
    const k = e.key, tr = e.target, m = e.metaKey, c = e.ctrlKey, al = e.altKey;
    if (S.pa || (tr !== D.st && tr !== D.si) || comp || e.isComposing || k === "Process" || e.keyCode === 229) return;
    const mods = modsFromEvent(e), lw = k.toLowerCase(), fk = k === " " ? "Space" : k;
    const asc = k.length === 1 && k.charCodeAt(0) >= 33 && k.charCodeAt(0) <= 126;
    if ((m || c) && !al) {
      if (lw === "l") return;
      if (lw === "v") {
        const a = S.aid, e0 = S.tep;
        clearTimer(pArm);
        pArm = setTimer(() => {
          pArm = 0;
          if (!ctx.isDestroyed() && S.aid === a && S.tep === e0) { pSentAt = nowMs(); ctx.kyIn("Paste"); }
        }, 120);
        return;
      }
      const cmd = ({
        a: "SelectAll", c: "Copy", x: "Cut", z: e.shiftKey ? "Redo" : "Undo", y: "Redo",
      } as Record<string, string | undefined>)[lw];
      if (cmd) { pd(e); if (lw === "c") ctx.toast(ctx.getDict().tcp); ctx.kyIn(cmd); return; }
      if (SPECIAL_KEYS.has(fk) || asc) { pd(e); ctx.kyIn(fk, mods, 1); }
      return;
    }
    if (SPECIAL_KEYS.has(fk)) { pd(e); ctx.kyIn(fk, mods, fk === "Enter" || fk === "Escape"); return; }
    if (k.length === 1 && !m && (!c || al)) { pd(e); !al && asc ? ctx.kyIn(k, mods, 0) : tyEv(k); }
  });

  on(D.st, "paste", (e: ClipboardEvent) => {
    const tr = e.target;
    if (!S.on || S.pa || (tr !== D.st && tr !== D.si)) return;
    if (pSentAt && nowMs() - pSentAt < 250) { pSentAt = 0; pd(e); takeSi(); return; }
    if (pArm) { clearTimer(pArm); pArm = 0; }
    pd(e);
    const txt = e.clipboardData?.getData("text/plain") || "";
    takeSi();
    ctx.toast(ctx.getDict().tps);
    txt ? tyEv(txt, 1) : ctx.kyIn("Paste");
  });

  ck(doc, (e: Event) => {
    const el = e.target as Element | null;
    const { popOn, setOn } = ctx.getUiFlags();
    if (popOn && !el?.closest?.("#pp,#bq")) ctx.setPop(false);
    if (setOn && !el?.closest?.("#sw,#bg,#bg0")) ctx.setSet(false);
  });

  on(doc, "keydown", (e: KeyboardEvent) => {
    const tr = e.target as Node | null;
    if (
      embedded &&
      (!ctx.isActive() || (tr && tr !== doc && tr !== doc.body && tr !== doc.documentElement && !root.contains?.(tr)))
    ) return;
    const { popOn, setOn, isSb, isCn, isCnCancel } = ctx.getUiFlags();
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "l" && S.on && !isSb) {
      pd(e); D.ui.focus(); D.ui.select();
    } else if (e.key === "Escape" && (popOn || setOn)) {
      pd(e);
      if (popOn) { ctx.setPop(false); D.bq.focus(); }
      else { ctx.setSet(false); (S.on && !isSb ? D.bg : D.bg0).focus(); }
    } else if (e.key === "Escape" && !S.on && (isCn === "personal" || isCn === "launch") && !isCnCancel) {
      pd(e); ctx.cancelConn();
    }
  });

  return {
    dropTimers: () => {
      clearTimer(wt); clearTimer(mvT); clearTimer(pArm);
      wt = wx = wy = mvT = pArm = mM = 0;
      mv = wp = mTid = null;
    },
  };
}
