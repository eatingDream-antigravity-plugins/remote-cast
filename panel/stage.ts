// Thin standalone host wrapper for Remote Cast MCP App panel.
import { App } from "./kit/bridge.ts";
import type { HostContext, ThemePreference } from "./kit/bridge.ts";
import { setupRevealObservers } from "./net-policy.ts";
import type { FramePayload } from "./net-policy.ts";
import { mountChromeView } from "./chrome-view.ts";
import type { BootPayload, CfgState } from "./chrome-view.ts";

const doc = document, LS_LG = "chrome_stream_lang", SWR_K = "chrome_stream_swr";
const b0: BootPayload = (globalThis as { __CHROME_STREAM_BOOT__?: BootPayload }).__CHROME_STREAM_BOOT__ || {};
const ls = (k: string, v?: string): string => { try { return v === undefined ? localStorage.getItem(k) || "" : (localStorage.setItem(k, v), ""); } catch { return ""; } };
const readSwr = (): { savedAt?: number; data?: BootPayload } | null => {
  try {
    const p = JSON.parse(ls(SWR_K) || "null") as { v?: number; savedAt?: number; data?: BootPayload } | null;
    return p?.v === 1 && Number.isFinite(p.savedAt) && p.data && typeof p.data === "object" ? p : null;
  } catch { return null; }
};
const swr0 = readSwr(), b0Empty = b0.connected === undefined && !b0.bootTs;
const useSwr = !!swr0 && (b0Empty || (swr0.savedAt as number) > (+(b0.bootTs ?? 0) || 0));
const boot: BootPayload = useSwr ? { ...b0, ...swr0!.data } : b0;
const freshBoot = !useSwr && typeof b0.bootTs === "number" && Date.now() - b0.bootTs < 2500;
const root = doc.getElementById("app") as HTMLElement;
const app = App({ name: "Remote Cast", version: b0.appVersion || b0.relayVersion || "0.1.0" }, {});
let stopReveal: (() => void) | null = null;
let started = 0;

const initBridge = (): Promise<void> => {
  view.setChildError(null);
  const th = (boot.settings as Partial<CfgState> | undefined)?.theme;
  app.setThemePreference?.(th === "light" || th === "dark" ? th : "system");
  return app.connect().then(() => {
    const hc = app.getHostContext() as HostContext | null | undefined;
    if (hc) view.syncHostLocale((hc.locale || hc.language || "") as string);
    view.setConnectionState({ ready: true, canCallTools: app.hasServerTools() });
    const ht = app.getResolvedHostTheme?.();
    if (ht) view.persistHostTheme(ht);
    stopReveal?.();
    stopReveal = setupRevealObservers({
      onReveal: () => view.forceNow(),
      onHide: () => view.onHide(),
      getLastFetchAt: () => view.getLastFetchAt(),
      bridgeApp: app,
    });
    if (!started && app.hasServerTools()) { started = 1; view.bootPoll(); }
  }).catch((err) => {
    view.setConnectionState({ ready: false, canCallTools: false });
    view.setChildError(err instanceof Error ? err.message : String(err || "Connection error"));
  });
};

const view = mountChromeView(root, {
  doc,
  win: typeof window === "undefined" ? undefined : window,
  embedded: false,
  initialBoot: boot,
  rawBootLocale: b0.locale,
  useSwr,
  freshBoot,
  savedLangChoice: ls(LS_LG),
  callTool: async (tool, args) => {
    const r = (await app.callServerTool({ name: `chrome_stream_${tool}`, arguments: args })) as {
      structuredContent?: FramePayload; isError?: boolean; content?: Array<{ text?: string }>;
    } | undefined;
    const text = r?.content?.find((c) => c?.text)?.text;
    return { ok: !r?.isError, isError: r?.isError, text, structuredContent: r?.structuredContent };
  },
  onSaveSwr: (data) => { ls(SWR_K, JSON.stringify({ v: 1, savedAt: Date.now(), data })); },
  onThemeChange: (pref: ThemePreference) => { app.setThemePreference?.(pref); },
  onLangChange: (choice: string) => { ls(LS_LG, choice === "auto" ? "" : choice); },
  onReconnect: () => { void initBridge(); },
});

app.onhostthemechanged = (ht) => view.persistHostTheme(ht);
app.onhostcontextchanged = (_ctx, fullCtx) => {
  const c = fullCtx || _ctx;
  view.syncHostLocale((c?.locale || c?.language || "") as string);
};
app.ontoolresult = (r) => {
  const d = r?.structuredContent as FramePayload | undefined;
  view.applyToolResult(d);
};
app.onteardown = () => { view.destroy(); stopReveal?.(); stopReveal = null; return {}; };

void initBridge();
