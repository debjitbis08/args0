import { For, Show, createSignal } from "solid-js";
import type { QueuedMessageView } from "../types";

/**
 * Messages sent while their dispatch path was busy. A message addressed to the running role is
 * handed to the agent at its next args0 tool call ("steer"); anything not picked up runs
 * one at a time, in order, once no foreground turn or earlier message blocks it. A delegated
 * child only holds messages for its own role. Until then each can be edited, switched between
 * steer / next turn, cancelled, or sent now.
 */
export default function QueuedMessages(props: {
  items: QueuedMessageView[];
  onUpdate: (id: string, content: string) => void;
  onCancel: (id: string) => void;
  onSendNow: (id: string) => void;
  onSetDelivery: (id: string, deliverMidTurn: boolean) => void;
}) {
  const [editingId, setEditingId] = createSignal<string | null>(null);
  const [editText, setEditText] = createSignal("");

  const startEdit = (item: QueuedMessageView) => {
    setEditingId(item.id);
    setEditText(item.content);
  };
  const saveEdit = (id: string) => {
    const text = editText().trim();
    if (!text) return;
    props.onUpdate(id, text);
    setEditingId(null);
  };

  return (
    <Show when={props.items.length > 0}>
      <div class="queued-messages" aria-label="Queued messages">
        <div class="queued-hdr">
          <span class="queued-title">Queued ({props.items.length})</span>
          <span class="muted">
            Steer: handed to the running agent at its next args0 tool call. Otherwise
            runs in order once the current turn finishes.
          </span>
        </div>
        <For each={props.items}>
          {(item, i) => (
            <div class="queued-item">
              <span class="queued-pos mono-small">{i() + 1}</span>
              <Show
                when={editingId() === item.id}
                fallback={
                  <span class="queued-content" title={item.content}>
                    {item.content || (item.attachments?.length ? "(attachments)" : "")}
                    <Show when={(item.attachments?.length ?? 0) > 0}>
                      <span
                        class="pill muted queued-att-pill"
                        title={(item.attachments ?? []).map((a) => a.filename).join(", ")}
                      >
                        📎 {item.attachments?.length}
                      </span>
                    </Show>
                  </span>
                }
              >
                <textarea
                  class="queued-edit"
                  rows={2}
                  value={editText()}
                  ref={(el) => queueMicrotask(() => el.focus())}
                  onInput={(e) => setEditText(e.currentTarget.value)}
                  onKeyDown={(e) => {
                    if ((e.ctrlKey || e.metaKey) && e.key === "Enter") {
                      e.preventDefault();
                      saveEdit(item.id);
                    } else if (e.key === "Escape") {
                      e.preventDefault();
                      setEditingId(null);
                    }
                  }}
                />
              </Show>
              <div class="queued-actions">
                <Show
                  when={editingId() === item.id}
                  fallback={
                    <>
                      <button
                        type="button"
                        class={`queued-mode ${item.deliver_mid_turn && !(item.attachments?.length) ? "steer" : ""}`}
                        disabled={Boolean(item.attachments?.length)}
                        title={
                          item.attachments?.length
                            ? "Messages with attachments always run as their own turn so images and staged files are delivered properly."
                            : item.deliver_mid_turn
                              ? "Steer: delivered into the running turn of this role at its next args0 tool call (only if the message targets that one role, with no mode/node override). Click to run it as its own next turn instead."
                              : "Next turn: runs as its own turn when the thread is idle. Click to allow delivering it into the running turn."
                        }
                        aria-pressed={item.deliver_mid_turn && !item.attachments?.length}
                        onClick={() => {
                          if (!item.attachments?.length) {
                            props.onSetDelivery(item.id, !item.deliver_mid_turn);
                          }
                        }}
                      >
                        {item.deliver_mid_turn && !item.attachments?.length ? "↪ steer" : "⏭ next turn"}
                      </button>
                      <button
                        type="button"
                        class="link-btn"
                        title="Edit this queued message"
                        onClick={() => startEdit(item)}
                      >
                        Edit
                      </button>
                      <button
                        type="button"
                        class="link-btn"
                        title="Dispatch now without waiting for the queue (still waits for the worktree/session lock; cancel the running turn to start it immediately)"
                        onClick={() => props.onSendNow(item.id)}
                      >
                        Send now
                      </button>
                      <button
                        type="button"
                        class="link-btn"
                        title="Remove from queue"
                        aria-label="Remove from queue"
                        onClick={() => props.onCancel(item.id)}
                      >
                        ×
                      </button>
                    </>
                  }
                >
                  <button
                    type="button"
                    class="link-btn"
                    disabled={!editText().trim()}
                    onClick={() => saveEdit(item.id)}
                  >
                    Save
                  </button>
                  <button type="button" class="link-btn" onClick={() => setEditingId(null)}>
                    Cancel
                  </button>
                </Show>
              </div>
            </div>
          )}
        </For>
      </div>
    </Show>
  );
}
