// Pure DOM creation helpers, icon/settings descriptors, static DOM builder, and leak-free canvas blitter.

import type { ThemePreference } from "./kit/bridge.ts";
import { REP } from "./net-policy.ts";
import type { FramePayload, PanelLang, QualityMode } from "./net-policy.ts";
import type { ScheduledTool, ScheduledToolResult } from "./rpc-scheduler.ts";

export type ChromeLogicalTool = ScheduledTool;
export type BootPayload = FramePayload & {
  locale?: string; qualityApplied?: string; appVersion?: string; relayVersion?: string;
};
export type CfgState = {
  lang: string; defaultQuality: string; defaultConnectMode: string;
  bgPollIntervalSec: number; idlePauseSec: number;
  wheelCoalesceMs?: number; newTabUrl?: string; theme?: string; lastHostTheme?: string;
};
export type ChromeToolResult = ScheduledToolResult;
export interface ChromeViewHost {
  doc: Document; win?: Window & typeof globalThis; embedded: boolean;
  isHidden?: () => boolean; isActive?: () => boolean;
  callTool: (tool: ChromeLogicalTool, args: Record<string, unknown>) => Promise<ChromeToolResult | undefined>;
  copyText?: (text: string, label?: string) => Promise<unknown>;
  notifyFlash?: (msg: string, tone?: "ok" | "er" | "wn") => void;
  onSaveSwr?: (data: BootPayload) => void;
  onThemeChange?: (pref: ThemePreference) => void;
  onLangChange?: (choice: string, resolved: PanelLang) => void;
  onReconnect?: () => void;
  initialBoot?: BootPayload; rawBootLocale?: string; useSwr?: boolean; freshBoot?: boolean;
  initialLang?: PanelLang; savedLangChoice?: string; hostLocale?: string | null;
  initialTheme?: ThemePreference; savedHostTheme?: "light" | "dark";
  initialReady?: boolean; initialCanCallTools?: boolean;
}
export interface ChromeViewHandle {
  setConnectionState(opts: { ready: boolean; canCallTools: boolean }): void;
  applyToolResult(payload: FramePayload | undefined, fromSeed?: boolean): void;
  setLang(lang: PanelLang): void; setTheme(pref: ThemePreference): void;
  syncHostLocale(locale: string | null | undefined): void;
  persistHostTheme(ht: "light" | "dark"): void;
  setChildError(msg: string | null): void;
  forceNow(): void; onHide(): void; hasLivePoller(): boolean; bootPoll(): void;
  getLastFetchAt(): number; getEwmaRttMs(): number; destroy(): void;
}

export type HChild = Node | string | false | null | undefined | HSpec;
export type HSpec = readonly [string, (string | 0)?, ...HChild[]];

export type CfgKey =
  | "lang"
  | "defaultQuality"
  | "defaultConnectMode"
  | "bgPollIntervalSec"
  | "idlePauseSec";

export const QUALITY_KEYS: readonly string[] = ["auto", "ultra", "low", "medium", "high"];
export const IME_KEYS: readonly string[] = [
  "Enter", "Escape", "Tab", "Backspace", "Undo", "Copy", "Paste", "SelectAll",
];
export const SPECIAL_KEYS: Set<string> = new Set([
  ...REP, "Enter", "Escape", "Home", "End", "Space",
]);
export const DIALOG_TYPES: readonly string[] = ["alert", "confirm", "prompt", "beforeunload"];
export const DIALOG_LABEL_KEYS: readonly string[] = ["da", "df", "dp", "dl"];
export const PAGE_ACTIONS: Set<string> = new Set([
  "click", "mousedown", "mouseup", "mousemove", "scroll", "type", "key",
  "dialog", "navigate", "back", "forward", "reload", "close_tab",
]);
export const BUTTON_NAMES = ["left", "middle", "right"] as const;
export const BUTTON_MASKS = [1, 4, 2] as const;
export const THEME_PREFS: readonly ThemePreference[] = ["system", "light", "dark"];

export const SVG_ICONS: readonly string[] = [
  "M2 3h12v9H2z;M2 6h12;M7 8l3 1.5L7 11z",
  "M5 3v9M11 3v9",
  "M5 3l7 5-7 5z",
  "M8 2v5;M5 4a5 5 0 1 0 6 0",
  "M10 3L5 8l5 5",
  "M6 3l5 5-5 5",
  "M13 8a5 5 0 1 1-1-3;M13 2v3h-3",
  "M2 4h12v8H2z;M4 7h1M7 7h2M11 7h1M5 10h6",
  "M2 4h12M2 8h12M2 12h12;M5 2v4M11 6v4M6 10v4",
  "M8 3v10M3 8h10",
  "M4 4l8 8M12 4l-8 8",
];

