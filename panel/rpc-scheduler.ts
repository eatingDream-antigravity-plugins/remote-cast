// Two-lane RPC scheduler for Remote Cast panel:
// - Normal lane: strict serial concurrency (`normalInFlight <= 1`), `hi` priority queue + coalesced `bg` frame slot,
//   plus one-shot retry on transient `relay_busy` errors.
// - Emergency lane: `cancelBypass()` immediately invokes `disconnect({ mode: "revoke" })` without waiting behind
//   a hanging `connect`/`launch`, while cancelling any queued connect/launch jobs.

import { isBusyErrorText } from "./net-policy.ts";
import type { FramePayload } from "./net-policy.ts";

export type ScheduledTool = "frame" | "input" | "connect" | "disconnect" | "launch" | "config";

export interface ScheduledToolResult {
  ok?: boolean;
  isError?: boolean;
  superseded?: boolean;
  text?: string;
  structuredContent?: FramePayload;
}

export interface RpcSchedulerMetrics {
  normalInFlight: number;
  maxNormalInFlight: number;
  cancelInFlight: number;
  maxCancelInFlight: number;
  queuedHi: number;
  hasQueuedBg: boolean;
}

export interface RpcScheduler {
  call(tool: ScheduledTool, args: Record<string, unknown>): Promise<FramePayload | undefined>;
  cancelBypass(args?: Record<string, unknown>): Promise<ScheduledToolResult | undefined>;
  cancelQueuedConn(): void;
  clear(): void;
  getMetrics(): RpcSchedulerMetrics;
}

export interface RpcSchedulerOptions {
  callTool: (tool: ScheduledTool, args: Record<string, unknown>) => Promise<ScheduledToolResult | undefined>;
  isDestroyed: () => boolean;
  canCallTools: () => boolean;
  shouldDropLongPoll: () => boolean;
  setTimer?: (fn: () => void, ms: number) => ReturnType<typeof setTimeout> | number;
  retryDelayMs?: number;
}

interface PendingJob {
  tool: ScheduledTool;
  args: Record<string, unknown>;
  resolve: (value: FramePayload | undefined) => void;
  reject: (err: unknown) => void;
}

const errorText = (e: unknown): string =>
  typeof e === "string" ? e : (e as { message?: string } | null)?.message || String(e || "");

export function createRpcScheduler(opts: RpcSchedulerOptions): RpcScheduler {
  const scheduleTimer = opts.setTimer ?? ((fn, ms) => globalThis.setTimeout(fn, ms));
  const retryDelayMs = opts.retryDelayMs ?? 160;
  let busy = false;
  let bg: PendingJob | null = null;
  const hi: PendingJob[] = [];

  let normalInFlight = 0;
  let maxNormalInFlight = 0;
  let cancelInFlight = 0;
  let maxCancelInFlight = 0;

  const isBg = (tool: ScheduledTool): boolean => tool === "frame";

  const runNormal = async (
    tool: ScheduledTool,
    args: Record<string, unknown>
  ): Promise<FramePayload | undefined> => {
    const waitMs = +(args.waitMs as number) || 0;
    const effectiveArgs =
      isBg(tool) && (hi.length > 0 || opts.shouldDropLongPoll()) && waitMs > 0
        ? { ...args, waitMs: 0 }
        : args;
    normalInFlight += 1;
    if (normalInFlight > maxNormalInFlight) maxNormalInFlight = normalInFlight;
    try {
      const res = await opts.callTool(tool, effectiveArgs);
      if (res?.superseded) return undefined;
      if (!res?.structuredContent && (res?.isError || res?.ok === false)) {
        if (res.text) throw new Error(res.text);
      }
      return res?.structuredContent;
    } finally {
      normalInFlight -= 1;
    }
  };

  const pump = async (): Promise<void> => {
    if (busy || opts.isDestroyed()) return;
    busy = true;
    try {
      while ((hi.length > 0 || bg !== null) && !opts.isDestroyed()) {
        const job = hi.shift() ?? (() => {
          const next = bg!;
          bg = null;
          return next;
        })();
        try {
          let value: FramePayload | undefined;
          for (let retried = 0; ; ) {
            if (opts.isDestroyed() || (retried > 0 && !opts.canCallTools())) {
              value = undefined;
              break;
            }
            try {
              value = await runNormal(job.tool, job.args);
              if (opts.isDestroyed() || retried > 0 || value?.errorCode !== "relay_busy") break;
            } catch (err) {
              if (opts.isDestroyed() || retried > 0 || !isBusyErrorText(errorText(err))) throw err;
            }
            retried = 1;
            await new Promise<void>((r) => scheduleTimer(r, retryDelayMs));
          }
          job.resolve(opts.isDestroyed() ? undefined : value);
        } catch (err) {
          job.reject(err);
        }
      }
    } finally {
      busy = false;
    }
  };

  const cancelQueuedConn = (): void => {
    for (let i = hi.length - 1; i >= 0; i--) {
      if (hi[i].tool === "connect" || hi[i].tool === "launch") {
        hi.splice(i, 1)[0].resolve(undefined);
      }
    }
  };

  return {
    call(tool, args) {
      if (opts.isDestroyed()) return Promise.resolve(undefined);
      return new Promise((resolve, reject) => {
        const job: PendingJob = { tool, args, resolve, reject };
        if (isBg(tool)) {
          bg?.resolve(undefined);
          bg = job;
        } else {
          hi.push(job);
        }
        void pump();
      });
    },

    async cancelBypass(args = { mode: "revoke" }) {
      cancelQueuedConn();
      if (opts.isDestroyed()) return undefined;
      cancelInFlight += 1;
      if (cancelInFlight > maxCancelInFlight) maxCancelInFlight = cancelInFlight;
      try {
        return await opts.callTool("disconnect", args);
      } finally {
        cancelInFlight -= 1;
      }
    },

    cancelQueuedConn,

    clear() {
      bg?.resolve(undefined);
      bg = null;
      while (hi.length > 0) hi.shift()!.resolve(undefined);
    },

    getMetrics() {
      return {
        normalInFlight,
        maxNormalInFlight,
        cancelInFlight,
        maxCancelInFlight,
        queuedHi: hi.length,
        hasQueuedBg: bg !== null,
      };
    },
  };
}
