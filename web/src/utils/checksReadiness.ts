import type { ChecksReadiness, WorktreeChecksView } from "../types";
import { authorizedFetch } from "./apiAuth";

/** Fetches current pre-merge readiness for a worktree (re-snapshots its tree server-side). */
export async function fetchChecksReadiness(slug: string): Promise<ChecksReadiness> {
  try {
    const res = await authorizedFetch(`/api/worktrees/${encodeURIComponent(slug)}/checks`);
    if (!res.ok) {
      return { kind: "unavailable", error: (await res.text()) || `HTTP ${res.status}` };
    }
    const data: WorktreeChecksView = await res.json();
    return data.checks.length > 0
      ? { kind: "summary", summary: data.summary }
      : { kind: "none" };
  } catch (err) {
    return { kind: "unavailable", error: String(err) };
  }
}

/** Stable identity of a readiness state (used to invalidate merge confirmations). */
export function readinessKey(r: ChecksReadiness): string {
  if (r.kind === "summary") {
    const s = r.summary;
    return `summary:${s.ready}:${s.running}:${s.blocking.join(",")}`;
  }
  return r.kind;
}

/** True when merging should require an explicit "merge anyway" confirmation (fails closed). */
export function readinessNeedsConfirm(r: ChecksReadiness): boolean {
  if (r.kind === "none") return false;
  if (r.kind === "summary") return !r.summary.ready;
  return true;
}