export const CFG_SPECS: readonly [string, string, CfgKey, 0 | 1, string][] = [
  ["sl", "lg", "lang", 0, "auto:la|en:=English|zh-CN:=简体中文"],
  ["sq", "dq", "defaultQuality", 0, QUALITY_KEYS.map((k) => `${k}:q_${k}`).join("|")],
  ["sc", "dc2", "defaultConnectMode", 0, "auto:q_auto|personal:mc|remote:sc"],
  ["sb", "bg", "bgPollIntervalSec", 1, "0:q_auto|5:k5|15:k15|30:k30|-1:bgp"],
  ["si2", "ip2", "idlePauseSec", 1, "12:k12|30:k30|60:k60|0:of"],
];

const TAG_MAP: Record<string, string> = { b: "button", s: "span", i: "input", l: "select" };
const ARIA_MAP: Record<string, string> = {
  e: "expanded", p: "pressed", c: "checked", h: "haspopup",
  l: "label", i: "hidden", v: "live", s: "selected",
};

export const parseThemePref = (v: unknown): ThemePreference =>
  v === "light" || v === "dark" ? v : "system";

export const parseHostTheme = (v: unknown): "light" | "dark" =>
  v === "light" ? "light" : "dark";

export function decodeDataUrlBlob(url: string): Blob | null {
  const m = url.match(/^data:image\/(jpeg|webp|png);base64,([A-Za-z0-9+/=\s]+)$/i);
  if (!m || typeof atob !== "function" || typeof Blob !== "function") return null;
  try {
    const bin = atob(m[2].replace(/\s+/g, ""));
    const bytes = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    return new Blob([bytes], { type: `image/${m[1].toLowerCase()}` });
  } catch {
    return null;
  }
}

export interface DomHelpers {
  D: Record<string, any>;
  sa: (n: Element | null | undefined, k: string, v: string | number | boolean) => void;
  sA: (n: Element | null | undefined, k: string, v: string | number | boolean) => void;
  tx: (n: { textContent: string | null } | null | undefined, v: string) => void;
  hd: (n: { hidden: boolean } | null | undefined, v: unknown) => boolean;
  tg: (n: Element | null | undefined, c: string, v: unknown) => boolean;
  tog: (btns: HTMLElement[], k: string, val: string, ak?: string) => void;
  disN: (v: unknown, ...ks: string[]) => void;
  h: (sel: string, at?: string | 0, ...kids: HChild[]) => HTMLElement;
  ico: (idx: number, sz?: number, pid?: string) => SVGSVGElement;
}

