import {
  createEffect,
  createMemo,
  createSignal,
  ErrorBoundary,
  For,
  lazy,
  onCleanup,
  onMount,
  Show,
  Suspense,
  untrack,
} from "solid-js";
import CodeEditor from "./CodeEditor";
import FileTree from "./FileTree";
import ReadCodeView from "./ReadCodeView";
import ReportViewer from "./ReportViewer";
import {
  formatLineRangeRef,
  loadEditorSettings,
  saveEditorSettings,
  type EditorEngineProps,
  type EditorHandle,
  type EditorMode,
  type EditorSettings,
  type EditorTabBuffer,
  type EditorViewMode,
  type LineRange,
} from "../editor/types";
import type {
  FileConflictError,
  FileContentResponse,
  FileEntry,
  FileKind,
  FileSaveResponse,
  GitFileStatusResponse,
  WorktreeInfo,
} from "../types";

const LazyCodeMirrorEditor = lazy(() => import("./CodeMirrorEditor"));

function EditorEngineHost(
  props: EditorEngineProps & {
    cmFailed: boolean;
    onCmError: (err: unknown) => void;
  }
) {
  return (
    <Show
      when={props.settings.editorMode === "full" && !props.cmFailed}
      fallback={
        <CodeEditor
          docKey={props.docKey}
          value={props.value}
          language={props.language}
          readOnly={props.readOnly}
          settings={props.settings}
          onChange={props.onChange}
          onSave={props.onSave}
          onLineRangeChange={props.onLineRangeChange}
          onSettingsChange={props.onSettingsChange}
          onMountHandle={props.onMountHandle}
        />
      }
    >
      <ErrorBoundary
        fallback={(err) => {
          props.onCmError(err);
          return (
            <CodeEditor
              docKey={props.docKey}
              value={props.value}
              language={props.language}
              readOnly={props.readOnly}
              settings={props.settings}
              onChange={props.onChange}
              onSave={props.onSave}
              onLineRangeChange={props.onLineRangeChange}
              onSettingsChange={props.onSettingsChange}
              onMountHandle={props.onMountHandle}
            />
          );
        }}
      >
        <Suspense
          fallback={
            <div class="empty">
              <p class="muted">Loading Full Editor (CodeMirror 6)...</p>
            </div>
          }
        >
          <LazyCodeMirrorEditor
            docKey={props.docKey}
            value={props.value}
            language={props.language}
            readOnly={props.readOnly}
            settings={props.settings}
            onChange={props.onChange}
            onSave={props.onSave}
            onLineRangeChange={props.onLineRangeChange}
            onSettingsChange={props.onSettingsChange}
            onMountHandle={props.onMountHandle}
          />
        </Suspense>
      </ErrorBoundary>
    </Show>
  );
}

function makeTabKey(worktree: string, path: string): string {
  return `${worktree}::${path}`;
}

function fileBasename(path: string): string {
  const idx = path.lastIndexOf("/");
  return idx >= 0 ? path.slice(idx + 1) : path;
}

function supportsPreviewKind(kind: FileKind): boolean {
  return (
    kind === "markdown" ||
    kind === "csv" ||
    kind === "tsv" ||
    kind === "json" ||
    kind === "jsonl"
  );
}

function defaultViewMode(
  data: FileContentResponse,
  editorMode: EditorMode
): EditorViewMode {
  if (data.is_image || data.is_binary) return "preview";
  if (editorMode === "review") {
    return supportsPreviewKind(data.kind) ? "preview" : "read";
  }
  if (data.truncated) {
    return supportsPreviewKind(data.kind) ? "preview" : "read";
  }
  return "edit";
}

function tabFromResponse(
  worktree: string,
  data: FileContentResponse,
  editorMode: EditorMode
): EditorTabBuffer {
  const editable =
    data.editable ?? (!data.is_image && !data.is_binary && !data.truncated);
  const text = data.content ?? "";
  return {
    key: makeTabKey(worktree, data.path),
    path: data.path,
    worktree,
    kind: data.kind,
    language: data.language,
    mimeType: data.mime_type,
    isImage: data.is_image,
    isBinary: data.is_binary,
    truncated: data.truncated,
    editable,
    content: text,
    savedContent: text,
    etag: data.etag ?? null,
    modifiedAt: data.modified_at ?? 0,
    totalBytes: data.total_bytes,
    lineCount: data.line_count,
    saving: false,
    conflictEtag: null,
    diskChanged: false,
    error: null,
    viewMode: defaultViewMode(data, editorMode),
  };
}

