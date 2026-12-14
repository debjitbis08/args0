/** Mirrors Rust `args0_acp::worktree::sanitize_slug` (per char: ASCII alnum, `-`, `_` kept). */
export function sanitizeSlug(raw: string): string {
  const cleaned = Array.from(raw)
    .map((c) => (/^[A-Za-z0-9_-]$/.test(c) ? c : "-"))
    .join("")
    .replace(/^-+|-+$/g, "");
  return cleaned || "worktree";
}

/**
 * Finds the conversation whose worktree is `slug`: the thread-scoped `thread-<id>` form, or
 * the role-scoped `<id>-<role>` form for the given coder role. Returns null if none match.
 */
export function conversationOwningWorktree(
  slug: string,
  conversations: { id: string }[],
  coderRole?: string | null
): string | null {
  const role = (coderRole || "").toLowerCase();
  const owner = conversations.find(
    (c) =>
      `thread-${sanitizeSlug(c.id)}` === slug ||
      (role !== "" && sanitizeSlug(`${c.id}-${role}`) === slug)
  );
  return owner?.id ?? null;
}