export function createDomHelpers(doc: Document, embedded: boolean): DomHelpers {
  const D: Record<string, any> = {};
  const sa = (n: Element | null | undefined, k: string, v: string | number | boolean): void => {
    (n as any)?.setAttribute?.(k, String(v));
  };
  const sA = (n: Element | null | undefined, k: string, v: string | number | boolean): void =>
    sa(n, "aria-" + ARIA_MAP[k], v);
  const tx = (n: { textContent: string | null } | null | undefined, v: string): void => {
    if (n && n.textContent !== v) n.textContent = v;
  };
  const hd = (n: { hidden: boolean } | null | undefined, v: unknown): boolean =>
    n ? (n.hidden = !!v) : false;
  const tg = (n: Element | null | undefined, c: string, v: unknown): boolean =>
    n?.classList.toggle(c, !!v) ?? false;
  const tog = (btns: HTMLElement[], k: string, val: string, ak = "c"): void => {
    for (const b of btns) {
      const f = b.dataset[k] === val;
      sA(b, ak, f);
      tg(b, "on", f);
    }
  };
  const disN = (v: unknown, ...ks: string[]): void => {
    for (const k of ks) if (D[k]) D[k].disabled = !!v;
  };

  const h = (sel: string, at?: string | 0, ...kids: HChild[]): HTMLElement => {
    const hiddenInit = sel.endsWith("!");
    const parts = (hiddenInit ? sel.slice(0, -1) : sel).split("#");
    const cls = parts[0].split(".");
    let raw = cls.shift() || "";
    if (raw === "!") {
      cls.unshift("b");
      raw = "b";
    }
    const tag = TAG_MAP[raw] || raw || "div";
    const node = doc.createElement(tag) as HTMLElement & { type?: string };
    if (raw === "b") node.type = "button";
    if (cls.length) node.className = cls.join(" ");
    if (parts[1]) {
      D[(node.id = parts[1])] = node;
      if (embedded) node.dataset.rc = parts[1];
    }
    if (hiddenInit) node.hidden = true;
    if (at) {
      for (const kv of at.split(";")) {
        const j = kv.indexOf("=");
        if (j <= 0) continue;
        const k = kv.slice(0, j);
        const v = kv.slice(j + 1);
        if (k === "t") node.textContent = v;
        else if (k[0] === ".") node.dataset[k.slice(1)] = v;
        else {
          const ak = (k[0] === "@" ? `aria-${ARIA_MAP[k.slice(1)]}` : k === "R" ? "role" : k).trim();
          if (ak && !/^on/i.test(ak)) sa(node, ak, v);
        }
      }
    }
    for (const c of kids) {
      if (c != null && c !== false) {
        node.append(
          Array.isArray(c)
            ? h(...(c as HSpec))
            : typeof c === "string"
              ? doc.createTextNode(c)
              : (c as Node)
        );
      }
    }
    return node;
  };

  const ico = (idx: number, sz = 14, pid?: string): SVGSVGElement => {
    const ns = "http://www.w3.org/2000/svg";
    const svg = doc.createElementNS(ns, "svg");
    for (const [k, v] of [
      ["class", "ic"], ["width", sz], ["height", sz], ["viewBox", "0 0 16 16"], ["aria-hidden", "true"],
    ] as const) sa(svg, k, v);
    for (const dp of SVG_ICONS[idx].split(";")) {
      const p = doc.createElementNS(ns, "path");
      sa(p, "d", dp);
      if (pid) D[pid] = p;
      svg.appendChild(p);
    }
    return svg;
  };

  return { D, sa, sA, tx, hd, tg, tog, disN, h, ico };
}

export interface BuildDomOptions {
  root: HTMLElement;
  embedded: boolean;
  isMac: boolean;
  portValid: boolean;
  qMode: QualityMode;
  curLg: PanelLang;
  thP: ThemePreference;
  dom: DomHelpers;
  ck: (n: EventTarget | null | undefined, fn: (e: any) => void) => void;
  onSelectQuality: (v: string) => void;
  onSelectLang: (lg: PanelLang) => void;
  onSelectTheme: (v: ThemePreference) => void;
}

export interface BuiltDomRefs {
  gNodes: HTMLElement[];
  qBtns: HTMLElement[];
  lgBtns: HTMLElement[];
  thBtns: HTMLElement[];
  lNodes: HTMLElement[];
  cfgItems: readonly [string, string, CfgKey, 0 | 1, string][];
}

