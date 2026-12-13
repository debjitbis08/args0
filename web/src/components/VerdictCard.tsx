import { For, Show } from "solid-js";
import type { Verdict, VerdictKind } from "../types";
import MarkdownView from "./MarkdownView";

export function verdictLabel(kind: VerdictKind): string {
  switch (kind) {
    case "confirmed":
      return "Confirmed";
    case "artifact":
      return "Artifact";
    case "needs-this-null":
      return "Needs This Null";
    case "inconclusive":
      return "Inconclusive";
  }
}

export function VerdictBadge(props: { kind: VerdictKind }) {
  return (
    <span class={`verdict-badge verdict-${props.kind}`}>
      {verdictLabel(props.kind)}
    </span>
  );
}

export default function VerdictCard(props: {
  verdict: Verdict;
  role?: string | null;
  messageId?: number;
  refs?: number[];
  compact?: boolean;
  onCiteId?: (id: number) => void;
}) {
  const hasDetails = () =>
    Boolean(
      props.verdict.null_test.trim() ||
        props.verdict.null_result.trim() ||
        props.verdict.evidence.trim() ||
        props.verdict.reasoning.trim()
    );

  const Body = () => (
    <dl class="verdict-grid">
      <Show when={props.verdict.null_test.trim()}>
        <div class="verdict-row">
          <dt>Null Test</dt>
          <dd>
            <MarkdownView
              content={props.verdict.null_test}
              breaks={true}
              class="md-compact"
            />
          </dd>
        </div>
      </Show>
      <Show when={props.verdict.null_result.trim()}>
        <div class="verdict-row">
          <dt>Null Result</dt>
          <dd>
            <MarkdownView
              content={props.verdict.null_result}
              breaks={true}
              class="md-compact"
            />
          </dd>
        </div>
      </Show>
      <Show when={props.verdict.evidence.trim()}>
        <div class="verdict-row">
          <dt>Evidence</dt>
          <dd>
            <MarkdownView
              content={props.verdict.evidence}
              breaks={true}
              class="md-compact"
            />
          </dd>
        </div>
      </Show>
      <Show when={props.verdict.reasoning.trim()}>
        <div class="verdict-row">
          <dt>Reasoning</dt>
          <dd>
            <MarkdownView
              content={props.verdict.reasoning}
              breaks={true}
              class="md-compact"
            />
          </dd>
        </div>
      </Show>
    </dl>
  );

  return (
    <div class={`verdict-card verdict-box-${props.verdict.verdict}`}>
      <div class="verdict-hdr">
        <div class="verdict-hdr-left">
          <VerdictBadge kind={props.verdict.verdict} />
          <Show when={props.messageId}>
            {(id) => (
              <button
                type="button"
                class="id-btn"
                onClick={() => props.onCiteId?.(id())}
              >
                #{id()}
              </button>
            )}
          </Show>
          <Show when={props.role}>{(r) => <span class="role">@{r()}</span>}</Show>
        </div>
        <Show when={(props.refs ?? []).length > 0}>
          <div class="verdict-refs">
            <For each={props.refs}>
              {(refId) => (
                <button
                  type="button"
                  class="id-btn"
                  title={`Cite #${refId}`}
                  onClick={() => props.onCiteId?.(refId)}
                >
                  #{refId}
                </button>
              )}
            </For>
          </div>
        </Show>
      </div>

      <Show when={hasDetails()}>
        <Show
          when={!props.compact}
          fallback={
            <details class="verdict-details">
              <summary>Verdict details</summary>
              <Body />
            </details>
          }
        >
          <Body />
        </Show>
      </Show>
    </div>
  );
}
