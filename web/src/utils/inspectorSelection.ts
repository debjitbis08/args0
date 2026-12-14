import { conversationOwningWorktree } from "./worktreeOwner";

export type LiveDiffKind = "uncommitted" | "committed";

/** What the Diff Inspector shows: the live worktree diff or a per-turn snapshot. */
export type InspectorSelection =
  | { kind: "live"; slug: string; diffKind: LiveDiffKind }
  | { kind: "turn"; id: number };

export interface LiveWorktreeOption {
  slug: string;
  diffKind: LiveDiffKind;
  /** Uncommitted files (uncommitted) or commits ahead of the repo HEAD (committed). */
  count: number;
}

interface WorktreeLike {
  slug: string;
  dirty_files: number;
  ahead_of_repo_head?: number;
}

export function encodeSelection(sel: InspectorSelection): string {
  return sel.kind === "live"
    ? `live:${sel.diffKind}:${sel.slug}`
    : `turn:${sel.id}`;
}

export function decodeSelection(value: string): InspectorSelection | null {
  const live = /^live:(uncommitted|committed):(.+)$/.exec(value);
  if (live) {
    return { kind: "live", diffKind: live[1] as LiveDiffKind, slug: live[2] };
  }
  const turn = /^turn:(\d+)$/.exec(value);
  return turn ? { kind: "turn", id: Number(turn[1]) } : null;
}

/**
 * Live diff options for worktrees owned by `conversationId` (thread-scoped `thread-<id>`
 * first, then role-scoped). Each owned worktree always offers its uncommitted diff, plus
 * a committed diff when it is ahead of the repo HEAD.
 */
export function liveWorktreeOptions(
  conversationId: string,
  worktrees: WorktreeLike[],
  conversations: { id: string }[],
  coderRole?: string | null
): LiveWorktreeOption[] {
  const owned = worktrees.filter(
    (w) => conversationOwningWorktree(w.slug, conversations, coderRole) === conversationId
  );
  owned.sort(
    (a, b) =>
      Number(!a.slug.startsWith("thread-")) - Number(!b.slug.startsWith("thread-")) ||
      a.slug.localeCompare(b.slug)
  );
  const out: LiveWorktreeOption[] = [];
  for (const w of owned) {
    out.push({ slug: w.slug, diffKind: "uncommitted", count: w.dirty_files });
    const ahead = w.ahead_of_repo_head ?? 0;
    if (ahead > 0) out.push({ slug: w.slug, diffKind: "committed", count: ahead });
  }
  return out;
}

/** Default inspector view: a live worktree with changes, else the newest turn snapshot. */
export function defaultInspectorSelection(
  live: LiveWorktreeOption[],
  turns: { id: number }[]
): InspectorSelection | null {
  const withChanges =
    live.find((o) => o.diffKind === "uncommitted" && o.count > 0) ??
    live.find((o) => o.diffKind === "committed" && o.count > 0);
  if (withChanges) {
    return { kind: "live", slug: withChanges.slug, diffKind: withChanges.diffKind };
  }
  return turns.length > 0 ? { kind: "turn", id: turns[0].id } : null;
}

/** Keeps a selected turn id only if it still exists in the (conversation-scoped) list. */
export function reconcileTurnSelection(
  selectedId: number | null,
  turns: { id: number }[]
): number | null {
  return selectedId !== null && turns.some((t) => t.id === selectedId)
    ? selectedId
    : null;
}

/** Keeps a live selection only while it is still offered. */
export function reconcileLiveSelection(
  sel: { slug: string; diffKind: LiveDiffKind } | null,
  live: LiveWorktreeOption[]
): { slug: string; diffKind: LiveDiffKind } | null {
  if (!sel) return null;
  if (live.some((o) => o.slug === sel.slug && o.diffKind === sel.diffKind)) return sel;
  // A committed view whose commits were merged falls back to the uncommitted view.
  return live.some((o) => o.slug === sel.slug && o.diffKind === "uncommitted")
    ? { slug: sel.slug, diffKind: "uncommitted" }
    : null;
}