export function buildChromeDomTree(opts: BuildDomOptions): BuiltDomRefs {
  const { h, ico } = opts.dom;
  const gNodes: HTMLElement[] = [];
  const lgBtns: HTMLElement[] = [];
  const thBtns: HTMLElement[] = [];

  const mkEmblem = (dotId: string, big: number): HTMLElement =>
    h(big ? "s.e.el" : "s.e", 0, ico(0, big ? 18 : 13), [`s.ed#${dotId}`]);
  const gLi = (i: number): HSpec => {
    const s = h("s");
    gNodes[i] = s;
    return ["li", 0, ["s.n", `t=0${i + 1}`], s];
  };
  const row = (k: string, id: string): HSpec => [".pr", 0, ["s", `.i=${k}`], [`s.nm#${id}`, "t=-"]];
  const ib = (id: string, ic: number, a = id, ex = ""): HSpec => [`!.i#${id}`, `.a=${a}${ex}`, ico(ic)];
  const bgB = (id: string): HSpec => ib(id, 8, "st", ";@h=dialog;@e=false");
  const hb0 = (id: string, a: string, ic: number, i0: string, dg = "", pi = ""): HSpec => [
    `!.hb${dg}#${id}`, `.a=${a}${pi ? ";@p=false" : ""}`, ico(ic, 13, pi), [pi ? "s#bt" : "s", `.i=${i0}`],
  ];
  const hdr = (did: string, mid: HSpec, ...rt: HChild[]): HSpec => [
    "header.h", 0, [".m", 0, mkEmblem(did, 0), ["s.w", "t=Remote Cast"], did === "ld" && ["s.rm#rm!"]],
    mid, [".ha", 0, ...rt],
  ];

  const qRail = h(".sg#qs", "R=radiogroup");
  const qBtns = QUALITY_KEYS.map((v) => {
    const on0 = v === opts.qMode;
    const b = h(on0 ? "b.on" : "b", `R=radio;.q=${v};.i=q_${v};.t=qt_${v};@c=${on0}`);
    opts.ck(b, () => opts.onSelectQuality(v));
    qRail.append(b);
    return b;
  });
  const cfgItems = opts.embedded ? CFG_SPECS.slice(1) : CFG_SPECS;

  const mkLang = (): HTMLElement =>
    h(".l", "R=group;.a=lg", ...([["EN", "en"], ["中文", "zh-CN"]] as const).map(([lbl, lg]) => {
      const b = h("b", `t=${lbl};.lg=${lg};@p=${opts.curLg === lg}`);
      opts.ck(b, () => opts.onSelectLang(lg));
      lgBtns.push(b);
      return b;
    }));

  const scRoot = h(".rc-scope", 0, h(".a", 0,
    [".v#vo", 0,
      hdr("o0", [".t"], bgB("bg0")),
      ["section.f", 0,
        [".oh", 0, mkEmblem("od", 1), [opts.portValid ? "s.bd.ok#op" : "s.bd#op"]],
        [".r#oe!", 0, ["s.mt#om"], [".da", 0, ["!#ob2!", ".i=dt"], ["!#or", ".i=rt"]], [".mn.ed2#od2!"]],
        ["!.bp#ob"], ["!.bs#ol"], ["!.dg#orv!"], ["!#ocn!"], ["s.nt#ont", ".i=oss"],
        ["details.d#dt", opts.portValid ? "" : "open=", ["summary", ".i=ht"], ["ol.ol", 0, ...[0, 1, 2].map(gLi)]],
      ],
    ],
    [".v#vn", 0,
      hdr("ld", [".tw", 0, [".t#tb", "R=tablist;.a=tb"], ["!.nb#nt", ".a=nt", ico(9, 13)]],
        hb0("bp", "pa", 1, "pa", "", "pi"), hb0("dc", "dcl", 3, "dc"),
        hb0("rv", "stop_cast", 10, "stop_cast", ".dg"), bgB("bg")),
      [".nr", 0,
        [".pg", 0, ib("bk", 4), ib("fw", 5), ib("rl", 6)],
        ["form.u#uf", 0, ["i.in#ui", ".a=up;.p=up"], opts.isMac && ["s.uk", "t=⌘L;@i=true"]],
        ["b.q#bq", ".a=ql;@h=dialog;@e=false", ["s.rd#sd"], ["s#qm"], ["s.fp#qf"], ["s.hd#qh!", "t= · HD"]],
        ib("bi", 7, "kb", ";@e=false"),
      ],
      [".s#st", "tabindex=0;.a=lv2",
        ["textarea.si#si", "autocomplete=off;spellcheck=false;.a=lv2"], [".lb#lb!"],
        [".r#bn!", 0, ["s.dtg#dp!"], ["s.mt#dm"], ["i.in#di!", ".p=rp"],
          [".da", 0, ["!#dk!", ".i=ca"], ["!.bs#do!", ".i=ok"], ["!#eb!", ".i=dt"], ["!.bs#er!", ".i=rt"], ["!.i#dx!", ".a=dm;t=×"]],
          [".mn.ed2#ed!"]],
        [".ph#ph", 0, ["s.pt#pm"], ["s.nt#ps!"], [".da#pa2!", 0, ["!.bp#n2", ".i=nt"], ["!#n3", ".i=dc"], ["!.dg#n4", ".i=rv3"]]],
        ["b.g#pb!"], [".vw#vw", 0, ["canvas.c#vc!", ".a=ps"]], [".z#ts", "R=status;@v=polite"],
        [".y#im!", 0, ["i.in#ti", ".p=tp"], ["b.ch#ty", ".i=ti"], ["b.ch.bs#te", ".i=se"], ["s.dv"],
          ...IME_KEYS.map((k, i): HSpec => [
            "b.ch", `.k=${k};` + (i < 3 ? `t=${k === "Escape" ? "Esc" : k}` : `.i=${"bs un cp ps2 sa".split(" ")[i - 3]}`),
          ]),
          ["b.ch", "t=↑;.sc=-360;.a=su"], ["b.ch", "t=↓;.sc=360;.a=sd"]],
      ],
      [".o#pp!", "R=dialog;.a=ql", [".pl", ".i=ql"], qRail,
        ..."fs:sr|ps:sv|lv:sp|ch:sm".split("|").map((p) => { const [k, id] = p.split(":"); return row(k, id); }),
        [".mn#mn!", ".i=rn"], ["!.bs#sn", ".i=rv"]],
    ],
    [".o#sw!", "R=dialog;.a=st",
      [".pr", 0, ["s.pl", ".i=st"], ["s#ss"]], [".mn.erc#se!"],
      !opts.embedded && [".pr", 0, ["s", ".i=th"], h(".l", "R=group;.a=th", ...THEME_PREFS.map((v, i) => {
        const b = h("b", `.th=${v};.i=th${i};@p=${opts.thP === v}`);
        opts.ck(b, () => opts.onSelectTheme(v));
        thBtns.push(b);
        return b;
      }))],
      !opts.embedded && [".pr", 0, ["s", ".i=lg"], mkLang()],
      ...cfgItems.map(([id, lk, , , ops]): HSpec => [".pr", 0, ["s", `.i=${lk}`], [`l.sel#${id}`, `.a=${lk}`,
        ...ops.split("|").map((o): HSpec => {
          const [v, tk] = o.split(":");
          return ["option", `value=${v};${tk[0] === "=" ? `t=${tk.slice(1)}` : `.i=${tk}`}`];
        })]]),
      ["b.mn#sp2", ".a=cp"]],
  ));
  if (opts.embedded) scRoot.dataset.embedded = "1";
  opts.root.replaceChildren(scRoot);
  const lNodes = [...(scRoot.querySelectorAll?.<HTMLElement>("[data-i],[data-a],[data-p],[data-t]") ?? [])];
  return { gNodes, qBtns, lgBtns, thBtns, lNodes, cfgItems };
}

