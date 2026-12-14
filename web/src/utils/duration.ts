import type { ToolCallState } from "../types";

const TERMINAL_TOOL_STATUSES = new Set([
  "completed",
  "failed",
  "cancelled",
  "error",
  "denied",
]);

/** Mirrors `is_terminal_tool_status` in the server's dispatch.rs. */
export function isTerminalToolStatus(status: string | null | undefined): boolean {
  return TERMINAL_TOOL_STATUSES.has((status ?? "").trim().toLowerCase());
}

/** `140ms`, `3.2s`, `1m 12s`. */
export function formatDurationMs(ms: number): string {
  const v = Math.max(0, Number.isFinite(ms) ? ms : 0);
  if (v < 1000) return `${Math.round(v)}ms`;
  const tenths = Math.round(v / 100) / 10;
  if (tenths < 60) return `${tenths.toFixed(1)}s`;
  const totalSec = Math.round(v / 1000);
  return `${Math.floor(totalSec / 60)}m ${totalSec % 60}s`;
}

/**
 * Elapsed time for a tool call: the final `duration_ms` once finished, otherwise
 * `now - started_at_ms` while running. `null` when no timing is known.
 */
export function toolCallElapsedMs(
  tc: Pick<ToolCallState, "status" | "started_at_ms" | "finished_at_ms" | "duration_ms">,
  now: number
): number | null {
  if (typeof tc.duration_ms === "number") return tc.duration_ms;
  if (typeof tc.started_at_ms !== "number") return null;
  const end =
    typeof tc.finished_at_ms === "number" ? tc.finished_at_ms : now;
  return Math.max(0, end - tc.started_at_ms);
}

/** Sum of recorded tool durations, or `null` when none carry timing. */
export function totalToolDurationMs(
  calls: Pick<ToolCallState, "duration_ms">[]
): number | null {
  let total = 0;
  let any = false;
  for (const tc of calls) {
    if (typeof tc.duration_ms === "number") {
      total += tc.duration_ms;
      any = true;
    }
  }
  return any ? total : null;
}
