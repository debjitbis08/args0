import { For, Show } from "solid-js";
import type { StepItem, StepsSummary, StepStatus } from "../utils/toolFormat";

const STATUS_META: Record<StepStatus, { glyph: string; label: string }> = {
  done: { glyph: "✓", label: "done" },
  in_progress: { glyph: "●", label: "in progress" },
  pending: { glyph: "○", label: "pending" },
  skipped: { glyph: "–", label: "skipped" },
  failed: { glyph: "✕", label: "failed" },
};

function pct(count: number, total: number): string {
  if (total <= 0 || count <= 0) return "0%";
  return `${(count / total) * 100}%`;
}

/** Compact multi-segment progress bar matching step status colors. */
export function StepsProgressBar(props: { summary: StepsSummary }) {
  return (
    <div
      class="steps-progress-bar"
      role="progressbar"
      aria-label="Steps progress"
      aria-valuenow={props.summary.done}
      aria-valuemin={0}
      aria-valuemax={props.summary.total}
    >
      <Show when={props.summary.done > 0}>
        <span
          class="steps-progress-seg steps-progress-done"
          style={{ width: pct(props.summary.done, props.summary.total) }}
        />
      </Show>
      <Show when={props.summary.inProgress > 0}>
        <span
          class="steps-progress-seg steps-progress-in_progress"
          style={{ width: pct(props.summary.inProgress, props.summary.total) }}
        />
      </Show>
      <Show when={props.summary.failed > 0}>
        <span
          class="steps-progress-seg steps-progress-failed"
          style={{ width: pct(props.summary.failed, props.summary.total) }}
        />
      </Show>
      <Show when={props.summary.skipped > 0}>
        <span
          class="steps-progress-seg steps-progress-skipped"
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
        <ol
          class="steps-list"
          classList={{ "steps-list-compact": Boolean(props.compact) }}
        >
          <For each={props.steps}>
            {(step) => {
              const meta = () => STATUS_META[step.status];
              const label = () =>
                step.status === "in_progress" && props.live
                  ? "running"
                  : meta().label;
              const tagText = () => {
                switch (step.status) {
                  case "in_progress":
                    return props.live ? "running" : "in progress";
                  case "failed":
                    return "failed";
                  case "skipped":
                    return "skipped";
                  default:
                    return null;
                }
              };
              return (
                <li class={`step-row step-status-${step.status}`}>
                  <span
                    class="step-icon"
                    classList={{
                      "step-icon-live":
                        Boolean(props.live) && step.status === "in_progress",
                    }}
                    title={label()}
                    aria-label={label()}
                  >
                    {meta().glyph}
                  </span>
                  <span class="step-title">{step.title}</span>
                  <Show when={tagText()}>
                    {(tag) => (
                      <span class={`step-tag step-tag-${step.status}`}>
                        {tag()}
                      </span>
                    )}
                  </Show>
                </li>
              );
            }}
          </For>
        </ol>
      </Show>
    </>
  );
}
