import {
  createEffect,
  createMemo,
  createSignal,
  For,
  onCleanup,
  Show,
  untrack,
} from "solid-js";
import { Portal } from "solid-js/web";
import {
  buildBrowseUrl,
  filterBrowseEntries,
  resolveTargetFolder,
  type BrowseDirEntry,
  type BrowseDirsResponse,
} from "../utils/folderPicker";

export interface FolderPickerModalProps {
  open: boolean;
  initialPath?: string | null;
  activeProjectId?: string | null;
  onClose: () => void;
  onSelectProject: (projectId: string) => void;
}

export default function FolderPickerModal(props: FolderPickerModalProps) {
  const [dir, setDir] = createSignal<BrowseDirsResponse | null>(null);
  const [loading, setLoading] = createSignal(false);
  const [browseErr, setBrowseErr] = createSignal<string | null>(null);
  const [submitErr, setSubmitErr] = createSignal<string | null>(null);
  const [submitting, setSubmitting] = createSignal(false);
  const [pathDraft, setPathDraft] = createSignal("");
  const [filter, setFilter] = createSignal("");
  const [showHidden, setShowHidden] = createSignal(false);
  const [selectedPath, setSelectedPath] = createSignal<string | null>(null);

  let requestSeq = 0;
  let modalEl: HTMLDivElement | undefined;
  let listEl: HTMLDivElement | undefined;

  const loadDir = async (
    targetPath?: string | null,
    hidden = showHidden(),
    fallbackToDefault = false,
    clearFilter = true
  ) => {
    const seq = ++requestSeq;
    setLoading(true);
    setBrowseErr(null);
    setSubmitErr(null);
    try {
      const resp = await fetch(buildBrowseUrl(targetPath, hidden));
      if (seq !== requestSeq || !untrack(() => props.open)) return;
      if (!resp.ok) {
        if (fallbackToDefault && targetPath) {
          await loadDir(undefined, hidden, false, clearFilter);
          return;
        }
        setBrowseErr((await resp.text()) || `HTTP ${resp.status}`);
        return;
      }
      const data = (await resp.json()) as BrowseDirsResponse;
      if (seq !== requestSeq || !untrack(() => props.open)) return;
      setDir(data);
      setPathDraft(data.path);
      setSelectedPath(null);
      if (clearFilter) {
        setFilter("");
      }
    } catch (err) {
      if (seq !== requestSeq || !untrack(() => props.open)) return;
      if (fallbackToDefault && targetPath) {
        await loadDir(undefined, hidden, false, clearFilter);
        return;
      }
      setBrowseErr(err instanceof Error ? err.message : String(err));
    } finally {
      if (seq === requestSeq) {
        setLoading(false);
      }
    }
  };

  const filteredEntries = createMemo(() =>
    filterBrowseEntries(dir()?.entries ?? [], filter())
  );

  const selectedEntry = createMemo<BrowseDirEntry | null>(() => {
    const p = selectedPath();
    if (!p) return null;
    return (dir()?.entries ?? []).find((e) => e.path === p) ?? null;
  });

  const target = createMemo(() =>
    resolveTargetFolder({
      currentPath: dir()?.path ?? null,
      currentLoadedProjectId: dir()?.loaded_project_id ?? null,
      selectedEntry: selectedEntry(),
      pathDraft: pathDraft(),
    })
  );

  const isCurrentActive = createMemo(() =>
    Boolean(
      target().loadedProjectId &&
        props.activeProjectId &&
        target().loadedProjectId === props.activeProjectId
    )
  );

  const isOtherLoaded = createMemo(() =>
    Boolean(target().loadedProjectId && !isCurrentActive())
  );

  createEffect(() => {
    if (!props.open) {
      ++requestSeq;
      return;
    }
    const startPath = untrack(() => props.initialPath);
    const hidden = untrack(() => showHidden());
    setDir(null);
    setFilter("");
    setSelectedPath(null);
    setBrowseErr(null);
    setSubmitErr(null);
    setSubmitting(false);
    setPathDraft(startPath?.trim() ?? "");
    void loadDir(startPath, hidden, Boolean(startPath?.trim()), true);
    queueMicrotask(() => modalEl?.focus({ preventScroll: true }));

    const onKeyDown = (evt: KeyboardEvent) => {
      if (evt.key === "Escape") {
        if (!submitting()) {
          evt.preventDefault();
          props.onClose();
        }
        return;
      }

      const activeTag = (evt.target as HTMLElement | null)?.tagName;
      if (
        activeTag === "INPUT" ||
        activeTag === "TEXTAREA" ||
        activeTag === "SELECT"
      ) {
        return;
      }

      if (evt.key === "Backspace") {
        const parent = dir()?.parent;
        if (parent && !loading() && !submitting()) {
          evt.preventDefault();
          void loadDir(parent);
        }
        return;
      }

      if (evt.key === "ArrowRight") {
        const current = selectedEntry();
        if (current && !loading() && !submitting()) {
          evt.preventDefault();
          void loadDir(current.path);
        }
        return;
      }

      if (evt.key === "ArrowDown" || evt.key === "ArrowUp") {
        const items = filteredEntries();
        if (items.length === 0) return;
        evt.preventDefault();
        const currentIdx = items.findIndex((item) => item.path === selectedPath());
        const nextIdx =
          evt.key === "ArrowDown"
            ? currentIdx < 0
              ? 0
              : Math.min(items.length - 1, currentIdx + 1)
            : currentIdx < 0
              ? items.length - 1
              : Math.max(0, currentIdx - 1);
        const next = items[nextIdx];
        setSelectedPath(next.path);

        if (listEl) {
          const rowEl = Array.from(
            listEl.querySelectorAll<HTMLElement>(".folder-picker-row")
          ).find((el) => el.dataset.path === next.path);
          rowEl?.scrollIntoView({ block: "nearest" });
          if (
            document.activeElement &&
            listEl.contains(document.activeElement)
          ) {
            (
              rowEl?.querySelector(
                ".folder-picker-row-main"
              ) as HTMLElement | null
            )?.focus({ preventScroll: true });
          }
        }
      }
    };

    document.addEventListener("keydown", onKeyDown);
    onCleanup(() => {
      document.removeEventListener("keydown", onKeyDown);
    });
  });

  const handleToggleHidden = (next: boolean) => {
    setShowHidden(next);
    const current = dir()?.path ?? (pathDraft().trim() || undefined);
    void loadDir(current, next, false, false);
  };

  const handlePathSubmit = (e: Event) => {
    e.preventDefault();
    const next = pathDraft().trim();
    if (!next || loading() || submitting()) return;
    void loadDir(next);
  };

  const handlePrimaryAction = async () => {
    const resolved = target();
    if (!resolved.path || submitting() || isCurrentActive()) return;
    if (resolved.loadedProjectId) {
      props.onSelectProject(resolved.loadedProjectId);
      return;
    }
    setSubmitting(true);
    setSubmitErr(null);
    try {
      const resp = await fetch("/api/projects", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ path: resolved.path }),
      });
      if (!resp.ok) {
        setSubmitErr((await resp.text()) || `HTTP ${resp.status}`);
        return;
      }
      const created = (await resp.json()) as { id?: string } | null;
      if (!created?.id) {
        setSubmitErr("Server did not return a project ID.");
        return;
      }
      props.onSelectProject(created.id);
    } catch (err) {
      setSubmitErr(err instanceof Error ? err.message : String(err));
    } finally {
      setSubmitting(false);
    }
  };

  const targetLabel = () => {
    switch (target().source) {
      case "selected":
        return "Selected folder";
      case "draft":
        return "Typed path";
      default:
        return "Current folder";
    }
  };

  return (
    <Show when={props.open}>
      <Portal>
        <div
          class="folder-picker-backdrop"
          onClick={(e) => {
            if (e.target === e.currentTarget && !submitting()) {
              props.onClose();
            }
          }}
        >
          <div
            ref={modalEl}
            class="card folder-picker-modal"
            role="dialog"
            aria-modal="true"
            aria-labelledby="folder-picker-title"
            tabIndex={-1}
          >
            <header class="folder-picker-hdr">
              <div class="folder-picker-hdr-text">
                <h2 id="folder-picker-title">Add Project</h2>
                <p class="muted">
                  Browse host folders and select a project directory.
                </p>
              </div>
              <button
                type="button"
                class="folder-picker-close"
                aria-label="Close folder navigator"
                title="Close"
                disabled={submitting()}
                onClick={props.onClose}
              >
                ×
              </button>
            </header>

            <div class="folder-picker-toolbar">
              <div class="folder-picker-nav-btns">
                <button
                  type="button"
                  class="folder-picker-icon-btn"
                  title="Parent folder (Backspace)"
                  aria-label="Parent folder"
                  disabled={loading() || submitting() || !dir()?.parent}
                  onClick={() => void loadDir(dir()?.parent)}
                >
                  <svg
                    width="15"
                    height="15"
                    viewBox="0 0 24 24"
                    fill="none"
                    stroke="currentColor"
                    stroke-width="2"
                    stroke-linecap="round"
                    stroke-linejoin="round"
                    aria-hidden="true"
                  >
                    <path d="M12 19V5" />
                    <polyline points="5 12 12 5 19 12" />
                  </svg>
                </button>
                <button
                  type="button"
                  class="folder-picker-icon-btn"
                  title="Home folder"
                  aria-label="Home folder"
                  disabled={loading() || submitting() || !dir()?.home}
                  onClick={() => void loadDir(dir()?.home)}
                >
                  <svg
                    width="15"
                    height="15"
                    viewBox="0 0 24 24"
                    fill="none"
                    stroke="currentColor"
                    stroke-width="2"
                    stroke-linecap="round"
                    stroke-linejoin="round"
                    aria-hidden="true"
                  >
                    <path d="M3 9l9-7 9 7v11a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z" />
                    <polyline points="9 22 9 12 15 12 15 22" />
                  </svg>
                </button>
                <button
                  type="button"
                  class="folder-picker-icon-btn"
                  title="Refresh folder"
                  aria-label="Refresh folder"
                  disabled={loading() || submitting()}
                  onClick={() =>
                    void loadDir(
                      dir()?.path ?? (pathDraft().trim() || undefined),
                      showHidden(),
                      false,
                      false
                    )
                  }
                >
                  <svg
                    width="15"
                    height="15"
                    viewBox="0 0 24 24"
                    fill="none"
                    stroke="currentColor"
                    stroke-width="2"
                    stroke-linecap="round"
                    stroke-linejoin="round"
                    aria-hidden="true"
                  >
                    <polyline points="23 4 23 10 17 10" />
                    <path d="M20.49 15a9 9 0 1 1-2.12-9.36L23 10" />
                  </svg>
                </button>
              </div>

              <form class="folder-picker-path-form" onSubmit={handlePathSubmit}>
                <input
                  type="text"
                  class="mono folder-picker-path-input"
                  aria-label="Host folder path"
                  placeholder="/path/to/project"
                  spellcheck={false}
                  autocomplete="off"
                  value={pathDraft()}
                  disabled={submitting()}
                  onInput={(e) => {
                    setPathDraft(e.currentTarget.value);
                    setSelectedPath(null);
                    setSubmitErr(null);
                  }}
                />
                <button
                  type="submit"
                  disabled={loading() || submitting() || !pathDraft().trim()}
                >
                  Go
                </button>
              </form>
            </div>

            <Show when={(dir()?.breadcrumbs.length ?? 0) > 0}>
              <nav
                class="folder-picker-breadcrumbs"
                aria-label="Folder breadcrumbs"
              >
                <For each={dir()?.breadcrumbs ?? []}>
                  {(crumb, idx) => {
                    const isLast = () =>
                      idx() === (dir()?.breadcrumbs.length ?? 0) - 1;
                    return (
                      <>
                        <Show when={idx() > 0}>
                          <span class="folder-picker-crumb-sep" aria-hidden="true">
                            /
                          </span>
                        </Show>
                        <button
                          type="button"
                          class={`folder-picker-crumb ${isLast() ? "current" : ""}`}
                          title={crumb.path}
                          disabled={loading() || submitting()}
                          onClick={() => {
                            if (isLast()) {
                              setSelectedPath(null);
                              if (dir()?.path) {
                                setPathDraft(dir()!.path);
                              }
                            } else {
                              void loadDir(crumb.path);
                            }
                          }}
                        >
                          {crumb.name}
                        </button>
                      </>
                    );
                  }}
                </For>
              </nav>
            </Show>

            <div class="folder-picker-filter-bar">
              <div class="folder-picker-filter-wrap">
                <input
                  type="text"
                  class="folder-picker-filter-input"
                  aria-label="Filter folders"
                  placeholder="Filter folders…"
                  value={filter()}
                  disabled={submitting()}
                  onInput={(e) => setFilter(e.currentTarget.value)}
                />
                <Show when={filter().length > 0}>
                  <button
                    type="button"
                    class="folder-picker-filter-clear"
                    aria-label="Clear filter"
                    title="Clear filter"
                    onClick={() => setFilter("")}
                  >
                    ×
                  </button>
                </Show>
              </div>
              <label class="folder-picker-hidden-toggle">
                <input
                  type="checkbox"
                  checked={showHidden()}
                  disabled={loading() || submitting()}
                  onChange={(e) => handleToggleHidden(e.currentTarget.checked)}
                />
                <span>
                  Show hidden
                  <Show when={(dir()?.hidden_count ?? 0) > 0}>
                    {" "}
                    <span class="muted">({dir()!.hidden_count})</span>
                  </Show>
                </span>
              </label>
            </div>

            <Show when={browseErr()}>
              {(msg) => <div class="banner-err">{msg()}</div>}
            </Show>

            <Show when={dir()?.truncated}>
              <div class="folder-picker-notice muted mono-small">
                Showing the first {dir()!.entries.length} folders. Use the path
                bar or filter to narrow down.
              </div>
            </Show>

            <div
              ref={listEl}
              class="folder-picker-list"
              role="listbox"
              aria-label="Folders"
              aria-busy={loading()}
            >
              <Show
                when={!loading()}
                fallback={
                  <div class="folder-picker-empty muted">Loading folders…</div>
                }
              >
                <Show
                  when={filteredEntries().length > 0}
                  fallback={
                    <Show when={!browseErr()}>
                      <div class="folder-picker-empty muted">
                        {(dir()?.entries.length ?? 0) === 0
                          ? "No subfolders in this directory. You can add the current folder below."
                          : `No folders match "${filter().trim()}".`}
                      </div>
                    </Show>
                  }
                >
                  <For each={filteredEntries()}>
                    {(entry) => {
                      const isSelected = () => selectedPath() === entry.path;
                      return (
                        <div
                          class={`folder-picker-row ${isSelected() ? "selected" : ""}`}
                          role="option"
                          aria-selected={isSelected()}
                          data-path={entry.path}
                        >
                          <button
                            type="button"
                            class="folder-picker-row-main"
                            disabled={submitting()}
                            title={entry.path}
                            onClick={() => {
                              setSelectedPath(entry.path);
                              setSubmitErr(null);
                            }}
                            onDblClick={() => void loadDir(entry.path)}
                          >
                            <svg
                              class="folder-picker-folder-icon"
                              width="16"
                              height="16"
                              viewBox="0 0 24 24"
                              fill="none"
                              stroke="currentColor"
                              stroke-width="2"
                              stroke-linecap="round"
                              stroke-linejoin="round"
                              aria-hidden="true"
                            >
                              <path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z" />
                            </svg>
                            <span class="folder-picker-row-name">
                              {entry.name}
                            </span>
                            <span class="folder-picker-badges">
                              <Show when={entry.is_args0_project}>
                                <span class="pill accent">args0</span>
                              </Show>
                              <Show when={entry.is_git_repo}>
                                <span class="pill model-pill">git</span>
                              </Show>
                              <Show when={entry.is_loaded}>
                                <span class="pill ok-pill">Loaded</span>
                              </Show>
                              <Show when={entry.is_symlink}>
                                <span class="pill muted">link</span>
                              </Show>
                            </span>
                          </button>
                          <button
                            type="button"
                            class="folder-picker-row-open"
                            aria-label={`Open folder ${entry.name}`}
                            title={`Open folder ${entry.name}`}
                            disabled={submitting()}
                            onClick={() => void loadDir(entry.path)}
                          >
                            ›
                          </button>
                        </div>
                      );
                    }}
                  </For>
                </Show>
              </Show>
            </div>

            <footer class="folder-picker-footer">
              <div class="folder-picker-target">
                <div class="folder-picker-target-meta">
                  <span class="folder-picker-target-label">
                    {targetLabel()}
                  </span>
                  <Show when={isCurrentActive()}>
                    <span class="muted mono-small">
                      Already active in this workbench
                    </span>
                  </Show>
                  <Show when={isOtherLoaded()}>
                    <span class="muted mono-small">
                      Already loaded — switch directly
                    </span>
                  </Show>
                </div>
                <div
                  class="folder-picker-target-path mono-small"
                  title={target().path || undefined}
                >
                  {target().path || "—"}
                </div>
              </div>

              <Show when={submitErr()}>
                {(msg) => <div class="banner-err">{msg()}</div>}
              </Show>

              <div class="folder-picker-actions">
                <button
                  type="button"
                  disabled={submitting()}
                  onClick={props.onClose}
                >
                  Cancel
                </button>
                <button
                  type="button"
                  class="primary"
                  disabled={
                    submitting() ||
                    !target().path ||
                    isCurrentActive() ||
                    (target().source === "current" && loading())
                  }
                  onClick={() => void handlePrimaryAction()}
                >
                  {isCurrentActive()
                    ? "Current Project"
                    : isOtherLoaded()
                      ? "Switch to Project"
                      : submitting()
                        ? "Adding…"
                        : "Add Project"}
                </button>
              </div>
            </footer>
          </div>
        </div>
      </Portal>
    </Show>
  );
}
