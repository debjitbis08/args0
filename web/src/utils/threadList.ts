import { sanitizeSlug } from "./worktreeOwner";

export interface ThreadListItem {
  id: string;
  created_at: number;
  last_activity_at?: number;
}

const activityOf = (c: ThreadListItem) => c.last_activity_at || c.created_at || 0;

/** Sidebar order: `main` pinned first, then newest activity, ties by id (descending, as the server pages). */
export function compareThreads(a: ThreadListItem, b: ThreadListItem): number {
  if (a.id === "main" || b.id === "main") {
    return a.id === b.id ? 0 : a.id === "main" ? -1 : 1;
  }
  const byActivity = activityOf(b) - activityOf(a);
  if (byActivity !== 0) return byActivity;
  return a.id < b.id ? 1 : a.id > b.id ? -1 : 0;
}

/** Merges `incoming` into the loaded threads (incoming wins on id clash) and re-sorts. */
export function mergeThreads<T extends ThreadListItem>(prev: T[], incoming: T[]): T[] {
  if (incoming.length === 0) return prev;
  const byId = new Map(prev.map((c) => [c.id, c]));
  for (const c of incoming) {
    const old = byId.get(c.id);
    // A stale payload must not move a thread back down past newer activity seen locally.
    const last = Math.max(activityOf(c), old ? activityOf(old) : 0);
    byId.set(c.id, { ...c, last_activity_at: last });
  }
  return [...byId.values()].sort(compareThreads);
}

/**
 * Records activity on a loaded thread. Returns `null` when the thread isn't loaded, so the
 * caller can fetch it.
 */
export function bumpThreadActivity<T extends ThreadListItem>(
  prev: T[],
  id: string,
  at: number
): T[] | null {
  const existing = prev.find((c) => c.id === id);
  if (!existing) return null;
  if (activityOf(existing) >= at) return prev;
  return mergeThreads(prev, [{ ...existing, last_activity_at: at }]);
}

/**
 * Thread id encoded in a thread-scoped worktree slug (`thread-<id>`), for threads that are
 * not loaded in the sidebar yet. Role-scoped slugs are ambiguous and return null.
 */
export function threadIdFromWorktreeSlug(slug: string): string | null {
  if (!slug.startsWith("thread-")) return null;
  const id = slug.slice("thread-".length);
  return id && sanitizeSlug(id) === id ? id : null;
}
