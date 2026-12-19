import {
  createEffect,
  createMemo,
  createSignal,
  For,
  onCleanup,
  Show,
  untrack,
} from "solid-js";
import ChevronDownIcon from "@iconify-solid/mdi/chevron-down";
import ChevronRightIcon from "@iconify-solid/mdi/chevron-right";
import FileDocumentOutlineIcon from "@iconify-solid/mdi/file-document-outline";
import FolderOpenOutlineIcon from "@iconify-solid/mdi/folder-open-outline";
import FolderOutlineIcon from "@iconify-solid/mdi/folder-outline";
import PencilOutlineIcon from "@iconify-solid/mdi/pencil-outline";
import PlusIcon from "@iconify-solid/mdi/plus";
import TrashCanOutlineIcon from "@iconify-solid/mdi/trash-can-outline";
import HorizontalLineIcon from '@iconify-solid/mdi/horizontal-line';
import type { FileEntry, FileListResponse, WorktreeInfo } from "../types";
import { Lamp } from "../ui";

function gitStatusClass(code: string | undefined): string {
  if (!code) return "";
  if (code === "??") return "git-untracked";
  if (code.includes("D")) return "git-deleted";
  if (code.includes("A")) return "git-added";
  return "git-modified";
}

export default function FileTree(props: {
  worktree: string;
  worktrees: WorktreeInfo[];
  selectedPath: string | null;
  gitStatus: Record<string, string>;
  refreshToken: number;
  expandedDirs?: string[];
  onExpandedDirsChange?: (dirs: string[]) => void;
  includeIgnored?: boolean;
  onIncludeIgnoredChange?: (next: boolean) => void;
  onChangeWorktree: (worktree: string) => void;
  onOpenFile: (path: string) => void;
  onCreateEntry: (path: string, isDir: boolean) => Promise<void>;
  onRenameEntry: (from: string, to: string) => Promise<void>;
  onDeleteEntry: (path: string, isDir: boolean) => Promise<void>;
  onRefresh: () => void;
}) {
  const [internalExpandedDirs, setInternalExpandedDirs] = createSignal<string[]>([]);
  const [dirCache, setDirCache] = createSignal<Record<string, FileEntry[]>>({});
  const [truncatedDirs, setTruncatedDirs] = createSignal<Set<string>>(
    new Set()
  );
  const [loadingDirs, setLoadingDirs] = createSignal<Set<string>>(new Set());
  const [internalIncludeIgnored, setInternalIncludeIgnored] = createSignal(false);

  const expandedList = createMemo(() =>
    props.expandedDirs !== undefined ? props.expandedDirs : internalExpandedDirs()
  );
  const expandedSet = createMemo(() => new Set(expandedList()));
  const isIncludeIgnored = () =>
    props.includeIgnored !== undefined
      ? props.includeIgnored
      : internalIncludeIgnored();

  const updateExpandedDirs = (updater: (prev: Set<string>) => Set<string>) => {
    const next = Array.from(updater(new Set(expandedList())));
    if (props.expandedDirs === undefined) {
      setInternalExpandedDirs(next);
    }
    props.onExpandedDirsChange?.(next);
  };

  const updateIncludeIgnored = (nextVal: boolean) => {
    if (props.includeIgnored === undefined) {
      setInternalIncludeIgnored(nextVal);
    }
    props.onIncludeIgnoredChange?.(nextVal);
  };
  const [searchQuery, setSearchQuery] = createSignal("");
  const [searchResults, setSearchResults] = createSignal<FileEntry[] | null>(
    null
  );
  const [searching, setSearching] = createSignal(false);
  const [treeError, setTreeError] = createSignal<string | null>(null);

  const [createMode, setCreateMode] = createSignal<"file" | "dir" | null>(null);
  const [createPath, setCreatePath] = createSignal("");
  const [renamingPath, setRenamingPath] = createSignal<string | null>(null);
  const [renameDraft, setRenameDraft] = createSignal("");
  const [confirmDeletePath, setConfirmDeletePath] = createSignal<string | null>(
    null
  );
  const [busy, setBusy] = createSignal(false);

  let createInputEl: HTMLInputElement | undefined;
  let searchTimer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => {
    if (searchTimer) clearTimeout(searchTimer);
  });

  const gitKeys = createMemo(() => Object.keys(props.gitStatus));

  const dirHasChanges = (dirPath: string): boolean => {
    const prefix = dirPath ? `${dirPath}/` : "";
    return gitKeys().some((k) => k.startsWith(prefix));
  };

  const fetchDir = async (
    dir: string,
    wt = props.worktree,
    ignored = isIncludeIgnored()
  ) => {
    setLoadingDirs((prev) => {
      const next = new Set(prev);
      next.add(dir);
      return next;
    });
    setTreeError(null);
    try {
      const params = new URLSearchParams();
      if (wt) params.set("worktree", wt);
      if (dir) params.set("dir", dir);
      if (ignored) params.set("include_ignored", "true");
      const res = await fetch(`/api/files?${params.toString()}`);
      if (!res.ok) {
        if (res.status === 404 && dir !== "") {
          if (wt === props.worktree) {
            updateExpandedDirs((prev) => {
              if (!prev.has(dir)) return prev;
              const next = new Set(prev);
              next.delete(dir);
              return next;
            });
          }
          return;
        }
        setTreeError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const data: FileListResponse = await res.json();
      if (wt !== props.worktree) return;
      setDirCache((prev) => ({ ...prev, [dir]: data.entries }));
      setTruncatedDirs((prev) => {
        const next = new Set(prev);
        if (data.truncated) next.add(dir);
        else next.delete(dir);
        return next;
      });
    } catch (err) {
      setTreeError(String(err));
    } finally {
      setLoadingDirs((prev) => {
        const next = new Set(prev);
        next.delete(dir);
        return next;
      });
    }
  };

  const runSearch = async (
    query: string,
    wt = props.worktree,
    ignored = isIncludeIgnored()
  ) => {
    const q = query.trim();
    if (!q) {
      setSearchResults(null);
      return;
    }
    setSearching(true);
    setTreeError(null);
    try {
      const params = new URLSearchParams({ q });
      if (wt) params.set("worktree", wt);
      if (ignored) params.set("include_ignored", "true");
      const res = await fetch(`/api/files?${params.toString()}`);
      if (!res.ok) {
        setTreeError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const data: FileListResponse = await res.json();
      if (wt !== props.worktree) return;
      setSearchResults(data.entries);
    } catch (err) {
      setTreeError(String(err));
    } finally {
      setSearching(false);
    }
  };

  // Reload root & expanded dirs when worktree or includeIgnored changes,
  // and fetch any newly hydrated/expanded directories that are not yet cached.
  let lastWorktree: string | undefined = undefined;
  let lastIgnored: boolean | undefined = undefined;
  createEffect(() => {
    const wt = props.worktree;
    const ignored = isIncludeIgnored();
    const expanded = expandedList();

    if (wt !== lastWorktree || ignored !== lastIgnored) {
      const worktreeChanged = wt !== lastWorktree;
      lastWorktree = wt;
      lastIgnored = ignored;
      setDirCache({});
      if (worktreeChanged) {
        setSearchResults(null);
      }
      const dirsToReload = ["", ...expanded];
      for (const d of dirsToReload) {
        void fetchDir(d, wt, ignored);
      }
      const q = untrack(() => searchQuery().trim());
      if (q) {
        void runSearch(q, wt, ignored);
      }
      return;
    }

    const cache = untrack(() => dirCache());
    const loading = untrack(() => loadingDirs());
    for (const d of expanded) {
      if (d && !cache[d] && !loading.has(d)) {
        void fetchDir(d, wt, ignored);
      }
    }
  });

  // Refresh expanded dirs whenever parent increments refreshToken.
  let lastRefreshToken = -1;
  createEffect(() => {
    const tok = props.refreshToken;
    if (lastRefreshToken === -1) {
      lastRefreshToken = tok;
      return;
    }
    if (tok === lastRefreshToken) return;
    lastRefreshToken = tok;
    const wt = untrack(() => props.worktree);
    const ignored = untrack(() => isIncludeIgnored());
    const dirsToReload = ["", ...untrack(() => expandedList())];
    for (const d of dirsToReload) {
      void fetchDir(d, wt, ignored);
    }
    const q = untrack(() => searchQuery().trim());
    if (q) {
      void runSearch(q, wt, ignored);
    }
  });

  const toggleDir = (dirPath: string) => {
    const currentlyOpen = expandedSet().has(dirPath);
    updateExpandedDirs((prev) => {
      const next = new Set(prev);
      if (currentlyOpen) next.delete(dirPath);
      else next.add(dirPath);
      return next;
    });
  };

  const openCreateForm = (mode: "file" | "dir", baseDir = "") => {
    setCreateMode(mode);
    setCreatePath(baseDir ? `${baseDir.replace(/\/+$/, "")}/` : "");
    setRenamingPath(null);
    setConfirmDeletePath(null);
    queueMicrotask(() => createInputEl?.focus());
  };

  const submitCreate = async (e: Event) => {
    e.preventDefault();
    const mode = createMode();
    const target = createPath().trim().replace(/^\/+/, "");
    if (!mode || !target) return;
    setBusy(true);
    setTreeError(null);
    try {
      await props.onCreateEntry(target, mode === "dir");
      setCreateMode(null);
      setCreatePath("");
      // Expand parent directories so newly created entry is visible
      const parts = target.split("/").filter(Boolean);
      if (parts.length > 1) {
        updateExpandedDirs((prev) => {
          const next = new Set(prev);
          for (let i = 1; i < parts.length; i++) {
            next.add(parts.slice(0, i).join("/"));
          }
          return next;
        });
      }
    } catch (err) {
      setTreeError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };

  const submitRename = async (fromPath: string) => {
    const nextPath = renameDraft().trim().replace(/^\/+/, "");
    if (!nextPath || nextPath === fromPath) {
      setRenamingPath(null);
      return;
    }
    setBusy(true);
    setTreeError(null);
    try {
      await props.onRenameEntry(fromPath, nextPath);
      setRenamingPath(null);
    } catch (err) {
      setTreeError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };

  const submitDelete = async (entry: FileEntry) => {
    setBusy(true);
    setTreeError(null);
    try {
      await props.onDeleteEntry(entry.path, entry.is_dir);
      setConfirmDeletePath(null);
    } catch (err) {
      setTreeError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };

  const renderNodeList = (dir: string, depth: number) => {
    const entries = () => dirCache()[dir] ?? [];
    return (
      <For each={entries()}>
        {(entry) => {
          const isExpanded = () => expandedSet().has(entry.path);
          const isSelected = () => props.selectedPath === entry.path;
          const status = () => props.gitStatus[entry.path];
          const isRenaming = () => renamingPath() === entry.path;
          const isConfirmingDel = () => confirmDeletePath() === entry.path;

          return (
            <div
              class="tree-node"
              role="treeitem"
              aria-expanded={entry.is_dir ? isExpanded() : undefined}
              aria-selected={isSelected()}
            >
              <Show
                when={!isRenaming()}
                fallback={
                  <form
                    class="tree-inline-form"
                    style={{ "padding-left": `${depth * 14 + 8}px` }}
                    onSubmit={(e) => {
                      e.preventDefault();
                      void submitRename(entry.path);
                    }}
                  >
                    <input
                      type="text"
                      value={renameDraft()}
                      disabled={busy()}
                      onInput={(e) => setRenameDraft(e.currentTarget.value)}
                      onKeyDown={(e) => {
                        if (e.key === "Escape") setRenamingPath(null);
                      }}
                    />
                    <button
                      type="submit"
                      class="primary compact-btn"
                      disabled={busy()}
                    >
                      OK
                    </button>
                    <button
                      type="button"
                      class="compact-btn"
                      onClick={() => setRenamingPath(null)}
                    >
                      ×
                    </button>
                  </form>
                }
              >
                <div
                  class={`tree-row ${entry.is_dir ? "is-dir" : "is-file"} ${isSelected() ? "selected" : ""}`}
                  style={{ "margin-left": `${depth * 14 + 8}px` }}
                >
                  <button
                    type="button"
                    class="tree-row-main"
                    title={entry.path}
                    onClick={() => {
                      if (entry.is_dir) {
                        toggleDir(entry.path);
                      } else {
                        props.onOpenFile(entry.path);
                      }
                    }}
                  >
                    <span class="tree-caret" aria-hidden="true"
                      style={!entry.is_dir && depth > 0 ? "margin-left: -9px" : ""}
                    >
                      <Show when={entry.is_dir}
                        fallback={
                          <HorizontalLineIcon height="1em"
                            class="leaf-icon"
                            style={depth === 0 ? "display: none" : ""}
                          />
                        }
                      >
                        <Show
                          when={isExpanded()}
                          fallback={<ChevronRightIcon width="14" height="14" />}
                        >
                          <ChevronDownIcon width="14" height="14" />
                        </Show>
                      </Show>
                    </span>
                    <span class="tree-entry-icon" aria-hidden="true"
                      style={!entry.is_dir ? "margin-left: 8px" : ""}
                    >
                      <Show
                        when={entry.is_dir}
                        fallback={<FileDocumentOutlineIcon width="14" height="14" />}
                      >
                        <Show
                          when={isExpanded()}
                          fallback={<FolderOutlineIcon width="14" height="14" />}
                        >
                          <FolderOpenOutlineIcon width="14" height="14" />
                        </Show>
                      </Show>
                    </span>
                    <span
                      class={`tree-name ${status() ? gitStatusClass(status()!) : ""}`}
                    >
                      {entry.name}
                    </span>
                    <Show when={entry.is_dir && dirHasChanges(entry.path)}>
                      <Lamp
                        color="amber"
                        on
                        title="Contains modified or untracked files"
                      />
                    </Show>
                    <Show when={!entry.is_dir && isSelected()}>
                      <Lamp color="green" on class="tree-selected-lamp" />
                    </Show>
                  </button>

                  <div class="tree-row-actions">
                    <Show when={entry.is_dir}>
                      <button
                        type="button"
                        class="tree-act-btn"
                        title={`New file inside ${entry.path}`}
                        aria-label={`New file inside ${entry.path}`}
                        onClick={(e) => {
                          e.stopPropagation();
                          if (!isExpanded()) toggleDir(entry.path);
                          openCreateForm("file", entry.path);
                        }}
                      >
                        <PlusIcon width="13" height="13" />
                      </button>
                    </Show>
                    <button
                      type="button"
                      class="tree-act-btn"
                      title={`Rename ${entry.name}`}
                      aria-label={`Rename ${entry.name}`}
                      onClick={(e) => {
                        e.stopPropagation();
                        setCreateMode(null);
                        setConfirmDeletePath(null);
                        setRenamingPath(entry.path);
                        setRenameDraft(entry.path);
                      }}
                    >
                      <PencilOutlineIcon width="13" height="13" />
                    </button>
                    <Show
                      when={isConfirmingDel()}
                      fallback={
                        <button
                          type="button"
                          class="tree-act-btn danger-link"
                          title={`Delete ${entry.name}`}
                          aria-label={`Delete ${entry.name}`}
                          onClick={(e) => {
                            e.stopPropagation();
                            setRenamingPath(null);
                            setConfirmDeletePath(entry.path);
                          }}
                        >
                          <TrashCanOutlineIcon width="13" height="13" />
                        </button>
                      }
                    >
                      <button
                        type="button"
                        class="tree-act-btn danger-link"
                        disabled={busy()}
                        onClick={(e) => {
                          e.stopPropagation();
                          void submitDelete(entry);
                        }}
                      >
                        Confirm
                      </button>
                      <button
                        type="button"
                        class="tree-act-btn"
                        onClick={(e) => {
                          e.stopPropagation();
                          setConfirmDeletePath(null);
                        }}
                      >
                        No
                      </button>
                    </Show>
                  </div>
                </div>
              </Show>

              <Show when={entry.is_dir && isExpanded()}>
                <div
                  class="tree-children"
                  role="group"
                  style={{ "--tree-guide-x": `${depth * 14 + 14}px` }}
                >
                  <Show when={loadingDirs().has(entry.path)}>
                    <div
                      class="muted tree-loading"
                      style={{ "padding-left": `${(depth + 1) * 14 + 8}px` }}
                    >
                      Loading...
                    </div>
                  </Show>
                  <Show
                    when={
                      !loadingDirs().has(entry.path) &&
                      (dirCache()[entry.path]?.length ?? 0) === 0
                    }
                  >
                    <div
                      class="muted tree-loading"
                      style={{ "padding-left": `${(depth + 1) * 14 + 8}px` }}
                    >
                      (empty)
                    </div>
                  </Show>
                  {renderNodeList(entry.path, depth + 1)}
                </div>
              </Show>
            </div>
          );
        }}
      </For>
    );
  };

  return (
    <aside class="file-tree">
      <div class="file-tree-hdr">
        <select
          class="inspector-select file-tree-source"
          value={props.worktree}
          onChange={(e) => props.onChangeWorktree(e.currentTarget.value)}
        >
          <option value="">Target Repo</option>
          <For each={props.worktrees}>
            {(wt) => <option value={wt.slug}>Worktree: {wt.slug}</option>}
          </For>
        </select>
        <div class="file-tree-actions">
          <button
            type="button"
            class="compact-btn"
            title="New file"
            onClick={() => openCreateForm("file", "")}
          >
            + File
          </button>
          <button
            type="button"
            class="compact-btn"
            title="New folder"
            onClick={() => openCreateForm("dir", "")}
          >
            + Dir
          </button>
          <button
            type="button"
            class={`compact-btn ${isIncludeIgnored() ? "primary" : ""}`}
            title="Toggle build/ignored directories (target, node_modules, .venv, dist)"
            onClick={() => updateIncludeIgnored(!isIncludeIgnored())}
          >
            Ignored
          </button>
          <button
            type="button"
            class="compact-btn"
            title="Refresh workspace tree"
            onClick={props.onRefresh}
          >
            ↻
          </button>
        </div>
      </div>

      <form
        class="file-tree-search"
        onSubmit={(e) => {
          e.preventDefault();
          void runSearch(searchQuery());
        }}
      >
        <input
          type="search"
          placeholder="Find file by path..."
          value={searchQuery()}
          onInput={(e) => {
            const val = e.currentTarget.value;
            setSearchQuery(val);
            if (searchTimer) clearTimeout(searchTimer);
            if (!val.trim()) {
              setSearchResults(null);
              return;
            }
            searchTimer = setTimeout(() => {
              void runSearch(val);
            }, 180);
          }}
        />
        <Show when={searchQuery().trim()}>
          <button
            type="button"
            class="compact-btn"
            onClick={() => {
              setSearchQuery("");
              setSearchResults(null);
            }}
          >
            Clear
          </button>
        </Show>
      </form>

      <Show when={createMode()}>
        {(mode) => (
          <form class="file-tree-create" onSubmit={submitCreate}>
            <input
              ref={createInputEl}
              type="text"
              placeholder={
                mode() === "dir"
                  ? "New folder path (e.g. src/utils)"
                  : "New file path (e.g. src/helper.rs)"
              }
              value={createPath()}
              disabled={busy()}
              onInput={(e) => setCreatePath(e.currentTarget.value)}
              onKeyDown={(e) => {
                if (e.key === "Escape") setCreateMode(null);
              }}
            />
            <button type="submit" class="primary compact-btn" disabled={busy()}>
              Create
            </button>
            <button
              type="button"
              class="compact-btn"
              onClick={() => setCreateMode(null)}
            >
              ×
            </button>
          </form>
        )}
      </Show>

      <Show when={treeError()}>
        {(err) => <div class="banner-err">{err()}</div>}
      </Show>

      <div class="file-tree-scroll">
        <Show
          when={searchResults() !== null}
          fallback={
            <>
              <Show when={loadingDirs().has("") && !dirCache()[""]}>
                <p class="muted side-empty">Loading workspace files...</p>
              </Show>
              <Show when={truncatedDirs().has("")}>
                <div class="pill muted tree-trunc-pill">
                  Truncated to 500 entries
                </div>
              </Show>
              {renderNodeList("", 0)}
            </>
          }
        >
          <Show when={searching()}>
            <p class="muted side-empty">Searching...</p>
          </Show>
          <Show
            when={(searchResults() ?? []).length > 0}
            fallback={
              <Show when={!searching()}>
                <p class="muted side-empty">No matching files.</p>
              </Show>
            }
          >
            <For each={searchResults() ?? []}>
              {(entry) => {
                const status = () => props.gitStatus[entry.path];
                return (
                  <button
                    type="button"
                    class={`tree-search-row ${
                      props.selectedPath === entry.path ? "selected" : ""
                    }`}
                    onClick={() => props.onOpenFile(entry.path)}
                  >
                    <span class="mono-small tree-search-path">
                      {entry.path}
                    </span>
                    <Show when={status()}>
                      {(st) => (
                        <span class={`tree-git-badge ${gitStatusClass(st())}`}>
                          {st()}
                        </span>
                      )}
                    </Show>
                  </button>
                );
              }}
            </For>
          </Show>
        </Show>
      </div>
    </aside>
  );
}
