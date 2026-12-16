import type { QaInteractionRecord, QuestionPrompt } from "../types";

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
