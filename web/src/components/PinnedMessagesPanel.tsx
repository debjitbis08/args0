import { createSignal, For, Show } from "solid-js";
import type { Message } from "../types";
import { resolveMessageDisplay } from "../utils/markdown";
import MarkdownView from "./MarkdownView";

export interface PinnedMessagesPanelProps {
  messages: readonly Message[];
  loadedMessageIds: ReadonlySet<number>;
  pinningIds: ReadonlySet<number>;
  onJump: (messageId: number) => void;
  onCite: (messageId: number) => void;
  onUnpin: (message: Message) => void;
}

export default function PinnedMessagesPanel(props: PinnedMessagesPanelProps) {
  const [expandedIds, setExpandedIds] = createSignal<Set<number>>(new Set());

  const toggleExpanded = (id: number) => {
    setExpandedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  return (
    <Show
      when={props.messages.length > 0}
      fallback={
        <p class="muted side-empty">
          No pinned messages in this thread yet. Click the pin icon on any
          message to keep it here.
        </p>
      }
    >
      <div class="pinned-msg-list">
        <For each={props.messages}>
          {(m) => {
            const title = () =>
              typeof m.meta?.title === "string" ? m.meta.title.trim() : "";
            const body = () =>
              resolveMessageDisplay(m).content.trim() ||
              m.verdict?.summary?.trim() ||
              m.verdict?.reasoning?.trim() ||
              "";
            const isLong = () => {
              const text = body();
              return text.length > 320 || text.split("\n").length > 6;
            };
            const isExpanded = () => expandedIds().has(m.id);

            return (
              <article class="pinned-msg-card">
                <div class="pinned-msg-hdr">
                  <div class="pinned-msg-meta">
                    <button
                      type="button"
                      class="id-btn"
                      title={`Insert #${m.id} reference`}
                      onClick={() => props.onCite(m.id)}
                    >
                      #{m.id}
                    </button>
                    <span class="kind">{m.kind}</span>
                    <Show when={m.role}>
                      <span class="role">@{m.role}</span>
                    </Show>
                    <Show when={title()}>
                      <strong class="pinned-msg-title">{title()}</strong>
                    </Show>
                  </div>
                  <div class="pinned-msg-actions">
                    <Show when={props.loadedMessageIds.has(m.id)}>
                      <button
                        type="button"
                        class="pinned-msg-action-btn"
                        title={`Jump to #${m.id} in stream`}
                        onClick={() => props.onJump(m.id)}
                      >
                        Jump
                      </button>
                    </Show>
                    <button
                      type="button"
                      class="pinned-msg-action-btn"
                      title={`Unpin #${m.id}`}
                      aria-label={`Unpin message #${m.id}`}
                      disabled={props.pinningIds.has(m.id)}
                      onClick={() => props.onUnpin(m)}
                    >
                      Unpin
                    </button>
                  </div>
                </div>
                <Show
                  when={body().length > 0}
                  fallback={
                    <p class="muted pinned-msg-empty-body">No text content</p>
                  }
                >
                  <div
                    class={`pinned-msg-body ${
                      isLong() && !isExpanded() ? "is-clamped" : ""
                    }`}
                  >
                    <MarkdownView content={body()} breaks={true} />
                  </div>
                  <Show when={isLong()}>
                    <button
                      type="button"
                      class="link-btn pinned-msg-more-btn"
                      onClick={() => toggleExpanded(m.id)}
                    >
                      {isExpanded() ? "Show less" : "Show more"}
                    </button>
                  </Show>
                </Show>
              </article>
            );
          }}
        </For>
      </div>
    </Show>
  );
}
