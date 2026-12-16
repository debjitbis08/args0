import { For, Show } from "solid-js";
import type { PendingPermissionView } from "../types";

const formatJson = (val: unknown): string => {
  if (val === null || val === undefined) return "";
  if (typeof val === "string") return val;
  try {
    return JSON.stringify(val, null, 2);
  } catch {
    return String(val);
  }
};

/** A pending tool-permission prompt (agent CLI request or args0 approval such as job_run). */
export function PermissionBox(props: {
  permission: PendingPermissionView;
  /** Shown for prompts that outlived their turn (e.g. background job_run approvals). */
  detached?: boolean;
  onRespond: (
    requestId: string,
    optionId: string | null,
    cancel: boolean
  ) => void;
}) {
  const perm = () => props.permission;
  return (
    <div class="perm-box">
      <div class="perm-title">
        Permission requested by @{perm().role}
        <Show when={props.detached}>
          <span class="muted"> · turn ended; approving runs it in the background</span>
        </Show>
      </div>
      <Show when={perm().tool_call}>
        <pre class="tool-io">{formatJson(perm().tool_call)}</pre>
      </Show>
      <div class="perm-actions">
        <For each={perm().options}>
          {(opt) => (
            <button
              type="button"
              class={opt.kind.startsWith("allow") ? "primary" : "secondary"}
              onClick={() =>
                props.onRespond(perm().request_id, opt.option_id, false)
              }
            >
              {opt.name}
            </button>
          )}
        </For>
        <button
          type="button"
          class="danger-btn"
          onClick={() => props.onRespond(perm().request_id, null, true)}
        >
          Deny / Cancel
        </button>
      </div>
    </div>
  );
}
