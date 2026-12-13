import { For, Show } from "solid-js";
import type { ActiveRunView, PendingPermissionView } from "../types";

export default function RunCard(props: {
  run: ActiveRunView;
  permissions: PendingPermissionView[];
  onCancel: (runId: string) => void;
  onRespondPermission: (
    requestId: string,
    optionId: string | null,
    cancel: boolean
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

      <pre class="card-body">
        {props.run.text || "Waiting for agent response..."}
      </pre>
    </article>
  );
}
