import type {
  ActiveRunView,
  Message,
  PendingQuestionView,
  QaInteractionRecord,
  QuestionPrompt,
  TurnEndQuestionView,
} from "../types";

/**
 * Finds the recorded or optimistically submitted answer for a turn-end question prompt.
 * Scopes matching to `turn_end_block` (or legacy records without a `source`) so mid-turn
 * `mcp_ask_user` / `acp_elicit` interactions with colliding IDs (such as `"q1"`) do not
 * hide unanswered turn-end prompts.
 */
export function findTurnEndAnswer(
  messageId: number,
  prompt: QuestionPrompt,
  qaInteractions: unknown,
  localAnswers: Record<string, QaInteractionRecord>
): QaInteractionRecord | null {
  if (Array.isArray(qaInteractions)) {
    for (const raw of qaInteractions) {
      if (!raw || typeof raw !== "object") continue;
      const qa = raw as Partial<QaInteractionRecord>;
      const source = typeof qa.source === "string" ? qa.source : "";
      if (source === "turn_end_block") {
        if (qa.prompt?.id === prompt.id) {
          return qa as QaInteractionRecord;
        }
      } else if (
        !source &&
        qa.prompt?.id === prompt.id &&
        qa.prompt?.question === prompt.question
      ) {
        return qa as QaInteractionRecord;
      }
    }
  }
  return localAnswers[`${messageId}:${prompt.id}`] ?? null;
}

/**
 * Returns only the turn-end question prompts on a message that have not yet been answered.
 */
export function unansweredTurnEndQuestions(
  messageId: number,
  prompts: QuestionPrompt[],
  qaInteractions: unknown,
  localAnswers: Record<string, QaInteractionRecord>
): QuestionPrompt[] {
  return prompts.filter(
    (q) => findTurnEndAnswer(messageId, q, qaInteractions, localAnswers) === null
  );
}

/**
 * Builds an optimistic `QaInteractionRecord` for a mid-turn `PendingQuestionView`
 * submission or cancellation, matching server `resolve_pending_question` semantics.
 */
export function buildLocalQaRecord(
  pending: PendingQuestionView,
  selectedIds: string[],
  selectedLabels: string[],
  otherText: string | null,
  cancel: boolean,
  answeredAt = Math.floor(Date.now() / 1000)
): QaInteractionRecord {
  if (cancel) {
    return {
      request_id: pending.request_id,
      source: pending.source,
      prompt: pending.prompt,
      response: { status: "cancelled" },
      answered_at: answeredAt,
    };
  }
  const resolvedLabels =
    selectedLabels.length === 0 && selectedIds.length > 0
      ? selectedIds.map(
          (id) =>
            pending.prompt.options.find((o) => o.id === id)?.label ?? id
        )
      : selectedLabels;
  const trimmedOther = otherText?.trim() ?? "";
  return {
    request_id: pending.request_id,
    source: pending.source,
    prompt: pending.prompt,
    response: {
      status: "answered",
      selected_ids: selectedIds,
      selected_labels: resolvedLabels,
      other_text: trimmedOther.length > 0 ? trimmedOther : null,
    },
    answered_at: answeredAt,
  };
}

/**
 * Upserts a Q&A interaction record onto the matching active run by `request_id`.
 * Replaces an optimistic local entry in-place when the canonical server event arrives,
 * or returns `runs` unchanged when `runId` is not present.
 */
export function upsertRunQaInteraction(
  runs: readonly ActiveRunView[],
  runId: string,
  record: QaInteractionRecord
): ActiveRunView[] {
  const idx = runs.findIndex((r) => r.run_id === runId);
  if (idx < 0) return runs as ActiveRunView[];
  const run = runs[idx];
  const existing = run.qa_interactions ?? [];
  const recIdx = existing.findIndex((q) => q.request_id === record.request_id);
  const nextQa =
    recIdx >= 0
      ? existing.map((q, i) => (i === recIdx ? record : q))
      : [...existing, record];
  return runs.map((r, i) =>
    i === idx ? { ...r, qa_interactions: nextQa } : r
  );
}

/**
 * Combines persisted `meta.qa_interactions` on a message with any still-unpersisted
 * optimistic `localAnswers` entries for that message.
 */
export function messageQaInteractions(
  messageId: number,
  qaInteractions: unknown,
  localAnswers: Record<string, QaInteractionRecord>
): QaInteractionRecord[] {
  const persisted = Array.isArray(qaInteractions)
    ? (qaInteractions as QaInteractionRecord[])
    : [];
  const prefix = `${messageId}:`;
  const extras: QaInteractionRecord[] = [];
  for (const [key, rec] of Object.entries(localAnswers)) {
    if (!key.startsWith(prefix)) continue;
    if (findTurnEndAnswer(messageId, rec.prompt, persisted, {}) === null) {
      extras.push(rec);
    }
  }
  return extras.length > 0 ? [...persisted, ...extras] : persisted;
}

/**
 * True for invocations the user typed (not role handoffs or args0-generated follow-ups).
 * Mirrors the server's "latest human invocation" rule; a new one supersedes the thread's
 * earlier turn-end questions.
 */
export function isHumanInvocation(msg: Message): boolean {
  return (
    msg.kind === "invocation" &&
    msg.meta?.delegated_by_role == null &&
    !msg.content.startsWith("[args0 ")
  );
}

/** Unanswered turn-end questions recorded on a result message (`meta.questions`), if any. */
export function turnEndQuestionFromMessage(
  msg: Message
): TurnEndQuestionView | null {
  if (msg.kind !== "result") return null;
  const prompts = msg.meta?.questions;
  if (!Array.isArray(prompts) || prompts.length === 0) return null;
  const open = unansweredTurnEndQuestions(
    msg.id,
    prompts as QuestionPrompt[],
    msg.meta?.qa_interactions,
    {}
  );
  if (open.length === 0) return null;
  return {
    conversation_id: msg.conversation_id,
    message_id: msg.id,
    role: msg.role,
    question_ids: open.map((q) => q.id),
    created_at: msg.created_at,
  };
}

/**
 * Applies a streamed message event to the list of waiting turn-end questions. A new human
 * invocation clears its thread; a new result with unanswered questions is added; an update
 * re-evaluates (and drops once answered) an existing entry; a deletion drops it.
 */
export function applyTurnEndQuestionEvent(
  prev: readonly TurnEndQuestionView[],
  event: "created" | "updated" | "deleted",
  msg: Message | { id: number }
): TurnEndQuestionView[] {
  const rest = prev.filter((q) => q.message_id !== msg.id);
  if (event === "deleted") {
    return rest.length === prev.length ? (prev as TurnEndQuestionView[]) : rest;
  }
  const full = msg as Message;
  if (event === "updated" && rest.length === prev.length) {
    return prev as TurnEndQuestionView[];
  }
  let next = rest;
  if (event === "created" && isHumanInvocation(full)) {
    next = next.filter((q) => q.conversation_id !== full.conversation_id);
  }
  const entry = turnEndQuestionFromMessage(full);
  if (entry) next = [...next, entry];
  return next;
}
