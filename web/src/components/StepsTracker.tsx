import { createEffect, createMemo, createSignal, on, Show } from "solid-js";
import {
  defaultStepsCollapsed,
  stepsHeaderHeadline,
  type ActiveStepsState,
} from "../utils/stepsTracker";
import StepChecklist, { StepsProgressBar } from "./StepChecklist";
import { Lamp } from "../ui";
import ProgressCheckIcon from '@iconify-solid/mdi/progress-check';
import ProgressCloseIcon from '@iconify-solid/mdi/progress-close';
import ProgressClockIcon from '@iconify-solid/mdi/progress-clock';
import ChevronRightIcon from '@iconify-solid/mdi/chevron-right';
import ChevronDownIcon from '@iconify-solid/mdi/chevron-down';

export interface StepsTrackerProps {
  state: ActiveStepsState | null;
}

/** Persistent checklist attached to the run or result message that owns it. */
export default function StepsTracker(props: StepsTrackerProps) {
  const [userCollapsed, setUserCollapsed] = createSignal<boolean | null>(null);
  const [dismissedKeys, setDismissedKeys] = createSignal<Set<string>>(new Set());

  createEffect(
    on(
      () => props.state?.runId ?? null,
      (runId, previousRunId) => {
        if (runId !== null && runId !== previousRunId) {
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
              <span class="flex items-center">{collapsed(s()) ? (
                <ChevronRightIcon height="1em" />
              ) : (
                <ChevronDownIcon height="1em" />
              )}</span>
              <Show
                when={s().live && collapsed(s())}
                fallback={
                  <Show
                    when={s().summary.allComplete}
                    fallback={
                      <Show
                        when={s().summary.failed > 0}
                        fallback={<span class="steps-hdr-icon idle">
                          <ProgressClockIcon height="1em" />
                        </span>}
                      >
                        <span class="steps-hdr-icon failed">
                          <ProgressCloseIcon height="1em" />
                        </span>
                      </Show>
                    }
                  >
                    <span class="steps-hdr-icon done">
                      <ProgressCheckIcon height="1em" />
                    </span>
                  </Show>
                }
              >
                <Lamp color="blue" on blink />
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

            <Show when={!s().live}>
              <div class="steps-tracker-actions">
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
              </div>
            </Show>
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
