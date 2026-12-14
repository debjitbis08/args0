// Per-thread counts of agent turns blocked on a human (tool permission, ask_user
// question, or role-handoff approval), used for sidebar "waiting" indicators.

export interface ThreadPendingCounts {
  permissions: number;
  questions: number;
  delegations: number;
  total: number;
}

type HasConversation = { conversation_id: string };

const empty = (): ThreadPendingCounts => ({
  permissions: 0,
  questions: 0,
  delegations: 0,
  total: 0,
});

/** Groups pending approvals by `conversation_id`. Threads with nothing pending are absent. */
export function countPendingByThread(
  permissions: readonly HasConversation[],
  questions: readonly HasConversation[],
  delegations: readonly HasConversation[]
): Map<string, ThreadPendingCounts> {
  const out = new Map<string, ThreadPendingCounts>();
  const bump = (
    items: readonly HasConversation[],
    key: "permissions" | "questions" | "delegations"
  ) => {
    for (const item of items) {
      let entry = out.get(item.conversation_id);
      if (!entry) {
        entry = empty();
        out.set(item.conversation_id, entry);
      }
      entry[key] += 1;
      entry.total += 1;
    }
  };
  bump(permissions, "permissions");
  bump(questions, "questions");
  bump(delegations, "delegations");
  return out;
}

/** Sums the counts of several threads (e.g. all threads in a sidebar group). */
export function sumPendingCounts(
  counts: Iterable<ThreadPendingCounts | undefined>
): ThreadPendingCounts {
  const total = empty();
  for (const c of counts) {
    if (!c) continue;
    total.permissions += c.permissions;
    total.questions += c.questions;
    total.delegations += c.delegations;
    total.total += c.total;
  }
  return total;
}

const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;

/** Tooltip text, e.g. "2 waiting approval (1 permission, 1 question)". Empty when nothing is pending. */
export function describePendingCounts(c: ThreadPendingCounts): string {
  if (c.total === 0) return "";
  const parts: string[] = [];
  if (c.permissions) parts.push(plural(c.permissions, "permission"));
  if (c.questions) parts.push(plural(c.questions, "question"));
  if (c.delegations) parts.push(plural(c.delegations, "handoff"));
  return `${c.total} waiting approval (${parts.join(", ")})`;
}
