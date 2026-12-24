// Per-thread counts of agent turns blocked on a human (tool permission, ask_user
// question, turn-end question block, or role-handoff approval), used for sidebar
// "waiting" indicators.

export interface ThreadPendingCounts {
  permissions: number;
  questions: number;
  delegations: number;
  total: number;
}

type HasConversation = { conversation_id: string };
type HasQuestionIds = HasConversation & { question_ids: readonly string[] };

const empty = (): ThreadPendingCounts => ({
  permissions: 0,
  questions: 0,
  delegations: 0,
  total: 0,
});

/**
 * Groups pending approvals by `conversation_id`. Turn-end question blocks count one per
 * unanswered prompt, alongside mid-turn questions. Threads with nothing pending are absent.
 */
export function countPendingByThread(
  permissions: readonly HasConversation[],
  questions: readonly HasConversation[],
  delegations: readonly HasConversation[],
  turnEndQuestions: readonly HasQuestionIds[] = []
): Map<string, ThreadPendingCounts> {
  const out = new Map<string, ThreadPendingCounts>();
  const bump = (
    conversationId: string,
    key: "permissions" | "questions" | "delegations",
    n = 1
  ) => {
    if (n <= 0) return;
    let entry = out.get(conversationId);
    if (!entry) {
      entry = empty();
      out.set(conversationId, entry);
    }
    entry[key] += n;
    entry.total += n;
  };
  for (const p of permissions) bump(p.conversation_id, "permissions");
  for (const q of questions) bump(q.conversation_id, "questions");
  for (const q of turnEndQuestions) {
    bump(q.conversation_id, "questions", q.question_ids.length);
  }
  for (const d of delegations) bump(d.conversation_id, "delegations");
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

export interface PendingItem {
  /** Stable across snapshots and partial answers. */
  id: string;
  conversation_id: string;
  text: string;
}

type HasRequest = HasConversation & { request_id: string };

/** Flattens everything waiting on the user into items that can each be notified once. */
export function pendingItems(
  permissions: readonly HasRequest[],
  questions: readonly HasRequest[],
  delegations: readonly HasRequest[],
  turnEndQuestions: readonly (HasQuestionIds & { message_id: number })[]
): PendingItem[] {
  const requests = (items: readonly HasRequest[], text: string) =>
    items.map((i) => ({ id: i.request_id, conversation_id: i.conversation_id, text }));
  return [
    ...requests(permissions, "Waiting for a permission decision"),
    ...requests(questions, "Waiting for your answer"),
    ...requests(delegations, "Waiting for handoff approval"),
    ...turnEndQuestions
      .filter((q) => q.question_ids.length > 0)
      .map((q) => ({
        id: `message-${q.message_id}`,
        conversation_id: q.conversation_id,
        text: "Waiting for your answer",
      })),
  ];
}
