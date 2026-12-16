/** Run-name prefix of `job_run` jobs (mirrors `JOB_NAME_PREFIX` on the server). */
const JOB_PREFIX = "job:";

export function taskLabel(name: string): { kind: "job" | "check"; name: string } {
  return name.startsWith(JOB_PREFIX)
    ? { kind: "job", name: name.slice(JOB_PREFIX.length) }
    : { kind: "check", name };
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
