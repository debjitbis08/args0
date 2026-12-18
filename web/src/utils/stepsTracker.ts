import type { ActiveRunView, Message, ToolCallState } from "../types";
import {
  effectiveToolStatus,
  extractSteps,
  summarizeSteps,
  type StepItem,
  type StepsSummary,
} from "./toolFormat";

export interface ActiveStepsState {
  key: string;
  steps: StepItem[];
  summary: StepsSummary;
  live: boolean;
  role: string | null;
  runId: string | null;
  messageId: number | null;
}

export interface LatestStepsMatch {
  steps: StepItem[];
  summary: StepsSummary;
  callKey: string;
}

const SKIPPED_CALL_STATUSES = new Set([
  "failed",
  "error",
  "denied",
  "cancelled",
]);

/**
 * Finds the most recent valid (non-failed) steps tool call in a call list.
 * Includes explicit empty-array clears (`steps: []`) so callers know not to
 * fall back to earlier calls.
 */
export function latestStepsCall(
  calls: readonly ToolCallState[]
): LatestStepsMatch | null {
  for (let i = calls.length - 1; i >= 0; i--) {
    const tc = calls[i];
    const eff = effectiveToolStatus(tc).trim().toLowerCase();
    if (SKIPPED_CALL_STATUSES.has(eff)) continue;
    const steps = extractSteps(tc);
    if (steps === null) continue;
    return {
      steps,
      summary: summarizeSteps(steps),
      callKey: tc.tool_call_id || String(i),
    };
  }
  return null;
}

/** Derives the checklist owned by one executing run. */
export function deriveRunSteps(run: ActiveRunView): ActiveStepsState | null {
  const match = latestStepsCall(run.tool_calls);
  if (!match || match.steps.length === 0) return null;

  return {
    key: `run:${run.run_id}:${match.callKey}`,
    steps: match.steps,
    summary: match.summary,
    live: true,
    role: run.role || null,
    runId: run.run_id,
    messageId: null,
  };
}

/** Derives the checklist persisted on its originating result message. */
export function deriveMessageSteps(message: Message): ActiveStepsState | null {
  if (message.kind !== "result") return null;

  const toolCalls = Array.isArray(message.meta?.tool_calls)
    ? (message.meta.tool_calls as ToolCallState[])
    : [];
  const match = latestStepsCall(toolCalls);
  if (!match || match.steps.length === 0) return null;

  return {
    key: `msg:${message.id}:${match.callKey}`,
    steps: match.steps,
    summary: match.summary,
    live: false,
    role: message.role ?? null,
    runId: null,
    messageId: message.id,
  };
}

/** Structural equality check so streaming text deltas do not re-render unchanged steps. */
export function stepsStateEquals(
  a: ActiveStepsState | null,
  b: ActiveStepsState | null
): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  if (
    a.key !== b.key ||
    a.live !== b.live ||
    a.role !== b.role ||
    a.runId !== b.runId ||
    a.messageId !== b.messageId ||
    a.steps.length !== b.steps.length
  ) {
    return false;
  }
  for (let i = 0; i < a.steps.length; i++) {
    if (
      a.steps[i].title !== b.steps[i].title ||
      a.steps[i].status !== b.steps[i].status
    ) {
      return false;
    }
  }
  return true;
}

/** Completed idle checklists start collapsed so they stay out of the way until reopened. */
export function defaultStepsCollapsed(state: ActiveStepsState): boolean {
  return !state.live && state.summary.allComplete;
}

/** Short header headline summarizing the active, failed, completed, or next step. */
export function stepsHeaderHeadline(state: ActiveStepsState): string {
  const { summary, steps } = state;
  if (summary.active.length === 1) {
    return summary.active[0].title;
  }
  if (summary.active.length > 1) {
    return `${summary.active[0].title} (+${summary.active.length - 1} active)`;
  }
  if (summary.failed > 0) {
    const firstFailed = steps.find((s) => s.status === "failed");
    return firstFailed ? firstFailed.title : `${summary.failed} failed`;
  }
  if (summary.allComplete) {
    return summary.skipped > 0
      ? `All steps completed · ${summary.skipped} skipped`
      : "All steps completed";
  }
  const firstPending = steps.find((s) => s.status === "pending");
  return firstPending
    ? `Next: ${firstPending.title}`
    : `${summary.done}/${summary.total} done`;
}
