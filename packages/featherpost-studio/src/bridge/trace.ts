import { invoke, isTauri } from "@tauri-apps/api/core";

export type TraceStage = "dom_start" | "fcp" | "first_inbox_row";

declare global {
  interface Window {
    __FEATHERPOST_TRACE_ENABLED__?: boolean;
  }
}

const recorded = new Set<TraceStage>();

export function isTraceEnabled(): boolean {
  return Boolean(
    (globalThis as { window?: Window }).window?.__FEATHERPOST_TRACE_ENABLED__,
  );
}

export function traceMilestone(stage: TraceStage, backdateMs?: number): void {
  if (!isTraceEnabled() || recorded.has(stage)) return;
  recorded.add(stage);
  if (!isTauri()) return;
  const args: Record<string, unknown> = { stage };
  if (typeof backdateMs === "number" && Number.isFinite(backdateMs) && backdateMs > 0) {
    args.backdate_ms = backdateMs;
  }
  void invoke("ui_trace_milestone", args).catch(() => {});
}

/**
 * Zero-overhead when `FEATHERPOST_TRACE_FILE` is unset (`__FEATHERPOST_TRACE_ENABLED__` absent).
 * When enabled, records `dom_start` and observes `first-contentful-paint` (backdating buffered
 * FCP entries painted for the inline HTML skeleton before JS evaluation).
 */
export function initStartupTrace(): void {
  if (!isTraceEnabled()) return;
  traceMilestone("dom_start");
  if (typeof performance === "undefined") return;
  const reportFcp = (startTime: number) => {
    const delta = Math.max(0, performance.now() - startTime);
    traceMilestone("fcp", delta);
  };
  const existing = performance.getEntriesByName?.("first-contentful-paint") ?? [];
  if (existing.length > 0) {
    reportFcp(existing[0]!.startTime);
    return;
  }
  if (typeof PerformanceObserver !== "undefined") {
    try {
      const observer = new PerformanceObserver((list) => {
        for (const entry of list.getEntries()) {
          if (entry.name === "first-contentful-paint") {
            observer.disconnect();
            reportFcp(entry.startTime);
            break;
          }
        }
      });
      observer.observe({ type: "paint", buffered: true });
    } catch {
      // Ignore runtimes without paint observer support.
    }
  }
}
