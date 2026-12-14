import {
  createEffect,
  createMemo,
  createSignal,
  For,
  onCleanup,
  Show,
} from "solid-js";
import type {
  ActiveRunView,
  DelegationProposalPatch,
  PendingDelegationView,
  PendingPermissionView,
  PendingQuestionView,
  Role,
  RunnerNodeView,
  ToolCallState,
} from "../types";
import {
  extractQuestionBlocksFromText,
  stripProtocolBlocks,
} from "../utils/markdown";
import {
  formatDurationMs,
  isTerminalToolStatus,
  toolCallElapsedMs,
} from "../utils/duration";
import DelegationCard from "./DelegationCard";
import MarkdownView from "./MarkdownView";
import QuestionCard from "./QuestionCard";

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
  const formatJson = (val: unknown): string => {
    if (val === null || val === undefined) return "";
    if (typeof val === "string") return val;
    try {
      return JSON.stringify(val, null, 2);
    } catch {
      return String(val);
    }
  };

  const isToolRunning = (tc: ToolCallState) =>
    tc.finished_at_ms == null && !isTerminalToolStatus(tc.status);

  // Live elapsed timer: tick only while some tool call is still running.
  const [now, setNow] = createSignal(Date.now());
  const hasRunningTool = createMemo(() =>
    props.run.tool_calls.some(isToolRunning)
  );
  createEffect(() => {
    if (!hasRunningTool()) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 250);
    onCleanup(() => clearInterval(timer));
  });

  const cleanedText = createMemo(() => {
    const hasQuestions =
      props.questions.length > 0 ||
      extractQuestionBlocksFromText(props.run.text).length > 0;
    return stripProtocolBlocks(props.run.text, {
      stripIncomplete: true,
      hasQuestions,
      stripLedgerBlocks: true,
      forceAllProtocol: true,
    });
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
          <span class="dot live" />
          <span class="role">@{props.run.role}</span>
          <span class="pill">{props.run.provider}</span>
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

      <Show when={props.run.tool_calls.length > 0}>
        <div class="tool-list">
          <For each={props.run.tool_calls}>
            {(tc) => (
              <details class="tool-item">
                <summary class="tool-summary">
                  <span class={`tool-status status-${tc.status}`}>
                    {tc.status}
                  </span>
                  <span class="tool-title">{tc.title}</span>
                  <Show when={tc.kind}>
                    <span class="pill muted">{tc.kind}</span>
                  </Show>
                  <Show when={toolCallElapsedMs(tc, now()) !== null}>
                    <span
                      class="tool-duration"
                      classList={{ "tool-duration-live": isToolRunning(tc) }}
                    >
                      {formatDurationMs(toolCallElapsedMs(tc, now()) ?? 0)}
                    </span>
                  </Show>
                </summary>
                <Show when={tc.input !== null && tc.input !== undefined}>
                  <pre class="tool-io">in: {formatJson(tc.input)}</pre>
                </Show>
                <Show when={tc.output !== null && tc.output !== undefined}>
                  <pre class="tool-io">out: {formatJson(tc.output)}</pre>
                </Show>
              </details>
            )}
          </For>
        </div>
      </Show>

      <For each={props.permissions}>
        {(perm) => (
          <div class="perm-box">
            <div class="perm-title">
              Permission requested by @{perm.role}
            </div>
            <Show when={perm.tool_call}>
              <pre class="tool-io">{formatJson(perm.tool_call)}</pre>
            </Show>
            <div class="perm-actions">
              <For each={perm.options}>
                {(opt) => (
                  <button
                    type="button"
                    class={
                      opt.kind.startsWith("allow") ? "primary" : "secondary"
                    }
                    onClick={() =>
                      props.onRespondPermission(
                        perm.request_id,
                        opt.option_id,
                        false
                      )
                    }
                  >
                    {opt.name}
                  </button>
                )}
              </For>
              <button
                type="button"
                class="danger-btn"
                onClick={() =>
                  props.onRespondPermission(perm.request_id, null, true)
                }
              >
                Deny / Cancel
              </button>
            </div>
          </div>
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
        when={cleanedText().text.length > 0}
        fallback={
          <Show
            when={
              props.questions.length === 0 &&
              !cleanedText().pendingProtocolTag &&
              cleanedText().strippedCount === 0
            }
          >
            <pre class="card-body muted">Waiting for agent response...</pre>
          </Show>
        }
      >
        <MarkdownView content={cleanedText().text} breaks={true} />
      </Show>

      <Show when={pendingProtocolLabel()}>
        {(label) => (
          <div class="pill muted run-preparing-pill">{label()}</div>
        )}
      </Show>
    </article>
  );
}
