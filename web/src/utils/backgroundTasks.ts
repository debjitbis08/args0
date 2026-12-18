/** Run-name prefix of `job_run` jobs (mirrors `JOB_NAME_PREFIX` on the server). */
const JOB_PREFIX = "job:";

/** Finished jobs auto-hide this long after finishing (unless their log is open). */
export const RECENT_JOB_WINDOW_MS = 2 * 60_000;

export function taskLabel(name: string): { kind: "job" | "check"; name: string } {
  return name.startsWith(JOB_PREFIX)
    ? { kind: "job", name: name.slice(JOB_PREFIX.length) }
    : { kind: "check", name };
}

export function shortJobId(id: string): string {
  return id.slice(0, 8);
}

export function backgroundHeaderSummary(
  awaitingCount: number,
  activeCount: number
): string {
  const parts: string[] = [];
  if (awaitingCount > 0) parts.push(`${awaitingCount} awaiting permission`);
  if (activeCount > 0) parts.push(`${activeCount} running`);
  return parts.join(", ");
}

export function filterVisibleRecentJobs<
  T extends { id: string; finished_at?: number | null },
>(
  jobs: readonly T[],
  opts: {
    now: number;
    dismissedIds: ReadonlySet<string>;
    openRunId: string | null;
    lastInteractionAt?: number;
    windowMs?: number;
  }
): T[] {
  const windowMs = opts.windowMs ?? RECENT_JOB_WINDOW_MS;
  const lastInteractionAt = opts.lastInteractionAt ?? 0;
  return jobs.filter((r) => {
    if (opts.dismissedIds.has(r.id)) return false;
    if (opts.openRunId === r.id) return true;
    if (!r.finished_at) return false;
    if (opts.now - r.finished_at >= windowMs) return false;
    if (lastInteractionAt > 0 && r.finished_at <= lastInteractionAt) return false;
    return true;
  });
}

export function formatElapsed(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m ${s % 60}s`;
  return `${Math.floor(m / 60)}h ${m % 60}m`;
}

/**
 * Joins a fetched log snapshot with `check_log` lines that streamed in while the fetch was
 * in flight. The snapshot may already contain the first streamed lines, so the longest
 * suffix of the snapshot that equals a prefix of `streamedLines` is emitted once. The
 * result keeps at most `maxLines` lines (the newest) and ends with a newline when non-empty.
 */
export function mergeLogSnapshot(
  snapshot: string,
  streamedLines: readonly string[],
  maxLines: number
): string {
  const snap = snapshot === "" ? [] : snapshot.replace(/\n$/, "").split("\n");
  let overlap = 0;
  for (let k = Math.min(snap.length, streamedLines.length); k > 0; k--) {
    let match = true;
    for (let i = 0; i < k; i++) {
      if (snap[snap.length - k + i] !== streamedLines[i]) {
        match = false;
        break;
      }
    }
    if (match) {
      overlap = k;
      break;
    }
  }
  const lines = snap.concat(streamedLines.slice(overlap));
  const kept = lines.slice(Math.max(0, lines.length - Math.max(0, maxLines)));
  return kept.length ? kept.join("\n") + "\n" : "";
}
