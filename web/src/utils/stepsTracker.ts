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
  callIndex: number;
  startedAtMs: number;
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
      callIndex: i,
      startedAtMs: tc.started_at_ms ?? 0,
    };
  }
  return null;
}

/**
 * Derives the active thread's persistent checklist state from running turns
 * and, when idle or resuming, the newest persisted `result` message.
 */
export function deriveThreadSteps(
  conversationId: string,
  activeRuns: readonly ActiveRunView[],
  messages: readonly Message[]
): ActiveStepsState | null {
  const threadRuns = activeRuns.filter(
    (r) => r.conversation_id === conversationId
  );

  let bestRun: ActiveRunView | null = null;
  let bestMatch: LatestStepsMatch | null = null;
  let bestTime = -1;
  let bestRunIndex = -1;

  for (let i = 0; i < threadRuns.length; i++) {
    const run = threadRuns[i];
    const match = latestStepsCall(run.tool_calls);
    if (!match) continue;
    const candidateTime = match.startedAtMs || run.started_at || 0;
    if (
      !bestMatch ||
      candidateTime > bestTime ||
      (candidateTime === bestTime && i >= bestRunIndex)
    ) {
      bestRun = run;
      bestMatch = match;
      bestTime = candidateTime;
      bestRunIndex = i;
    }
  }

  if (bestRun && bestMatch) {
    if (bestMatch.steps.length === 0) return null;
    return {
      key: `run:${bestRun.run_id}:${bestMatch.callKey}`,
      steps: bestMatch.steps,
      summary: bestMatch.summary,
      live: true,
      role: bestRun.role || null,
      runId: bestRun.run_id,
      messageId: null,
    };
  }

  let latestResult: Message | null = null;
  for (let i = messages.length - 1; i >= 0; i--) {
    const m = messages[i];
    if (
      m.kind === "result" &&
      (!m.conversation_id || m.conversation_id === conversationId)
    ) {
      latestResult = m;
      break;
    }
  }
  if (!latestResult) return null;

  const toolCalls = Array.isArray(latestResult.meta?.tool_calls)
    ? (latestResult.meta.tool_calls as ToolCallState[])
    : [];
  const match = latestStepsCall(toolCalls);
  if (!match || match.steps.length === 0) return null;

  if (threadRuns.length > 0) {
    if (match.summary.allComplete) return null;
    if (
      latestResult.role &&
      !threadRuns.some(
        (r) => r.role.toLowerCase() === latestResult.role!.toLowerCase()
      )
    ) {
      return null;
    }
  }

  return {
    key: `msg:${latestResult.id}:${match.callKey}`,
    steps: match.steps,
    summary: match.summary,
    live: false,
    role: latestResult.role ?? null,
    runId: null,
    messageId: latestResult.id,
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