export interface CanvasPaintArgs {
  url: string;
  gen: number;
  viewport: [number, number];
  isCurrent: (gen: number) => boolean;
  getCanvas: () => HTMLCanvasElement | undefined;
  onResize: (nw: number, nh: number) => void;
  onPainted: () => void;
}

/**
 * Decodes and paints `url` onto the canvas while guaranteeing every allocated `ImageBitmap`
 * is deterministically `.close()`d in a `finally` block across normal paints, superseded frames,
 * teardown races, and `drawImage` exceptions (0 leaks across continuous streams).
 */
export function paintFrameToCanvas(args: CanvasPaintArgs): void {
  const blit = (src: CanvasImageSource & { close?: () => void }, nw: number, nh: number): void => {
    let drew = false;
    try {
      if (!args.isCurrent(args.gen)) return;
      const canvas = args.getCanvas();
      if (!canvas) return;
      args.onResize(nw, nh);
      if (canvas.width !== nw || canvas.height !== nh) {
        canvas.width = nw;
        canvas.height = nh;
      }
      const ctx = canvas.getContext?.("2d", { alpha: false });
      if (ctx) {
        ctx.imageSmoothingEnabled = true;
        ctx.imageSmoothingQuality = "high";
        ctx.drawImage(src, 0, 0, nw, nh);
      }
      drew = true;
    } catch {
      return;
    } finally {
      src.close?.();
    }
    if (drew) args.onPainted();
  };

  const createBmp = (
    globalThis as unknown as {
      createImageBitmap?: (s: Blob | ImageBitmapSource) => Promise<ImageBitmap>;
    }
  ).createImageBitmap;

  const paintViaImage = (): void => {
    if (typeof Image !== "function") return;
    const im = new Image();
    im.decoding = "async";
    const go = (): void => {
      if (!args.isCurrent(args.gen)) return;
      const nw = im.naturalWidth || args.viewport[0];
      const nh = im.naturalHeight || args.viewport[1];
      if (typeof createBmp === "function") {
        void createBmp(im).then(
          (b) => blit(b, b.width || nw, b.height || nh),
          () => blit(im, nw, nh)
        );
      } else {
        blit(im, nw, nh);
      }
    };
    im.src = args.url;
    if (im.decode) {
      void im.decode().then(go, () => { if (im.complete && im.naturalWidth) go(); });
    } else {
      im.onload = go;
    }
  };

  if (typeof createBmp === "function") {
    const blob = decodeDataUrlBlob(args.url);
    if (blob) {
      void createBmp(blob).then(
        (b) => blit(b, b.width || args.viewport[0], b.height || args.viewport[1]),
        () => paintViaImage()
      );
      return;
    }
  }
  paintViaImage();
}
