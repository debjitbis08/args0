import { createEffect, createMemo, createSignal, on, Show } from "solid-js";
import {
  defaultStepsCollapsed,
  stepsHeaderHeadline,
  type ActiveStepsState,
} from "../utils/stepsTracker";
import StepChecklist, { StepsProgressBar } from "./StepChecklist";

export interface StepsTrackerProps {
  state: ActiveStepsState | null;
  conversationId: string;
  onJumpToMessage?: (messageId: number) => void;
}

/**
 * Persistent checklist docked at the bottom of the message stream so the user
 * can follow `update_steps` progress across the turn and when a turn pauses/ends.
 */
export default function StepsTracker(props: StepsTrackerProps) {
  const [userCollapsed, setUserCollapsed] = createSignal<boolean | null>(null);
  const [dismissedKeys, setDismissedKeys] = createSignal<Set<string>>(new Set());

  let lastRunId: string | null = null;
  createEffect(
    on(
      () => [props.conversationId, props.state?.runId ?? null] as const,
      ([cid, runId], prev) => {
        const prevCid = prev?.[0];
        if (cid !== prevCid) {
          lastRunId = runId;
          setUserCollapsed(null);
          return;
        }
        if (runId !== null && runId !== lastRunId) {
          lastRunId = runId;
          setUserCollapsed(null);
        }
      }
    )
  );

  const visibleState = createMemo(() => {
    const s = props.state;
    if (!s) return null;
    if (!s.live && dismissedKeys().has(s.key)) return null;
    return s;
  });

  const collapsed = (s: ActiveStepsState) =>
    userCollapsed() ?? defaultStepsCollapsed(s);

  return (
    <Show when={visibleState()}>
      {(s) => (
        <section
          class="steps-tracker"
          classList={{
            "steps-tracker-live": s().live,
            "steps-tracker-done": !s().live && s().summary.allComplete,
            "steps-tracker-failed": s().summary.failed > 0,
          }}
          aria-label="Agent steps"
        >
          <div class="steps-tracker-hdr">
            <button
              type="button"
              class="link-btn steps-tracker-toggle"
              aria-expanded={!collapsed(s())}
              onClick={() => setUserCollapsed(!collapsed(s()))}
            >
              <span>{collapsed(s()) ? "▸" : "▾"}</span>
              <Show
                when={s().live}
                fallback={
                  <Show
                    when={s().summary.allComplete}
                    fallback={
                      <Show
                        when={s().summary.failed > 0}
                        fallback={<span class="steps-hdr-icon idle">○</span>}
                      >
                        <span class="steps-hdr-icon failed">✕</span>
                      </Show>
                    }
                  >
                    <span class="steps-hdr-icon done">✓</span>
                  </Show>
                }
              >
                <span class="dot live" />
              </Show>
              <span>Steps</span>
              <span class="steps-tracker-count mono-small">
                {s().summary.done}/{s().summary.total}
              </span>
            </button>

            <StepsProgressBar summary={s().summary} />

            <span
              class="steps-tracker-headline"
              title={stepsHeaderHeadline(s())}
            >
              {stepsHeaderHeadline(s())}
            </span>

            <Show when={s().role}>
              {(role) => (
                <span class="steps-tracker-role muted">@{role()}</span>
              )}
            </Show>

            <div class="steps-tracker-actions">
              <Show when={s().messageId !== null && props.onJumpToMessage}>
                <button
                  type="button"
                  class="link-btn steps-tracker-ref"
                  title={`Jump to message #${s().messageId}`}
                  onClick={() => props.onJumpToMessage?.(s().messageId!)}
                >
                  #{s().messageId}
                </button>
              </Show>
              <Show when={!s().live}>
                <button
                  type="button"
                  class="link-btn steps-tracker-dismiss"
                  title="Dismiss steps"
                  aria-label="Dismiss steps"
                  onClick={() =>
                    setDismissedKeys((prev) => {
                      const next = new Set(prev);
                      next.add(s().key);
                      return next;
                    })
                  }
                >
                  ×
                </button>
              </Show>
            </div>
          </div>

          <Show when={!collapsed(s())}>
            <div class="steps-tracker-body">
              <StepChecklist
                steps={s().steps}
                summary={s().summary}
                live={s().live}
              />
            </div>
          </Show>
        </section>
      )}
    </Show>
  );
}
