import { createMemo, createSignal, For, Show } from "solid-js";
import {
  formatProvider,
  type DelegationProposalPatch,
  type ModelTier,
  type PendingDelegationView,
  type Role,
  type RunnerNodeView,
  type SessionMode,
} from "../types";
import { effectiveRoleBindings } from "../utils/roleRouting";

function parseRefsText(raw: string): number[] {
  const out: number[] = [];
  for (const part of raw.split(/[\s,]+/)) {
    const clean = part.trim().replace(/^#/, "");
    if (!clean) continue;
    const n = Number(clean);
    if (Number.isInteger(n) && n > 0 && !out.includes(n)) {
      out.push(n);
    }
  }
  return out;
}

export default function DelegationCard(props: {
  delegation: PendingDelegationView;
  roles: Role[];
  runners: RunnerNodeView[];
  onRespond: (
    requestId: string,
    approve: boolean,
    patch?: DelegationProposalPatch,
    reason?: string
  ) => void;
}) {
  const [editing, setEditing] = createSignal(false);
  const [targetRole, setTargetRole] = createSignal(
    props.delegation.proposal.target_role
  );
  const [instruction, setInstruction] = createSignal(
    props.delegation.proposal.instruction
  );
  const [refsText, setRefsText] = createSignal(
    props.delegation.proposal.refs.map((r) => `#${r}`).join(" ")
  );
  const [mode, setMode] = createSignal<SessionMode>(
    props.delegation.effective_mode
  );
  const [runnerNode, setRunnerNode] = createSignal(
    props.delegation.proposal.runner_node ?? ""
  );
  const [tier, setTier] = createSignal<"" | ModelTier>(
    props.delegation.proposal.tier ?? ""
  );
  const [bindingId, setBindingId] = createSignal(
    props.delegation.proposal.binding_id ?? ""
  );
  const [awaitResult, setAwaitResult] = createSignal(
    props.delegation.proposal.await_result
  );
  const [rejectOpen, setRejectOpen] = createSignal(false);
  const [rejectReason, setRejectReason] = createSignal("");

  const selectedRoleObj = createMemo(() =>
    props.roles.find(
      (r) => r.name.toLowerCase() === targetRole().toLowerCase()
    )
  );

  const isColdLocked = createMemo(() => {
    const r = selectedRoleObj();
    if (!r) return props.delegation.cold_reviewer_enforced;
    return r.role_class === "reviewer" || r.default_mode === "fresh";
  });

  const handleApprove = () => {
    if (!editing()) {
      props.onRespond(props.delegation.request_id, true);
      return;
    }
    const patch: DelegationProposalPatch = {
      target_role: targetRole().trim() || props.delegation.proposal.target_role,
      instruction:
        instruction().trim() || props.delegation.proposal.instruction,
      refs: parseRefsText(refsText()),
      mode: isColdLocked() ? "fresh" : mode(),
      runner_node: runnerNode().trim(),
      tier: tier() || undefined,
      binding_id: bindingId().trim(),
      await_result:
        props.delegation.source === "mcp_delegate" ? awaitResult() : false,
    };
    props.onRespond(props.delegation.request_id, true, patch);
  };

  return (
    <div class="delegation-box">
      <div class="delegation-hdr">
        <div class="delegation-hdr-left">
          <span class="delegation-title">
            Handoff: @{props.delegation.from_role} → @
            {props.delegation.proposal.target_role}
          </span>
          <span class="pill model-pill">
            depth {props.delegation.delegation_depth}
          </span>
          <Show when={props.delegation.cold_reviewer_enforced}>
            <span class="pill ok-pill">cold review</span>
          </Show>
          <Show when={!props.delegation.cold_reviewer_enforced}>
            <span class="pill muted">{props.delegation.effective_mode}</span>
          </Show>
          <Show when={props.delegation.proposal.await_result}>
            <span class="pill running">awaiting result</span>
          </Show>
          <Show when={props.delegation.proposal.runner_node}>
            {(rn) => <span class="pill muted">node:{rn()}</span>}
          </Show>
          <Show when={props.delegation.proposal.tier}>
            {(t) => <span class="pill tier-pill">tier:{t()}</span>}
          </Show>
          <Show when={props.delegation.proposal.binding_id}>
            {(bid) => <span class="pill model-pill">model:{bid()}</span>}
          </Show>
        </div>
        <button
          type="button"
          class="link-btn"
          onClick={() => setEditing((v) => !v)}
        >
          {editing() ? "Close Edit" : "Edit Handoff"}
        </button>
      </div>

      <Show when={props.delegation.proposal.reason}>
        {(reason) => (
          <div class="delegation-reason muted">Reason: {reason()}</div>
        )}
      </Show>

      <Show when={props.delegation.proposal.refs.length > 0 && !editing()}>
        <div class="delegation-refs">
          <span class="muted">Scoped refs:</span>
          <For each={props.delegation.proposal.refs}>
            {(r) => <span class="pill">#{r}</span>}
          </For>
        </div>
      </Show>

      <Show
        when={editing()}
        fallback={
          <pre class="delegation-instr">
            {props.delegation.proposal.instruction}
          </pre>
        }
      >
        <div class="delegation-edit-grid">
          <label class="field">
            <span>Target Role</span>
            <select
              value={targetRole()}
              onChange={(e) => {
                const next = e.currentTarget.value;
                setTargetRole(next);
                const matched = props.roles.find(
                  (r) => r.name.toLowerCase() === next.toLowerCase()
                );
                if (
                  matched &&
                  (matched.role_class === "reviewer" ||
                    matched.default_mode === "fresh")
                ) {
                  setMode("fresh");
                }
              }}
            >
              <For each={props.roles}>
                {(r) => <option value={r.name}>@{r.name}</option>}
              </For>
            </select>
          </label>

          <label class="field">
            <span>
              Session Mode {isColdLocked() ? "(cold review locked)" : ""}
            </span>
            <select
              value={isColdLocked() ? "fresh" : mode()}
              disabled={isColdLocked()}
              onChange={(e) => setMode(e.currentTarget.value as SessionMode)}
            >
              <option value="fresh">fresh (cold)</option>
              <option value="continue">continue</option>
            </select>
          </label>

          <label class="field">
            <span>Runner Node</span>
            <select
              value={runnerNode()}
              onChange={(e) => setRunnerNode(e.currentTarget.value)}
            >
              <option value="">role default</option>
              <option value="local">local</option>
              <For each={props.runners.filter((rn) => !rn.is_local && rn.enabled)}>
                {(rn) => <option value={rn.id}>{rn.id}</option>}
              </For>
            </select>
          </label>

          <label class="field">
            <span>Tier Override</span>
            <select
              value={tier()}
              onChange={(e) =>
                setTier(e.currentTarget.value as "" | ModelTier)
              }
            >
              <option value="">role default</option>
              <option value="light">light</option>
              <option value="standard">standard</option>
              <option value="heavy">heavy</option>
            </select>
          </label>

          <label class="field">
            <span>Model Binding</span>
            <select
              value={bindingId()}
              onChange={(e) => setBindingId(e.currentTarget.value)}
            >
              <option value="">auto</option>
              <For
                each={
                  selectedRoleObj()
                    ? effectiveRoleBindings(selectedRoleObj()!)
                    : []
                }
              >
                {(b) => (
                  <option value={b.id}>
                    {b.id} ({b.tier} · {b.model || formatProvider(b.provider)})
                  </option>
                )}
              </For>
            </select>
          </label>

          <label class="field">
            <span>Cited #IDs</span>
            <input
              type="text"
              placeholder="#12 #14"
              value={refsText()}
              onInput={(e) => setRefsText(e.currentTarget.value)}
            />
          </label>

          <label class="field full-width">
            <span>Instruction</span>
            <textarea
              rows={3}
              value={instruction()}
              onInput={(e) => setInstruction(e.currentTarget.value)}
            />
          </label>

          <Show when={props.delegation.source === "mcp_delegate"}>
            <label class="checkbox-inline full-width">
              <input
                type="checkbox"
                checked={awaitResult()}
                onChange={(e) => setAwaitResult(e.currentTarget.checked)}
              />
              <span>Return child result to @{props.delegation.from_role}</span>
            </label>
          </Show>
        </div>
      </Show>

      <Show when={rejectOpen()}>
        <div class="question-other-row">
          <input
            type="text"
            class="question-other-input"
            placeholder="Optional rejection reason..."
            value={rejectReason()}
            onInput={(e) => setRejectReason(e.currentTarget.value)}
          />
          <button
            type="button"
            class="danger-btn compact-btn"
            onClick={() =>
              props.onRespond(
                props.delegation.request_id,
                false,
                undefined,
                rejectReason().trim() || undefined
              )
            }
          >
            Confirm Reject
          </button>
        </div>
      </Show>

      <div class="delegation-actions">
        <button type="button" class="primary" onClick={handleApprove}>
          Approve &amp; Dispatch
        </button>
        <button
          type="button"
          class="danger-btn"
          onClick={() => {
            if (!rejectOpen()) {
              setRejectOpen(true);
            } else {
              props.onRespond(
                props.delegation.request_id,
                false,
                undefined,
                rejectReason().trim() || undefined
              );
            }
          }}
        >
          Reject
        </button>
      </div>
    </div>
  );
}
