import { createSignal, For, Show } from "solid-js";
import type { QaInteractionRecord, QuestionPrompt } from "../types";
import MarkdownView from "./MarkdownView";

export function formatQaSummary(qa: QaInteractionRecord): string {
  if (qa.response.status === "cancelled") {
    return "Cancelled";
  }
  const parts: string[] = [];
  if (qa.response.selected_labels.length > 0) {
    parts.push(...qa.response.selected_labels);
  } else if (qa.response.selected_ids.length > 0) {
    parts.push(...qa.response.selected_ids);
  }
  if (qa.response.other_text?.trim()) {
    parts.push(qa.response.other_text.trim());
  }
  return parts.length > 0 ? parts.join(", ") : "Answered";
}

export function QaProvenance(props: {
  interactions?: readonly QaInteractionRecord[] | null;
}) {
  const items = () =>
    Array.isArray(props.interactions) ? props.interactions : [];
  return (
    <Show when={items().length > 0}>
      <div class="qa-provenance">
        <div class="qa-provenance-head">Answered Q&amp;A</div>
        <For each={items()}>
          {(qa) => (
            <div class="qa-provenance-item">
              <span class="qa-provenance-q">{qa.prompt.question}</span>
              <span class="qa-provenance-a">→ {formatQaSummary(qa)}</span>
            </div>
          )}
        </For>
      </div>
    </Show>
  );
}

export default function QuestionCard(props: {
  mode: "live" | "turn-end";
  prompt: QuestionPrompt;
  role?: string | null;
  source?: string;
  answered?: QaInteractionRecord | null;
  disabled?: boolean;
  onSubmit: (
    selectedIds: string[],
    selectedLabels: string[],
    otherText: string | null
  ) => void;
  onCancel?: () => void;
  onEditInComposer?: (prefill: string) => void;
}) {
  const [selectedIds, setSelectedIds] = createSignal<string[]>([]);
  const [otherText, setOtherText] = createSignal("");

  const isSelected = (id: string) => selectedIds().includes(id);

  const toggleOption = (id: string, label: string) => {
    if (props.disabled) return;
    if (!props.prompt.multi_select) {
      props.onSubmit([id], [label], otherText().trim() || null);
      return;
    }
    setSelectedIds((prev) =>
      prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id]
    );
  };

  const handleMultiSubmit = () => {
    if (props.disabled) return;
    const ids = selectedIds();
    const labels = ids.map(
      (id) =>
        props.prompt.options.find((o) => o.id === id)?.label ?? id
    );
    const other = otherText().trim() || null;
    if (ids.length === 0 && !other) return;
    props.onSubmit(ids, labels, other);
  };

  const handleOtherSubmit = (e: Event) => {
    e.preventDefault();
    if (props.disabled) return;
    const other = otherText().trim();
    if (!other && selectedIds().length === 0) return;
    const ids = selectedIds();
    const labels = ids.map(
      (id) =>
        props.prompt.options.find((o) => o.id === id)?.label ?? id
    );
    props.onSubmit(ids, labels, other || null);
  };

  const sourceLabel = () => {
    if (props.mode === "turn-end") return "quick reply";
    if (props.source === "acp_elicit") return "ACP prompt";
    return "ask_user";
  };

  return (
    <Show when={!props.answered}>
      <div class={`question-box ${props.mode === "turn-end" ? "turn-end" : ""}`}>
        <div class="question-hdr">
          <div class="question-hdr-left">
            <span class="question-title">
              <Show when={props.role} fallback="Agent Question">
                {(r) => `@${r()} asks`}
              </Show>
            </span>
            <span class="pill model-pill">{sourceLabel()}</span>
            <Show when={props.prompt.multi_select}>
              <span class="pill muted">multi-select</span>
            </Show>
          </div>
        <Show when={props.mode === "turn-end" && props.onEditInComposer}>
          <button
            type="button"
            class="link-btn"
            onClick={() => {
              const firstRec =
                props.prompt.options.find((o) => o.recommended)?.label ??
                props.prompt.options[0]?.label ??
                "";
              const cleanRole = props.role?.trim().replace(/^@+/, "");
              const rolePrefix = cleanRole ? `@${cleanRole} ` : "";
              props.onEditInComposer?.(
                `${rolePrefix}Regarding "${props.prompt.question}": ${firstRec}`
              );
            }}
          >
            Edit in composer
          </button>
        </Show>
      </div>

      <div class="question-text">
        <MarkdownView
          content={props.prompt.question}
          breaks={true}
          class="md-compact"
        />
      </div>

      <Show when={props.prompt.context}>
        {(ctx) => (
          <div class="question-context muted">
            <MarkdownView content={ctx()} breaks={true} class="md-compact" />
          </div>
        )}
      </Show>

      <Show when={props.prompt.options.length > 0}>
        <div class="question-options">
          <For each={props.prompt.options}>
            {(opt) => (
              <button
                type="button"
                disabled={props.disabled}
                class={`question-opt-btn ${opt.recommended ? "recommended" : ""} ${isSelected(opt.id) ? "selected" : ""}`}
                onClick={() => toggleOption(opt.id, opt.label)}
              >
                <div class="question-opt-top">
                  <span class="question-opt-label">
                    {props.prompt.multi_select
                      ? isSelected(opt.id)
                        ? "☑ "
                        : "☐ "
                      : ""}
                    {opt.label}
                  </span>
                  <Show when={opt.recommended}>
                    <span class="pill ok-pill">Recommended</span>
                  </Show>
                </div>
                <Show when={opt.description}>
                  {(desc) => (
                    <span class="question-opt-desc">
                      <MarkdownView
                        content={desc()}
                        breaks={true}
                        class="md-compact"
                      />
                    </span>
                  )}
                </Show>
              </button>
            )}
          </For>
        </div>
      </Show>

      <Show when={props.prompt.allow_other || props.prompt.options.length === 0}>
        <form class="question-other-row" onSubmit={handleOtherSubmit}>
          <input
            type="text"
            class="question-other-input"
            disabled={props.disabled}
            placeholder={
              props.prompt.other_placeholder ||
              (props.prompt.options.length > 0
                ? "Other / custom response..."
                : "Type your answer...")
            }
            value={otherText()}
            onInput={(e) => setOtherText(e.currentTarget.value)}
          />
          <button
            type="submit"
            class="primary compact-btn"
            disabled={
              props.disabled ||
              (!otherText().trim() && selectedIds().length === 0)
            }
          >
            {props.prompt.multi_select ? "Submit" : "Send"}
          </button>
        </form>
      </Show>

      <Show
        when={
          props.prompt.multi_select &&
          !props.prompt.allow_other &&
          props.prompt.options.length > 0
        }
      >
        <div class="question-actions-row">
          <button
            type="button"
            class="primary compact-btn"
            disabled={props.disabled || selectedIds().length === 0}
            onClick={handleMultiSubmit}
          >
            Submit Selection ({selectedIds().length})
          </button>
        </div>
      </Show>

      <Show when={props.mode === "live" && props.onCancel}>
        <div class="question-actions-row">
          <button
            type="button"
            class="danger-btn compact-btn"
            disabled={props.disabled}
            onClick={() => props.onCancel?.()}
          >
            Cancel / Dismiss
          </button>
        </div>
      </Show>
      </div>
    </Show>
  );
}
