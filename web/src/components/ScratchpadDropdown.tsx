import {
  createEffect,
  createMemo,
  createSignal,
  For,
  onCleanup,
  onMount,
  Show,
} from "solid-js";
import type { ScratchpadItem } from "../types";
import {
  formatScratchpadThreadText,
  pruneSelectedIds,
  sortScratchpadItems,
} from "../utils/scratchpad";

export interface ScratchpadDropdownProps {
  /** Creates a new thread with `text` pre-populated in the composer. Returns true if created. */
  onStartThread: (text: string) => Promise<boolean>;
  /** True while a thread creation is already in flight. */
  creatingThread?: boolean;
  /** Render inline (e.g. inside the right drawer) without a trigger button or popover chrome. */
  inline?: boolean;
  /** Called whenever the total note count changes. */
  onCountChange?: (count: number) => void;
  /** Called after successfully starting a thread from note(s) in inline mode. */
  onAfterStartThread?: () => void;
}

export default function ScratchpadDropdown(props: ScratchpadDropdownProps) {
  const [open, setOpen] = createSignal(false);
  const [items, setItems] = createSignal<ScratchpadItem[]>([]);
  const [selectedIds, setSelectedIds] = createSignal<Set<string>>(new Set());
  const [loading, setLoading] = createSignal(false);
  const [submitting, setSubmitting] = createSignal(false);
  const [startingId, setStartingId] = createSignal<string | null>(null);
  const [startingSelected, setStartingSelected] = createSignal(false);
  const [newText, setNewText] = createSignal("");
  const [editingId, setEditingId] = createSignal<string | null>(null);
  const [editingText, setEditingText] = createSignal("");
  const [error, setError] = createSignal<string | null>(null);

  let wrapEl: HTMLDivElement | undefined;
  let triggerEl: HTMLButtonElement | undefined;
  let inputEl: HTMLTextAreaElement | undefined;
  let editInputEl: HTMLTextAreaElement | undefined;

  const totalCount = createMemo(() => items().length);
  const selectedItems = createMemo(() => {
    const selected = selectedIds();
    return items().filter((item) => selected.has(item.id));
  });
  const selectedCount = createMemo(() => selectedItems().length);
  const allSelected = createMemo(
    () => items().length > 0 && selectedCount() === items().length
  );
  const isStarting = createMemo(
    () =>
      startingId() !== null ||
      startingSelected() ||
      Boolean(props.creatingThread)
  );

  const fetchItems = async (silent = false) => {
    if (!silent) setLoading(true);
    try {
      const res = await fetch("/api/scratchpad");
      if (!res.ok) {
        if (!silent) {
          setError((await res.text()) || "Failed to load notes");
        }
        return;
      }
      const data: ScratchpadItem[] = await res.json();
      const sorted = sortScratchpadItems(data);
      setItems(sorted);
      setSelectedIds((prev) => pruneSelectedIds(prev, sorted));
      setError(null);
    } catch {
      if (!silent) setError("Failed to load notes");
    } finally {
      if (!silent) setLoading(false);
    }
  };

  onMount(() => {
    void fetchItems(true);
  });

  createEffect(() => {
    props.onCountChange?.(totalCount());
  });

  const toggleOpen = () => {
    const next = !open();
    setOpen(next);
    if (next) {
      setError(null);
      void fetchItems(items().length > 0);
      queueMicrotask(() => {
        inputEl?.focus();
      });
    } else {
      setEditingId(null);
    }
  };

  createEffect(() => {
    if (!open()) return;

    const onPointerDown = (evt: PointerEvent) => {
      const target = evt.target as Node | null;
      if (wrapEl && target && !wrapEl.contains(target)) {
        setOpen(false);
        setEditingId(null);
      }
    };

    const onKeyDown = (evt: KeyboardEvent) => {
      if (evt.key === "Escape") {
        if (editingId() !== null) {
          setEditingId(null);
          return;
        }
        setOpen(false);
        triggerEl?.focus();
      }
    };

    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    onCleanup(() => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    });
  });

  const addItem = async () => {
    const text = newText().trim();
    if (!text || submitting()) return;
    setSubmitting(true);
    setError(null);
    try {
      const res = await fetch("/api/scratchpad", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ text }),
      });
      if (!res.ok) {
        setError((await res.text()) || "Failed to add note");
        return;
      }
      const created: ScratchpadItem = await res.json();
      setItems((prev) => sortScratchpadItems([created, ...prev]));
      setNewText("");
      queueMicrotask(() => inputEl?.focus());
    } catch {
      setError("Failed to add note");
    } finally {
      setSubmitting(false);
    }
  };

  const toggleSelect = (id: string) => {
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) {
        next.delete(id);
      } else {
        next.add(id);
      }
      return next;
    });
  };

  const toggleSelectAll = () => {
    if (allSelected()) {
      setSelectedIds(new Set<string>());
    } else {
      setSelectedIds(new Set(items().map((item) => item.id)));
    }
  };

  const clearSelection = () => {
    setSelectedIds(new Set<string>());
  };

  const beginEdit = (item: ScratchpadItem) => {
    setEditingId(item.id);
    setEditingText(item.text);
    queueMicrotask(() => {
      if (!editInputEl) return;
      editInputEl.focus();
      const end = editInputEl.value.length;
      editInputEl.setSelectionRange(end, end);
    });
  };

  const saveEdit = async (item: ScratchpadItem) => {
    const trimmed = editingText().trim();
    if (!trimmed) {
      setEditingId(null);
      return;
    }
    if (trimmed === item.text) {
      setEditingId(null);
      return;
    }
    const prevItems = items();
    setItems((cur) =>
      cur.map((it) => (it.id === item.id ? { ...it, text: trimmed } : it))
    );
    setEditingId(null);
    setError(null);
    try {
      const res = await fetch(
        `/api/scratchpad/${encodeURIComponent(item.id)}`,
        {
          method: "PATCH",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ text: trimmed }),
        }
      );
      if (!res.ok) {
        setItems(prevItems);
        setError((await res.text()) || "Failed to save note");
        return;
      }
      const updated: ScratchpadItem = await res.json();
      setItems((cur) =>
        sortScratchpadItems(cur.map((it) => (it.id === updated.id ? updated : it)))
      );
    } catch {
      setItems(prevItems);
      setError("Failed to save note");
    }
  };

  const deleteItem = async (id: string) => {
    const prevItems = items();
    const prevSelected = selectedIds();
    setItems((cur) => cur.filter((it) => it.id !== id));
    if (prevSelected.has(id)) {
      const nextSelected = new Set(prevSelected);
      nextSelected.delete(id);
      setSelectedIds(nextSelected);
    }
    if (editingId() === id) setEditingId(null);
    setError(null);
    try {
      const res = await fetch(`/api/scratchpad/${encodeURIComponent(id)}`, {
        method: "DELETE",
      });
      if (!res.ok && res.status !== 404) {
        setItems(prevItems);
        setSelectedIds(prevSelected);
        setError((await res.text()) || "Failed to delete note");
      }
    } catch {
      setItems(prevItems);
      setSelectedIds(prevSelected);
      setError("Failed to delete note");
    }
  };

  const handleStartThread = async (item: ScratchpadItem) => {
    if (isStarting()) return;
    setStartingId(item.id);
    setError(null);
    try {
      const ok = await props.onStartThread(item.text);
      if (ok) {
        setOpen(false);
        setEditingId(null);
        props.onAfterStartThread?.();
      }
    } finally {
      setStartingId(null);
    }
  };

  const handleStartSelectedThread = async () => {
    const chosen = selectedItems();
    if (chosen.length === 0 || isStarting()) return;
    const combinedText = formatScratchpadThreadText(chosen);
    if (!combinedText) return;
    setStartingSelected(true);
    setError(null);
    try {
      const ok = await props.onStartThread(combinedText);
      if (ok) {
        setSelectedIds(new Set<string>());
        setOpen(false);
        setEditingId(null);
        props.onAfterStartThread?.();
      }
    } finally {
      setStartingSelected(false);
    }
  };

  return (
    <div
      ref={wrapEl}
      class={props.inline ? "scratchpad-inline-wrap" : "scratchpad-dropdown-wrap"}
    >
      <Show when={!props.inline}>
        <button
          ref={triggerEl}
          type="button"
          class={`usage-trigger-btn scratchpad-trigger-btn ${
            open() ? "open" : ""
          }`}
          aria-haspopup="dialog"
          aria-expanded={open()}
          title="Scratchpad — jot down thoughts, bugs, and future work"
          aria-label="Notes"
          onClick={toggleOpen}
        >
          <svg
            width="13"
            height="13"
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="2"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
          >
            <path d="M9 5H7a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V7a2 2 0 0 0-2-2h-2" />
            <rect x="9" y="3" width="6" height="4" rx="1" />
            <line x1="9" y1="12" x2="15" y2="12" />
            <line x1="9" y1="16" x2="13" y2="16" />
          </svg>
          <span class="topbar-btn-label">Notes</span>
          <Show when={totalCount() > 0}>
            <span class="scratchpad-count-pill">{totalCount()}</span>
          </Show>
        </button>
      </Show>

      <Show when={props.inline || open()}>
        <div
          class={props.inline ? "scratchpad-inline-panel" : "scratchpad-popover"}
          role={props.inline ? "region" : "dialog"}
          aria-label="Scratchpad notes"
        >
          <div class="scratchpad-popover-hdr">
            <div class="usage-popover-title-wrap">
              <span class="usage-popover-title">Notes</span>
              <span class="scratchpad-popover-sub">
                Thoughts, bugs &amp; future work
              </span>
            </div>
            <Show when={totalCount() > 0}>
              <div class="scratchpad-hdr-actions">
                <Show when={totalCount() > 1}>
                  <button
                    type="button"
                    class="scratchpad-link-btn"
                    onClick={toggleSelectAll}
                  >
                    {allSelected() ? "Deselect all" : "Select all"}
                  </button>
                </Show>
                <span class="pill muted">
                  {totalCount()} {totalCount() === 1 ? "note" : "notes"}
                </span>
              </div>
            </Show>
          </div>

          <form
            class="scratchpad-add-form"
            onSubmit={(e) => {
              e.preventDefault();
              void addItem();
            }}
          >
            <textarea
              ref={inputEl}
              class="scratchpad-add-input"
              rows={2}
              placeholder="Jot down a thought or bug… (Enter to add)"
              value={newText()}
              onInput={(e) => setNewText(e.currentTarget.value)}
              onKeyDown={(e) => {
                if (
                  e.key === "Enter" &&
                  !e.shiftKey &&
                  !e.isComposing
                ) {
                  e.preventDefault();
                  void addItem();
                }
              }}
            />
            <button
              type="submit"
              class="primary compact-btn scratchpad-add-btn"
              disabled={submitting() || !newText().trim()}
            >
              Add
            </button>
          </form>

          <Show when={error()}>
            {(msg) => <div class="scratchpad-error">{msg()}</div>}
          </Show>

          <div class="scratchpad-list">
            <Show
              when={!loading() || items().length > 0}
              fallback={<div class="scratchpad-empty">Loading notes…</div>}
            >
              <Show
                when={items().length > 0}
                fallback={
                  <div class="scratchpad-empty">
                    No notes yet. Jot down bugs or ideas here, then select one
                    or more to start a thread.
                  </div>
                }
              >
                <For each={items()}>
                  {(item) => {
                    const isSelected = () => selectedIds().has(item.id);
                    return (
                      <div
                        class={`scratchpad-item ${
                          isSelected() ? "is-selected" : ""
                        }`}
                      >
                        <input
                          type="checkbox"
                          class="scratchpad-checkbox"
                          checked={isSelected()}
                          aria-label={
                            isSelected() ? "Deselect note" : "Select note"
                          }
                          onChange={() => toggleSelect(item.id)}
                        />
                        <Show
                          when={editingId() === item.id}
                          fallback={
                            <div
                              class="scratchpad-item-text"
                              title="Double-click to edit"
                              onDblClick={() => beginEdit(item)}
                            >
                              {item.text}
                            </div>
                          }
                        >
                          <div class="scratchpad-edit-wrap">
                            <textarea
                              ref={editInputEl}
                              class="scratchpad-edit-input"
                              rows={2}
                              value={editingText()}
                              onInput={(e) =>
                                setEditingText(e.currentTarget.value)
                              }
                              onKeyDown={(e) => {
                                if (
                                  e.key === "Enter" &&
                                  !e.shiftKey &&
                                  !e.isComposing
                                ) {
                                  e.preventDefault();
                                  void saveEdit(item);
                                } else if (e.key === "Escape") {
                                  e.preventDefault();
                                  e.stopPropagation();
                                  setEditingId(null);
                                }
                              }}
                            />
                            <div class="scratchpad-edit-actions">
                              <button
                                type="button"
                                class="primary compact-btn"
                                onClick={() => void saveEdit(item)}
                              >
                                Save
                              </button>
                              <button
                                type="button"
                                class="secondary compact-btn"
                                onClick={() => setEditingId(null)}
                              >
                                Cancel
                              </button>
                            </div>
                          </div>
                        </Show>
                        <Show when={editingId() !== item.id}>
                          <div class="scratchpad-item-actions">
                            <button
                              type="button"
                              class="scratchpad-thread-btn"
                              title="Start a new thread with this text in the composer"
                              disabled={isStarting()}
                              onClick={() => void handleStartThread(item)}
                            >
                              {startingId() === item.id ? "…" : "→ Thread"}
                            </button>
                            <button
                              type="button"
                              class="scratchpad-icon-btn"
                              title="Edit note"
                              aria-label="Edit note"
                              onClick={() => beginEdit(item)}
                            >
                              ✎
                            </button>
                            <button
                              type="button"
                              class="scratchpad-icon-btn danger"
                              title="Delete note"
                              aria-label="Delete note"
                              onClick={() => void deleteItem(item.id)}
                            >
                              ×
                            </button>
                          </div>
                        </Show>
                      </div>
                    );
                  }}
                </For>
              </Show>
            </Show>
          </div>

          <Show when={selectedCount() > 0}>
            <div class="scratchpad-footer">
              <span class="scratchpad-footer-meta">
                {selectedCount()} selected
              </span>
              <div class="scratchpad-footer-actions">
                <button
                  type="button"
                  class="secondary compact-btn"
                  disabled={startingSelected()}
                  onClick={clearSelection}
                >
                  Clear
                </button>
                <button
                  type="button"
                  class="primary compact-btn"
                  disabled={isStarting()}
                  onClick={() => void handleStartSelectedThread()}
                >
                  {startingSelected()
                    ? "Starting…"
                    : `→ Start thread (${selectedCount()})`}
                </button>
              </div>
            </div>
          </Show>
        </div>
      </Show>
    </div>
  );
}