export default function FilesWorkspace(props: {
  worktrees: WorktreeInfo[];
  initialTarget?: { path: string; worktree?: string | null } | null;
  navToken?: number;
  worktreesTick?: number;
  defaultRole?: string;
  onCitePath: (path: string) => void;
  onAskRole?: (promptText: string, mode?: "auto" | "fresh") => void;
  onOpenWorktreeInReview: (slug: string) => void;
  onNotice: (msg: string) => void;
}) {
  const [activeWorktree, setActiveWorktree] = createSignal<string>(
    props.initialTarget?.worktree ?? ""
  );
  const [gitStatus, setGitStatus] = createSignal<Record<string, string>>({});
  const [treeRefreshToken, setTreeRefreshToken] = createSignal(0);
  const [tabs, setTabs] = createSignal<EditorTabBuffer[]>([]);
  const [activeTabKey, setActiveTabKey] = createSignal<string | null>(null);
  const [mobileTreeOpen, setMobileTreeOpen] = createSignal(true);
  const [confirmCloseKey, setConfirmCloseKey] = createSignal<string | null>(
    null
  );
  const [confirmExitEdit, setConfirmExitEdit] = createSignal(false);
  const [selectedRange, setSelectedRange] = createSignal<LineRange | null>(
    null
  );
  const [cmFailed, setCmFailed] = createSignal(false);
  const [editorSettings, setEditorSettings] = createSignal<EditorSettings>(
    loadEditorSettings()
  );

  let editorHandle: EditorHandle | null = null;

  const activeTab = createMemo(
    () => tabs().find((t) => t.key === activeTabKey()) ?? null
  );

  const isTabDirty = (t: EditorTabBuffer): boolean =>
    t.editable && t.content !== t.savedContent;

  const updateSettings = (next: EditorSettings) => {
    setEditorSettings(next);
    saveEditorSettings(next);
  };

  const selectTab = (key: string | null) => {
    setActiveTabKey(key);
    setConfirmCloseKey(null);
    setConfirmExitEdit(false);
    setSelectedRange(null);
  };

  const patchTab = (
    key: string,
    updater: (tab: EditorTabBuffer) => EditorTabBuffer
  ) => {
    setTabs((prev) => prev.map((t) => (t.key === key ? updater(t) : t)));
  };

  const loadGitStatus = async (wt = activeWorktree()) => {
    try {
      const params = new URLSearchParams();
      if (wt) params.set("worktree", wt);
      const res = await fetch(`/api/files/status?${params.toString()}`);
      if (!res.ok) return;
      const data: GitFileStatusResponse = await res.json();
      if (wt === activeWorktree()) {
        setGitStatus(data.files ?? {});
      }
    } catch {
      // ignore transient status errors
    }
  };

  const refreshOpenTabsFromDisk = async () => {
    const snapshot = untrack(() => tabs());
    for (const tab of snapshot) {
      if (tab.saving || tab.isImage || tab.isBinary) continue;
      try {
        const params = new URLSearchParams({ path: tab.path });
        if (tab.worktree) params.set("worktree", tab.worktree);
        const res = await fetch(`/api/files/content?${params.toString()}`);
        if (!res.ok) continue;
        const data: FileContentResponse = await res.json();
        const latest = untrack(() => tabs()).find((t) => t.key === tab.key);
        if (!latest || latest.saving) continue;
        if (data.etag && latest.etag && data.etag === latest.etag) continue;

        if (!isTabDirty(latest)) {
          const refreshed = tabFromResponse(
            latest.worktree,
            data,
            editorSettings().editorMode
          );
          patchTab(latest.key, (t) => ({
            ...refreshed,
            viewMode: t.viewMode,
            diskChanged: false,
          }));
        } else {
          patchTab(latest.key, (t) => ({ ...t, diskChanged: true }));
        }
      } catch {
        // ignore transient refresh failure
      }
    }
  };

  const enterEditMode = (tab: EditorTabBuffer, jumpLine?: number) => {
    if (!tab.editable) return;
    setConfirmExitEdit(false);
    const targetLine = jumpLine ?? selectedRange()?.startLine;
    patchTab(tab.key, (t) => ({ ...t, viewMode: "edit" }));
    queueMicrotask(() => {
      if (targetLine && targetLine > 1) {
        editorHandle?.jumpToLine(targetLine);
      }
      editorHandle?.focus();
    });
  };

  const requestExitEditMode = (tab: EditorTabBuffer) => {
    if (isTabDirty(tab)) {
      setConfirmExitEdit(true);
      return;
    }
    setConfirmExitEdit(false);
    patchTab(tab.key, (t) => ({
      ...t,
      viewMode: supportsPreviewKind(t.kind) ? "preview" : "read",
    }));
  };

  const switchEditorMode = (mode: EditorMode) => {
    updateSettings({ ...editorSettings(), editorMode: mode });
    setConfirmExitEdit(false);
    const cur = activeTab();
    if (!cur || cur.isImage || cur.isBinary) return;

    if (mode === "full") {
      setCmFailed(false);
      if (cur.editable && cur.viewMode === "read") {
        enterEditMode(cur);
      }
    } else if (cur.viewMode === "edit" && !isTabDirty(cur)) {
      patchTab(cur.key, (t) => ({
        ...t,
        viewMode: supportsPreviewKind(t.kind) ? "preview" : "read",
      }));
    }
  };

  onMount(() => {
    void loadGitStatus(activeWorktree());

    const onWindowKeyDown = (e: KeyboardEvent) => {
      const tab = activeTab();
      if (!tab) return;

      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "e") {
        if (!tab.editable) return;
        e.preventDefault();
        if (tab.viewMode === "read" || tab.viewMode === "preview") {
          enterEditMode(tab);
        } else if (
          tab.viewMode === "edit" &&
          editorSettings().editorMode === "review"
        ) {
          requestExitEditMode(tab);
        }
        return;
      }

      if (
        e.key === "Escape" &&
        editorSettings().editorMode === "review" &&
        tab.viewMode === "edit"
      ) {
        const target = e.target;
        if (target instanceof HTMLElement && target.tagName === "INPUT") {
          return;
        }
        e.preventDefault();
        requestExitEditMode(tab);
      }
    };

    window.addEventListener("keydown", onWindowKeyDown);
    onCleanup(() => window.removeEventListener("keydown", onWindowKeyDown));
  });

  // Refresh status, tree, and open tabs when workspace/worktree files change externally.
  let lastTick = -1;
  createEffect(() => {
    const tick = props.worktreesTick ?? 0;
    if (lastTick === -1) {
      lastTick = tick;
      return;
    }
    if (tick === lastTick) return;
    lastTick = tick;
    void loadGitStatus(activeWorktree());
    setTreeRefreshToken((n) => n + 1);
    void refreshOpenTabsFromDisk();
  });

  const openFile = async (path: string, worktree = activeWorktree()) => {
    const key = makeTabKey(worktree, path);
    const existing = tabs().find((t) => t.key === key);
    if (existing) {
      selectTab(key);
      setMobileTreeOpen(false);
      if (existing.viewMode === "edit" || existing.viewMode === "split") {
        queueMicrotask(() => editorHandle?.focus());
      }
      return;
    }

    const params = new URLSearchParams({ path });
    if (worktree) params.set("worktree", worktree);
    const res = await fetch(`/api/files/content?${params.toString()}`);
    if (!res.ok) {
      props.onNotice((await res.text()) || `Failed opening ${path}`);
      return;
    }
    const data: FileContentResponse = await res.json();
    const tab = tabFromResponse(worktree, data, editorSettings().editorMode);
    setTabs((prev) =>
      prev.some((t) => t.key === key)
        ? prev.map((t) => (t.key === key ? tab : t))
        : [...prev, tab]
    );
    selectTab(key);
    setMobileTreeOpen(false);
    if (tab.viewMode === "edit") {
      queueMicrotask(() => editorHandle?.focus());
    }
  };

  // Handle external navigation requests (from DiffViewer / ReviewConsole).
  let lastNavToken = -1;
  createEffect(() => {
    const tok = props.navToken ?? 0;
    const target = props.initialTarget;
    if (tok === lastNavToken) return;
    lastNavToken = tok;
    if (target) {
      const wt = target.worktree ?? "";
      if (wt !== activeWorktree()) {
        setActiveWorktree(wt);
        void loadGitStatus(wt);
      }
      void openFile(target.path, wt);
    }
  });

  const saveTab = async (key: string, force = false): Promise<boolean> => {
    const tab = tabs().find((t) => t.key === key);
    if (!tab || !tab.editable || tab.saving) return false;

    const textBeingSaved = tab.content;
    patchTab(key, (t) => ({ ...t, saving: true, error: null }));

    try {
      const res = await fetch("/api/files/content", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          path: tab.path,
          worktree: tab.worktree || null,
          content: textBeingSaved,
          expected_etag: force ? null : tab.etag,
          force,
          create_parents: false,
        }),
      });

      if (res.status === 409) {
        let errBody: FileConflictError = {
          error: "File changed on disk since it was opened",
        };
        try {
          errBody = await res.json();
        } catch {
          // use default message
        }
        patchTab(key, (t) => ({
          ...t,
          saving: false,
          conflictEtag: errBody.current_etag ?? "modified",
          error: errBody.error,
        }));
        return false;
      }

      if (!res.ok) {
        const msg = (await res.text()) || `HTTP ${res.status}`;
        patchTab(key, (t) => ({ ...t, saving: false, error: msg }));
        return false;
      }

      const saved: FileSaveResponse = await res.json();
      patchTab(key, (t) => ({
        ...t,
        saving: false,
        savedContent: textBeingSaved,
        etag: saved.etag,
        modifiedAt: saved.modified_at,
        totalBytes: saved.total_bytes,
        lineCount: saved.line_count,
        kind: saved.kind,
        language: saved.language,
        conflictEtag: null,
        diskChanged: false,
        error: null,
      }));
      setConfirmExitEdit(false);
      void loadGitStatus(tab.worktree);
      props.onNotice(`Saved ${tab.path}`);
      return true;
    } catch (err) {
      patchTab(key, (t) => ({
        ...t,
        saving: false,
        error: String(err),
      }));
      return false;
    }
  };

  const reloadTab = async (key: string) => {
    const tab = tabs().find((t) => t.key === key);
    if (!tab) return;
    const params = new URLSearchParams({ path: tab.path });
    if (tab.worktree) params.set("worktree", tab.worktree);
    const res = await fetch(`/api/files/content?${params.toString()}`);
    if (!res.ok) {
      patchTab(key, (t) => ({
        ...t,
        error: `Failed reloading: ${res.status}`,
      }));
      return;
    }
    const data: FileContentResponse = await res.json();
    const fresh = tabFromResponse(
      tab.worktree,
      data,
      editorSettings().editorMode
    );
    patchTab(key, (t) => ({
      ...fresh,
      viewMode: t.viewMode,
    }));
    setConfirmExitEdit(false);
    void loadGitStatus(tab.worktree);
  };

  const revertTab = (key: string) => {
    patchTab(key, (t) => ({
      ...t,
      content: t.savedContent,
      conflictEtag: null,
      error: null,
    }));
  };

  const forceCloseTab = (key: string) => {
    const list = tabs();
    const idx = list.findIndex((t) => t.key === key);
    if (idx === -1) return;
    const nextList = list.filter((t) => t.key !== key);
    setTabs(nextList);
    setConfirmCloseKey(null);
    setConfirmExitEdit(false);
    if (activeTabKey() === key) {
      const nextTab = nextList[Math.min(idx, nextList.length - 1)] ?? null;
      selectTab(nextTab ? nextTab.key : null);
    }
  };

  const requestCloseTab = (key: string) => {
    const tab = tabs().find((t) => t.key === key);
    if (!tab) return;
    if (isTabDirty(tab) && confirmCloseKey() !== key) {
      selectTab(key);
      setConfirmCloseKey(key);
      return;
    }
    forceCloseTab(key);
  };

  const handleCreateEntry = async (path: string, isDir: boolean) => {
    const wt = activeWorktree();
    const res = await fetch("/api/files/entry", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        path,
        worktree: wt || null,
        is_dir: isDir,
        content: isDir ? null : "",
      }),
    });
    if (!res.ok) {
      throw new Error((await res.text()) || `HTTP ${res.status}`);
    }
    const created: FileEntry = await res.json();
    setTreeRefreshToken((n) => n + 1);
    void loadGitStatus(wt);
    if (!created.is_dir) {
      await openFile(created.path, wt);
      const createdTab = tabs().find(
        (t) => t.key === makeTabKey(wt, created.path)
      );
      if (createdTab && createdTab.editable) {
        enterEditMode(createdTab);
      }
    }
  };

  const handleRenameEntry = async (from: string, to: string) => {
    const wt = activeWorktree();
    const res = await fetch("/api/files/rename", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        from,
        to,
        worktree: wt || null,
      }),
    });
    if (!res.ok) {
      throw new Error((await res.text()) || `HTTP ${res.status}`);
    }
    const renamed: FileEntry = await res.json();
    const oldPrefix = `${from}/`;
    const newPrefix = `${renamed.path}/`;
    let nextActive = activeTabKey();

    setTabs((prev) =>
      prev.map((t) => {
        if (t.worktree !== wt) return t;
        if (t.path === from) {
          const nextKey = makeTabKey(wt, renamed.path);
          if (nextActive === t.key) nextActive = nextKey;
          return { ...t, key: nextKey, path: renamed.path };
        }
        if (t.path.startsWith(oldPrefix)) {
          const nextPath = newPrefix + t.path.slice(oldPrefix.length);
          const nextKey = makeTabKey(wt, nextPath);
          if (nextActive === t.key) nextActive = nextKey;
          return { ...t, key: nextKey, path: nextPath };
        }
        return t;
      })
    );
    setActiveTabKey(nextActive);
    setTreeRefreshToken((n) => n + 1);
    void loadGitStatus(wt);
  };

  const handleDeleteEntry = async (path: string, isDir: boolean) => {
    const wt = activeWorktree();
    const params = new URLSearchParams({ path });
    if (wt) params.set("worktree", wt);
    if (isDir) params.set("recursive", "true");
    const res = await fetch(`/api/files/entry?${params.toString()}`, {
      method: "DELETE",
    });
    if (!res.ok) {
      throw new Error((await res.text()) || `HTTP ${res.status}`);
    }
    const prefix = `${path}/`;
    const remaining = tabs().filter(
      (t) =>
        !(t.worktree === wt && (t.path === path || t.path.startsWith(prefix)))
    );
    setTabs(remaining);
    if (
      activeTabKey() &&
      !remaining.some((t) => t.key === activeTabKey())
    ) {
      selectTab(remaining[0]?.key ?? null);
    }
    setTreeRefreshToken((n) => n + 1);
    void loadGitStatus(wt);
  };

  const previewFileContent = createMemo<FileContentResponse | null>(() => {
    const tab = activeTab();
    if (!tab) return null;
    return {
      path: tab.path,
      kind: tab.kind,
      language: tab.language,
      mime_type: tab.mimeType,
      is_image: tab.isImage,
      is_binary: tab.isBinary,
      content: tab.isImage || tab.isBinary ? null : tab.content,
      line_count: tab.lineCount,
      total_bytes: tab.totalBytes,
      truncated: tab.truncated,
      etag: tab.etag,
      modified_at: tab.modifiedAt,
      editable: tab.editable,
    };
  });

  return (
    <section class="files-workspace">
      <div class="files-mobile-bar">
        <button
          type="button"
          class="compact-btn secondary"
          onClick={() => setMobileTreeOpen((v) => !v)}
        >
          {mobileTreeOpen() ? "Hide Files" : "Browse Files"}
        </button>
        <Show when={activeTab()}>
          {(tab) => (
            <span class="mono-small files-mobile-path">{tab().path}</span>
          )}
        </Show>
      </div>

      <div class={`files-tree-col ${mobileTreeOpen() ? "mobile-open" : ""}`}>
        <FileTree
          worktree={activeWorktree()}
          worktrees={props.worktrees}
          selectedPath={activeTab()?.path ?? null}
          gitStatus={gitStatus()}
          refreshToken={treeRefreshToken()}
          onChangeWorktree={(wt) => {
            setActiveWorktree(wt);
            void loadGitStatus(wt);
          }}
          onOpenFile={(path) => void openFile(path, activeWorktree())}
          onCreateEntry={handleCreateEntry}
          onRenameEntry={handleRenameEntry}
          onDeleteEntry={handleDeleteEntry}
          onRefresh={() => {
            void loadGitStatus(activeWorktree());
            setTreeRefreshToken((n) => n + 1);
          }}
        />
      </div>

      <div class="editor-pane">
        <div class="editor-tabs-bar">
          <div class="editor-tabs">
            <For each={tabs()}>
              {(t) => {
                const dirty = () => isTabDirty(t);
                const isActive = () => activeTabKey() === t.key;
                return (
                  <div class={`editor-tab ${isActive() ? "active" : ""}`}>
                    <button
                      type="button"
                      class="editor-tab-btn"
                      title={t.worktree ? `${t.worktree}: ${t.path}` : t.path}
                      onClick={() => selectTab(t.key)}
                    >
                      <Show when={dirty()}>
                        <span
                          class="editor-dirty-dot"
                          title="Unsaved changes"
                        />
                      </Show>
                      <span class="mono-small">{fileBasename(t.path)}</span>
                      <Show when={t.worktree}>
                        <span class="pill muted">{t.worktree}</span>
                      </Show>
                    </button>
                    <button
                      type="button"
                      class="editor-tab-close"
                      title="Close tab"
                      onClick={() => requestCloseTab(t.key)}
                    >
                      ×
                    </button>
                  </div>
                );
              }}
            </For>
          </div>

          <div class="editor-mode-switch" title="Choose file workbench mode">
            <button
              type="button"
              class={`compact-btn ${
                editorSettings().editorMode === "review" ? "primary" : ""
              }`}
              title="Read-first viewer + Cmd/Ctrl+E quick plain-text edits (zero heavy editor JS)"
              onClick={() => switchEditorMode("review")}
            >
              Read / Quick
            </button>
            <button
              type="button"
              class={`compact-btn ${
                editorSettings().editorMode === "full" ? "primary" : ""
              }`}
              title="Lazy-load CodeMirror 6 full editor (syntax highlighting, search, folding)"
              onClick={() => switchEditorMode("full")}
            >
              Full Editor
            </button>
          </div>
        </div>

        <Show
          when={activeTab()}
          fallback={
            <div class="empty editor-empty">
              <h3>Workspace Files</h3>
              <p>
                Select a file on the left to inspect code, Markdown reports, CSV
                tables, or configs.
              </p>
              <p class="muted">
                <strong>Read / Quick:</strong> fast line-selectable reader +{" "}
                <code>Ctrl/Cmd+E</code> quick edit.{" "}
                <strong>Full Editor:</strong> lazy-loaded CodeMirror 6 when you
                want syntax highlighting and search/replace.
              </p>
            </div>
          }
        >
          {(tabAccessor) => {
            const tab = () => tabAccessor();
            const dirty = () => isTabDirty(tab());
            const gitBadge = () =>
              tab().worktree === activeWorktree()
                ? gitStatus()[tab().path]
                : undefined;
            const range = () => selectedRange();
            const citeTarget = () => formatLineRangeRef(tab().path, range());
            const citeLabel = () => {
              const r = range();
              if (!r) return "Cite in Stream";
              return r.startLine === r.endLine
                ? `Cite L${r.startLine}`
                : `Cite L${r.startLine}-L${r.endLine}`;
            };

            return (
              <div class="editor-surface">
                <div class="editor-toolbar">
                  <div class="editor-toolbar-left">
                    <span class="mono-small editor-path-label">
                      {tab().path}
                    </span>
                    <Show when={tab().worktree}>
                      <button
                        type="button"
                        class="pill pill-btn"
                        title="Inspect worktree in Review"
                        onClick={() =>
                          props.onOpenWorktreeInReview(tab().worktree)
                        }
                      >
                        wt:{tab().worktree}
                      </button>
                    </Show>
                    <Show when={gitBadge()}>
                      {(st) => <span class="pill accent">git:{st()}</span>}
                    </Show>
                    <Show when={dirty()}>
                      <span class="pill verdict">modified</span>
                    </Show>
                  </div>

                  <div class="editor-toolbar-right">
                    <Show when={!tab().isImage && !tab().isBinary}>
                      <div class="diff-mode-toggle">
                        <Show when={supportsPreviewKind(tab().kind)}>
                          <button
                            type="button"
                            class={`compact-btn ${
                              tab().viewMode === "preview" ? "primary" : ""
                            }`}
                            onClick={() =>
                              patchTab(tab().key, (t) => ({
                                ...t,
                                viewMode: "preview",
                              }))
                            }
                          >
                            Preview
                          </button>
                        </Show>
                        <button
                          type="button"
                          class={`compact-btn ${
                            tab().viewMode === "read" ? "primary" : ""
                          }`}
                          onClick={() => {
                            if (
                              tab().viewMode === "edit" &&
                              editorSettings().editorMode === "review"
                            ) {
                              requestExitEditMode(tab());
                            } else {
                              patchTab(tab().key, (t) => ({
                                ...t,
                                viewMode: "read",
                              }));
                            }
                          }}
                        >
                          Read
                        </button>
                        <Show when={tab().editable}>
                          <button
                            type="button"
                            class={`compact-btn ${
                              tab().viewMode === "edit" ? "primary" : ""
                            }`}
                            title={
                              editorSettings().editorMode === "review"
                                ? "Toggle quick edit (Ctrl/Cmd+E)"
                                : "Edit in CodeMirror 6"
                            }
                            onClick={() => {
                              if (
                                tab().viewMode === "edit" &&
                                editorSettings().editorMode === "review"
                              ) {
                                requestExitEditMode(tab());
                              } else {
                                enterEditMode(tab());
                              }
                            }}
                          >
                            {editorSettings().editorMode === "review"
                              ? tab().viewMode === "edit"
                                ? "Done"
                                : "Quick Edit"
                              : "Edit"}
                          </button>
                          <Show when={supportsPreviewKind(tab().kind)}>
                            <button
                              type="button"
                              class={`compact-btn ${
                                tab().viewMode === "split" ? "primary" : ""
                              }`}
                              onClick={() =>
                                patchTab(tab().key, (t) => ({
                                  ...t,
                                  viewMode: "split",
                                }))
                              }
                            >
                              Split
                            </button>
                          </Show>
                        </Show>
                      </div>
                    </Show>

                    <Show when={tab().editable && (tab().viewMode === "edit" || tab().viewMode === "split" || dirty())}>
                      <button
                        type="button"
                        class="primary compact-btn"
                        disabled={!dirty() || tab().saving}
                        onClick={() => void saveTab(tab().key, false)}
                      >
                        {tab().saving ? "Saving..." : "Save"}
                      </button>
                      <Show when={dirty()}>
                        <button
                          type="button"
                          class="secondary compact-btn"
                          disabled={tab().saving}
                          onClick={() => revertTab(tab().key)}
                        >
                          Revert
                        </button>
                      </Show>
                    </Show>

                    <button
                      type="button"
                      class="secondary compact-btn"
                      onClick={() => void reloadTab(tab().key)}
                    >
                      Reload
                    </button>
                    <button
                      type="button"
                      class="secondary compact-btn"
                      onClick={() => props.onCitePath(citeTarget())}
                    >
                      {citeLabel()}
                    </button>
                    <Show when={range() && props.onAskRole}>
                      <button
                        type="button"
                        class="secondary compact-btn"
                        onClick={() =>
                          props.onAskRole?.(
                            `@${props.defaultRole ?? "Proposer"} inspect \`${citeTarget()}\` `,
                            "auto"
                          )
                        }
                      >
                        Ask @{props.defaultRole ?? "Proposer"}
                      </button>
                      <button
                        type="button"
                        class="secondary compact-btn"
                        onClick={() =>
                          props.onAskRole?.(
                            `@Referee review \`${citeTarget()}\` `,
                            "fresh"
                          )
                        }
                      >
                        @Referee
                      </button>
                    </Show>
                  </div>
                </div>

                <Show when={confirmCloseKey() === tab().key}>
                  <div class="warn-banner editor-banner">
                    <span>
                      Discard unsaved changes to <code>{tab().path}</code>?
                    </span>
                    <div class="role-top-btns">
                      <button
                        type="button"
                        class="danger-btn compact-btn"
                        onClick={() => forceCloseTab(tab().key)}
                      >
                        Discard &amp; Close
                      </button>
                      <button
                        type="button"
                        class="compact-btn"
                        onClick={() => setConfirmCloseKey(null)}
                      >
                        Keep Open
                      </button>
                    </div>
                  </div>
                </Show>

                <Show when={confirmExitEdit() && tab().viewMode === "edit"}>
                  <div class="warn-banner editor-banner">
                    <span>
                      You have unsaved edits in <code>{tab().path}</code>.
                    </span>
                    <div class="role-top-btns">
                      <button
                        type="button"
                        class="primary compact-btn"
                        onClick={() => {
                          void saveTab(tab().key, false).then((ok) => {
                            if (ok) {
                              patchTab(tab().key, (t) => ({
                                ...t,
                                viewMode: supportsPreviewKind(t.kind)
                                  ? "preview"
                                  : "read",
                              }));
                            }
                          });
                        }}
                      >
                        Save &amp; Done
                      </button>
                      <button
                        type="button"
                        class="danger-btn compact-btn"
                        onClick={() => {
                          revertTab(tab().key);
                          setConfirmExitEdit(false);
                          patchTab(tab().key, (t) => ({
                            ...t,
                            viewMode: supportsPreviewKind(t.kind)
                              ? "preview"
                              : "read",
                          }));
                        }}
                      >
                        Discard &amp; Exit
                      </button>
                      <button
                        type="button"
                        class="compact-btn"
                        onClick={() => setConfirmExitEdit(false)}
                      >
                        Keep Editing
                      </button>
                    </div>
                  </div>
                </Show>

                <Show when={tab().diskChanged && !tab().conflictEtag}>
                  <div class="warn-banner editor-banner">
                    <span>
                      <code>{tab().path}</code> updated on disk while you have
                      unsaved edits.
                    </span>
                    <div class="role-top-btns">
                      <button
                        type="button"
                        class="secondary compact-btn"
                        onClick={() => void reloadTab(tab().key)}
                      >
                        Reload from Disk
                      </button>
                      <button
                        type="button"
                        class="compact-btn"
                        onClick={() =>
                          patchTab(tab().key, (t) => ({
                            ...t,
                            diskChanged: false,
                          }))
                        }
                      >
                        Keep Local
                      </button>
                    </div>
                  </div>
                </Show>

                <Show when={tab().truncated}>
                  <div class="warn-banner editor-banner">
                    <span>
                      File exceeds 512 KB preview limit — opened read-only to
                      prevent truncation on save.
                    </span>
                  </div>
                </Show>

                <Show when={tab().conflictEtag}>
                  <div class="warn-banner editor-banner">
                    <span>
                      Conflict: <code>{tab().path}</code> changed on disk since
                      you opened it.
                    </span>
                    <div class="role-top-btns">
                      <button
                        type="button"
                        class="secondary compact-btn"
                        onClick={() => void reloadTab(tab().key)}
                      >
                        Reload from Disk
                      </button>
                      <button
                        type="button"
                        class="danger-btn compact-btn"
                        onClick={() => void saveTab(tab().key, true)}
                      >
                        Force Overwrite
                      </button>
                    </div>
                  </div>
                </Show>

                <Show when={tab().error && !tab().conflictEtag}>
                  <div class="banner-err editor-banner">{tab().error}</div>
                </Show>

                <div class="editor-content-area">
                  <Show
                    when={
                      tab().isImage ||
                      tab().isBinary ||
                      tab().viewMode === "preview"
                    }
                  >
                    <Show when={previewFileContent()}>
                      {(pf) => (
                        <div class="editor-preview-scroll">
                          <ReportViewer file={pf()} worktree={tab().worktree} />
                        </div>
                      )}
                    </Show>
                  </Show>

                  <Show
                    when={
                      !tab().isImage &&
                      !tab().isBinary &&
                      tab().viewMode === "read"
                    }
                  >
                    <ReadCodeView
                      content={tab().content}
                      language={tab().language}
                      wordWrap={editorSettings().wordWrap}
                      fontSize={editorSettings().fontSize}
                      selectedRange={selectedRange()}
                      onSelectRange={setSelectedRange}
                      onEnterEdit={
                        tab().editable
                          ? (ln) => enterEditMode(tab(), ln)
                          : undefined
                      }
                    />
                  </Show>

                  <Show
                    when={
                      !tab().isImage &&
                      !tab().isBinary &&
                      tab().viewMode === "edit"
                    }
                  >
                    <EditorEngineHost
                      docKey={tab().key}
                      value={tab().content}
                      language={tab().language}
                      readOnly={!tab().editable}
                      settings={editorSettings()}
                      cmFailed={cmFailed()}
                      onCmError={(err) => {
                        setCmFailed(true);
                        props.onNotice(
                          `Full editor failed to load; using Quick Editor (${String(err)})`
                        );
                      }}
                      onChange={(nextVal) =>
                        patchTab(tab().key, (t) => ({
                          ...t,
                          content: nextVal,
                        }))
                      }
                      onSave={() => void saveTab(tab().key, false)}
                      onLineRangeChange={setSelectedRange}
                      onSettingsChange={updateSettings}
                      onMountHandle={(h) => {
                        editorHandle = h;
                      }}
                    />
                  </Show>

                  <Show
                    when={
                      !tab().isImage &&
                      !tab().isBinary &&
                      tab().viewMode === "split"
                    }
                  >
                    <div class="editor-split">
                      <div class="editor-split-pane">
                        <EditorEngineHost
                          docKey={tab().key}
                          value={tab().content}
                          language={tab().language}
                          readOnly={!tab().editable}
                          settings={editorSettings()}
                          cmFailed={cmFailed()}
                          onCmError={(err) => {
                            setCmFailed(true);
                            props.onNotice(
                              `Full editor failed to load; using Quick Editor (${String(err)})`
                            );
                          }}
                          onChange={(nextVal) =>
                            patchTab(tab().key, (t) => ({
                              ...t,
                              content: nextVal,
                            }))
                          }
                          onSave={() => void saveTab(tab().key, false)}
                          onLineRangeChange={setSelectedRange}
                          onSettingsChange={updateSettings}
                          onMountHandle={(h) => {
                            editorHandle = h;
                          }}
                        />
                      </div>
                      <div class="editor-split-preview">
                        <Show when={previewFileContent()}>
                          {(pf) => (
                            <ReportViewer
                              file={pf()}
                              worktree={tab().worktree}
                            />
                          )}
                        </Show>
                      </div>
                    </div>
                  </Show>
                </div>
              </div>
            );
          }}
        </Show>
      </div>
    </section>
  );
}
