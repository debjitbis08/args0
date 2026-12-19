import { Steps as ArkSteps } from "@ark-ui/solid/steps";
import { For, Show } from "solid-js";
import { Lamp, type LampColor } from "../ui";
import type { StepItem, StepsSummary, StepStatus } from "../utils/toolFormat";

const STATUS_META: Record<
  StepStatus,
  { color: LampColor; on: boolean; label: string }
> = {
  done: { color: "green", on: true, label: "done" },
  in_progress: { color: "amber", on: true, label: "in progress" },
  pending: { color: "neutral", on: false, label: "waiting" },
  skipped: { color: "neutral", on: false, label: "skipped" },
  failed: { color: "red", on: true, label: "failed" },
};

function pct(count: number, total: number): string {
  if (total <= 0 || count <= 0) return "0%";
  return `${(count / total) * 100}%`;
}

/** Compact multi-segment progress bar matching step status colors. */
export function StepsProgressBar(props: { summary: StepsSummary }) {
  return (
    <div
      class="ui-progress-track steps-progress-bar"
      role="progressbar"
      aria-label="Steps progress"
      aria-valuenow={props.summary.done}
      aria-valuemin={0}
      aria-valuemax={props.summary.total}
    >
      <Show when={props.summary.done > 0}>
        <span
          class="ui-progress-fill steps-progress-seg steps-progress-done"
          style={{ width: pct(props.summary.done, props.summary.total) }}
        />
      </Show>
      <Show when={props.summary.inProgress > 0}>
        <span
          class="ui-progress-fill steps-progress-seg steps-progress-in_progress"
          style={{ width: pct(props.summary.inProgress, props.summary.total) }}
        />
      </Show>
      <Show when={props.summary.failed > 0}>
        <span
          class="ui-progress-fill steps-progress-seg steps-progress-failed"
          style={{ width: pct(props.summary.failed, props.summary.total) }}
        />
      </Show>
      <Show when={props.summary.skipped > 0}>
        <span
          class="ui-progress-fill steps-progress-seg steps-progress-skipped"
          style={{ width: pct(props.summary.skipped, props.summary.total) }}
        />
      </Show>
    </div>
  );
}

/** Styled ordered checklist used in expanded `update_steps` tool calls and StepsTracker. */
export default function StepChecklist(props: {
  steps: StepItem[];
  summary: StepsSummary;
  live?: boolean;
  compact?: boolean;
  showProgressHeader?: boolean;
}) {
  const activeStepIndex = () => {
    const inProg = props.steps.findIndex((s) => s.status === "in_progress");
    if (inProg >= 0) return inProg;
    const firstIncomplete = props.steps.findIndex(
      (s) => s.status !== "done" && s.status !== "skipped",
    );
    return firstIncomplete >= 0 ? firstIncomplete : props.steps.length;
  };

  return (
    <>
      <Show when={props.showProgressHeader && props.steps.length > 0}>
        <div class="steps-detail-hdr">
          <span class="mono-small">
            {props.summary.done}/{props.summary.total} done
          </span>
          <StepsProgressBar summary={props.summary} />
          <Show when={props.summary.failed > 0}>
            <span class="steps-detail-meta steps-detail-failed">
              {props.summary.failed} failed
            </span>
          </Show>
          <Show when={props.summary.skipped > 0}>
            <span class="steps-detail-meta muted">
              {props.summary.skipped} skipped
            </span>
          </Show>
        </div>
      </Show>

      <Show
        when={props.steps.length > 0}
        fallback={<div class="steps-empty muted">Checklist cleared</div>}
      >
        <ArkSteps.Root
          count={props.steps.length}
          step={activeStepIndex()}
          orientation="vertical"
          class="ui-steps-root steps-list"
          classList={{ "steps-list-compact": Boolean(props.compact) }}
        >
          <ArkSteps.List class="ui-steps-list">
            <For each={props.steps}>
              {(step, index) => {
                const meta = () => STATUS_META[step.status];
                const label = () =>
                  step.status === "in_progress" && props.live
                    ? "running"
                    : meta().label;
                const tagText = () => {
                  switch (step.status) {
                    case "done":
                      return "DONE";
                    case "in_progress":
                      return props.live ? "RUNNING" : "IN PROGRESS";
                    case "failed":
                      return "FAILED";
                    case "skipped":
                      return "SKIPPED";
                    default:
                      return null;
                  }
                };
                const isLast = () => index() === props.steps.length - 1;
                return (
                  <ArkSteps.Item
                    index={index()}
                    class={`ui-steps-item step-row step-status-${step.status}`}
                    data-status={step.status}
                  >
                    <div class="ui-steps-rail">
                      <ArkSteps.Indicator
                        class="ui-steps-indicator"
                        title={label()}
                        aria-label={label()}
                      >
                        <Lamp
                          color={meta().color}
                          on={meta().on}
                          blink={
                            Boolean(props.live) && step.status === "in_progress"
                          }
                        />
                      </ArkSteps.Indicator>
                      <Show when={!isLast()}>
                        <ArkSteps.Separator class="ui-steps-separator" />
                      </Show>
                    </div>
                    <div class="ui-steps-body">
                      <span class="step-title">{step.title}</span>
                      <Show when={tagText()}>
                        {(tag) => (
                          <span class={`step-tag step-tag-${step.status}`}>
                            {tag()}
                          </span>
                        )}
                      </Show>
                    </div>
                  </ArkSteps.Item>
                );
              }}
            </For>
          </ArkSteps.List>
        </ArkSteps.Root>
      </Show>
    </>
  );
}
