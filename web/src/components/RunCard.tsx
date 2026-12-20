import { createMemo, createSignal, For, onCleanup, Show } from "solid-js";
import { PermissionBox } from "./PermissionBox";
import { Lamp } from "../ui";
import type {
  ActiveRunView,
  DelegationProposalPatch,
  PendingDelegationView,
  PendingPermissionView,
  PendingQuestionView,
  Role,
  RunnerNodeView,
} from "../types";
import {
  extractQuestionBlocksFromText,
  stripProtocolBlocks,
} from "../utils/markdown";
import { formatToolCachePill } from "../utils/sessionWarmth";
import DelegationCard from "./DelegationCard";
import TurnTimeline from "./TurnTimeline";
import QuestionCard, { QaProvenance } from "./QuestionCard";
import {
  formatBindingBadge,
  formatRoutingTooltip,
} from "../utils/roleRouting";
import { deriveRunSteps, stepsStateEquals } from "../utils/stepsTracker";
import StepsTracker from "./StepsTracker";

export default function RunCard(props: {
  run: ActiveRunView;
  permissions: PendingPermissionView[];
  questions: PendingQuestionView[];
  delegations: PendingDelegationView[];
  roles: Role[];
  runners: RunnerNodeView[];
  onCancel: (runId: string) => void;
  onRespondPermission: (
    requestId: string,
    optionId: string | null,
    cancel: boolean
  ) => void;
  onRespondQuestion: (
    requestId: string,
    selectedIds: string[],
    selectedLabels: string[],
    otherText: string | null,
    cancel: boolean
  ) => void;
  onRespondDelegation: (
    requestId: string,
    approve: boolean,
    patch?: DelegationProposalPatch,
    reason?: string
  ) => void;
}) {
  const [nowMs, setNowMs] = createSignal(Date.now());
  const tick = setInterval(() => setNowMs(Date.now()), 5000);
  onCleanup(() => clearInterval(tick));

  const toolInProgress = () =>
    props.run.tool_calls.some((t) => !t.finished_at_ms);
  const cachePill = () =>
    toolInProgress() ? formatToolCachePill(props.run, nowMs()) : null;

  const formatJson = (val: unknown): string => {
    if (val === null || val === undefined) return "";
    if (typeof val === "string") return val;
    try {
      return JSON.stringify(val, null, 2);
    } catch {
      return String(val);
    }
  };

  const stripOptions = createMemo(() => ({
    stripIncomplete: true,
    hasQuestions:
      props.questions.length > 0 ||
      extractQuestionBlocksFromText(props.run.text).length > 0,
    stripLedgerBlocks: true,
    forceAllProtocol: true,
  }));
  const cleanedText = createMemo(() =>
    stripProtocolBlocks(props.run.text, stripOptions())
  );
  const cleanSlice = (slice: string) =>
    stripProtocolBlocks(slice, stripOptions()).text;
  const steps = createMemo(() => deriveRunSteps(props.run), undefined, {
    equals: stepsStateEquals,
  });

  const pendingProtocolLabel = () => {
    switch (cleanedText().pendingProtocolTag) {
      case "args0-question":
        return "Preparing interactive question…";
      case "args0-verdict":
      case "verdict":
        return "Formatting verdict…";
      case "args0-delegate":
        return "Preparing role handoff…";
      case "args0-record":
      case "args0-citation":
      case "args0-knowledge":
        return "Recording to ledger…";
      default:
        return null;
    }
  };

  return (
    <article class="card run-card">
      <div class="card-meta run-hdr">
        <div class="run-hdr-left">
          <Lamp color="blue" on blink />
          <span class="role">@{props.run.role}</span>
          <span class="pill">{props.run.provider}</span>
          <Show when={formatBindingBadge(props.run.binding_id, props.run.tier)}>
            {(badge) => (
              <span
                class="pill tier-pill"
                title={formatRoutingTooltip(
                  props.run.selection_reason,
                  props.run.routing_warnings
                )}
              >
                {badge()}
              </span>
            )}
          </Show>
          <Show when={props.run.model}>
            {(m) => <span class="pill model-pill">{m()}</span>}
          </Show>
          <Show when={props.run.thinking_level}>
            {(t) => <span class="pill thinking-pill">think:{t()}</span>}
          </Show>
          <Show when={props.run.agent_mode}>
            {(am) => <span class="pill muted">mode:{am()}</span>}
          </Show>
          <span class="pill muted">{props.run.session_mode}</span>
          <span class="pill muted">{props.run.worktree}</span>
          <Show when={props.run.lease_mode === "read-only"}>
            <span
              class="pill muted"
              title="Shared read-only worktree lease (runs concurrently alongside active writers)"
            >
              lease:read-only
            </span>
          </Show>
          <Show
            when={
              props.run.lease_mode === "scoped" &&
              (props.run.write_paths?.length ?? 0) > 0
            }
          >
            <span
              class="pill ok-pill"
              title={`Scoped write lease: ${(props.run.write_paths ?? []).join(", ")}`}
            >
              scope:{(props.run.write_paths ?? []).slice(0, 2).join(", ")}
              {(props.run.write_paths?.length ?? 0) > 2
                ? ` +${(props.run.write_paths?.length ?? 0) - 2}`
                : ""}
            </span>
          </Show>
          <Show when={(props.run.waiting_on_runs?.length ?? 0) > 0}>
            <span
              class="pill warn-pill"
              title={`Queued on worktree lease held by: ${(props.run.waiting_on_runs ?? []).join(", ")}`}
            >
              waiting on lease ({props.run.waiting_on_runs?.length})
            </span>
          </Show>
          <Show when={props.run.runner_node && props.run.runner_node !== "local"}>
            {(rn) => <span class="pill model-pill">node:{rn()}</span>}
          </Show>
          <Show when={(props.run.delegation_depth ?? 0) > 0}>
            <span class="pill provenance-pill">
              ↳ from @{props.run.delegated_by_role ?? "agent"} · d
              {props.run.delegation_depth}
            </span>
          </Show>
          <Show when={props.run.cold_reviewer_enforced}>
            <span class="pill ok-pill">cold review</span>
          </Show>
          <Show when={cachePill()}>
            {(p) => (
              <span class={`warmth-pill ${p().tone}`} title={p().title}>
                {p().label}
              </span>
            )}
          </Show>
          <Show when={props.run.usage}>
            {(u) => (
              <span class="pill muted">
                {u().input_tokens}in / {u().output_tokens}out
              </span>
            )}
          </Show>
        </div>
        <button
          type="button"
          class="danger-btn"
          onClick={() => props.onCancel(props.run.run_id)}
        >
          Cancel
        </button>
      </div>

      <Show when={props.run.thinking.length > 0}>
        <details class="thinking-box">
          <summary>Thinking ({props.run.thinking.length} chars)</summary>
          <pre class="thinking-body">{props.run.thinking}</pre>
        </details>
      </Show>

      <TurnTimeline
        text={props.run.text}
        calls={props.run.tool_calls}
        live={true}
        clean={cleanSlice}
      />

      <StepsTracker state={steps()} />

      <QaProvenance interactions={props.run.qa_interactions} />

      <For each={props.permissions}>
        {(perm) => (
          <PermissionBox
            permission={perm}
            onRespond={props.onRespondPermission}
          />
        )}
      </For>

      <For each={props.questions}>
        {(q) => (
          <QuestionCard
            mode="live"
            prompt={q.prompt}
            role={q.role}
            source={q.source}
            onSubmit={(ids, labels, other) =>
              props.onRespondQuestion(q.request_id, ids, labels, other, false)
            }
            onCancel={() =>
              props.onRespondQuestion(q.request_id, [], [], null, true)
            }
          />
        )}
      </For>

      <For each={props.delegations}>
        {(del) => (
          <DelegationCard
            delegation={del}
            roles={props.roles}
            runners={props.runners}
            onRespond={props.onRespondDelegation}
          />
        )}
      </For>

      <Show
        when={
          cleanedText().text.length === 0 &&
          props.run.tool_calls.length === 0 &&
          props.questions.length === 0 &&
          !cleanedText().pendingProtocolTag &&
          cleanedText().strippedCount === 0
        }
      >
        <pre class="card-body muted">Waiting for agent response...</pre>
      </Show>

      <Show when={pendingProtocolLabel()}>
        {(label) => (
          <div class="pill muted run-preparing-pill">{label()}</div>
        )}
      </Show>
    </article>
  );
}
