import { createEffect, createMemo, createSignal, For, onMount, Show } from "solid-js";
import type {
  BindingDetail,
  BindingInfo,
  ForkInfo,
  KernelCellEntry,
  KernelExecResponse,
  KernelStatusResponse,
  PromoteBindingsResult,
  RunnerNodeView,
  WorktreeInfo,
} from "../types";

export default function KernelPanel(props: {
  activeConversationId: string;
  worktrees: WorktreeInfo[];
  runners: RunnerNodeView[];
  initialNode?: string | null;
  nodeSelectToken?: number;
  statusEvent?: KernelStatusResponse | null;
  verifyRole?: string;
  onCiteId: (id: number) => void;
  onAskReferee: (prompt: string) => void;
  onSummaryChange?: (running: boolean, forksCount: number) => void;
}) {
  const verifyRoleName = () => props.verifyRole?.trim() || "Referee";
  const [selectedNode, setSelectedNode] = createSignal<string>(
    props.initialNode?.trim() || "local"
  );
  const [remoteWorktrees, setRemoteWorktrees] = createSignal<WorktreeInfo[]>(
    []
  );
  const [status, setStatus] = createSignal<KernelStatusResponse | null>(null);
  const [target, setTarget] = createSignal<"main" | string>("main");
  const [worktreeSel, setWorktreeSel] = createSignal<string>("");
  const [pythonBinInput, setPythonBinInput] = createSignal<string>("");
  const [forkLabelInput, setForkLabelInput] = createSignal<string>("");
  const [code, setCode] = createSignal<string>(
    "# Execute Python in main or an isolated COW fork\nimport sys\nsys.version.split()[0]"
  );
  const [timeoutSel, setTimeoutSel] = createSignal<string>("default");
  const [recordCell, setRecordCell] = createSignal<boolean>(false);
  const [busy, setBusy] = createSignal<boolean>(false);
  const [error, setError] = createSignal<string | null>(null);
  const [notice, setNotice] = createSignal<string | null>(null);

  const [selectedPromote, setSelectedPromote] = createSignal<string[]>([]);
  const [promoteRecordMsg, setPromoteRecordMsg] = createSignal<boolean>(true);
  const [inspected, setInspected] = createSignal<BindingDetail | null>(null);
  const [inspectLoading, setInspectLoading] = createSignal<boolean>(false);

  const syncStatus = (next: KernelStatusResponse) => {
    setStatus(next);
    if ((next.runner_node ?? "local") === "local") {
      props.onSummaryChange?.(next.status === "running", next.forks.length);
    }
    if (
      target() !== "main" &&
      !next.forks.some((f) => f.fork_id === target())
    ) {
      setTarget("main");
    }
  };

  const activeWorktrees = createMemo(() =>
    selectedNode() === "local" ? props.worktrees : remoteWorktrees()
  );

  const fetchNodeWorktrees = async (nodeId: string) => {
    if (nodeId === "local") {
      setRemoteWorktrees([]);
      return;
    }
    const res = await fetch(
      `/api/runners/${encodeURIComponent(nodeId)}/worktrees`
    );
    if (res.ok) {
      setRemoteWorktrees(await res.json());
    } else {
      setRemoteWorktrees([]);
    }
  };

  const fetchStatus = async (nodeOverride?: string) => {
    const node = nodeOverride ?? selectedNode();
    setError(null);
    const qs =
      node && node !== "local" ? `?node=${encodeURIComponent(node)}` : "";
    const res = await fetch(`/api/kernel/status${qs}`);
    if (res.ok) {
      const data: KernelStatusResponse = await res.json();
      syncStatus(data);
      if (data.cwd_label && data.cwd_label !== "repo") {
        setWorktreeSel(data.cwd_label);
      } else {
        setWorktreeSel("");
      }
    } else {
      setStatus(null);
      setError((await res.text()) || `Failed querying kernel on ${node}`);
    }
  };

  onMount(() => {
    void fetchStatus();
    if (selectedNode() !== "local") {
      void fetchNodeWorktrees(selectedNode());
    }
  });

  createEffect(() => {
    const tok = props.nodeSelectToken ?? 0;
    const reqNode = props.initialNode?.trim();
    if (tok > 0 && reqNode) {
      setSelectedNode(reqNode);
      setTarget("main");
      setSelectedPromote([]);
      setInspected(null);
      void fetchStatus(reqNode);
      void fetchNodeWorktrees(reqNode);
    }
  });

  createEffect(() => {
    const evt = props.statusEvent;
    if (evt && (evt.runner_node ?? "local") === selectedNode()) {
      syncStatus(evt);
    }
  });

  const activeFork = createMemo<ForkInfo | undefined>(() => {
    const t = target();
    if (t === "main") return undefined;
    return status()?.forks.find((f) => f.fork_id === t);
  });

  const activeBindings = createMemo<BindingInfo[]>(() => {
    const st = status();
    if (!st) return [];
    const fork = activeFork();
    return fork ? fork.bindings : st.main_bindings;
  });

  const mainBindingMap = createMemo(() => {
    const map = new Map<string, BindingInfo>();
    for (const b of status()?.main_bindings ?? []) {
      map.set(b.name, b);
    }
    return map;
  });

  const bindingBadge = (b: BindingInfo): "new" | "changed" | null => {
    if (!activeFork()) return null;
    const orig = mainBindingMap().get(b.name);
    if (!orig) return "new";
    if (orig.kind !== b.kind || orig.summary !== b.summary) return "changed";
    return null;
  };

  const filteredCells = createMemo<KernelCellEntry[]>(() => {
    const all = status()?.cells ?? [];
    return [...all].reverse();
  });

  const startOrRestart = async (endpoint: "start" | "restart") => {
    setBusy(true);
    setError(null);
    setNotice(null);
    try {
      const res = await fetch(`/api/kernel/${endpoint}`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          python_bin: pythonBinInput().trim() || null,
          worktree: worktreeSel() || null,
          node: selectedNode() === "local" ? null : selectedNode(),
        }),
      });
      if (!res.ok) {
        setError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const data: KernelStatusResponse = await res.json();
      syncStatus(data);
      setNotice(
        endpoint === "restart"
          ? `Kernel restarted (pid ${data.pid ?? "?"})`
          : `Kernel running (pid ${data.pid ?? "?"})`
      );
    } finally {
      setBusy(false);
    }
  };

  const stopKernel = async () => {
    setBusy(true);
    setError(null);
    try {
      const res = await fetch("/api/kernel/stop", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          node: selectedNode() === "local" ? null : selectedNode(),
        }),
      });
      if (res.ok) {
        syncStatus(await res.json());
        setNotice("Kernel stopped");
      }
    } finally {
      setBusy(false);
    }
  };

  const createFork = async () => {
    setBusy(true);
    setError(null);
    setNotice(null);
    try {
      const res = await fetch("/api/kernel/forks", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          label: forkLabelInput().trim() || null,
          node: selectedNode() === "local" ? null : selectedNode(),
        }),
      });
      if (!res.ok) {
        setError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const fork: ForkInfo = await res.json();
      setForkLabelInput("");
      await fetchStatus();
      setTarget(fork.fork_id);
      setSelectedPromote([]);
      setNotice(`Forked COW worker ${fork.fork_id} (pid ${fork.pid})`);
    } finally {
      setBusy(false);
    }
  };

  const closeFork = async (forkId: string) => {
    setBusy(true);
    setError(null);
    try {
      const qs =
        selectedNode() !== "local"
          ? `?node=${encodeURIComponent(selectedNode())}`
          : "";
      const res = await fetch(
        `/api/kernel/forks/${encodeURIComponent(forkId)}${qs}`,
        { method: "DELETE" }
      );
      if (!res.ok) {
        setError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      if (target() === forkId) {
        setTarget("main");
        setSelectedPromote([]);
      }
      await fetchStatus();
    } finally {
      setBusy(false);
    }
  };

  const runCell = async (e?: Event) => {
    e?.preventDefault();
    if (!code().trim() || busy()) return;
    setBusy(true);
    setError(null);
    setNotice(null);
    try {
      const timeoutVal =
        timeoutSel() === "default" ? null : Number(timeoutSel());
      const res = await fetch("/api/kernel/exec", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          fork_id: target() === "main" ? null : target(),
          code: code(),
          timeout_secs: timeoutVal,
          record_message: recordCell(),
          conversation_id: props.activeConversationId,
          node: selectedNode() === "local" ? null : selectedNode(),
        }),
      });
      if (!res.ok) {
        setError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const data: KernelExecResponse = await res.json();
      syncStatus(data.status);
      if (data.cell.message_id) {
        setNotice(`Recorded cell as #${data.cell.message_id}`);
      }
    } finally {
      setBusy(false);
    }
  };

  const togglePromoteName = (name: string) => {
    setSelectedPromote((prev) =>
      prev.includes(name) ? prev.filter((x) => x !== name) : [...prev, name]
    );
  };

  const promoteSelected = async () => {
    const fork = activeFork();
    const names = selectedPromote();
    if (!fork || names.length === 0) return;
    setBusy(true);
    setError(null);
    setNotice(null);
    try {
      const res = await fetch(
        `/api/kernel/forks/${encodeURIComponent(fork.fork_id)}/promote`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            names,
            record_message: promoteRecordMsg(),
            conversation_id: props.activeConversationId,
            node: selectedNode() === "local" ? null : selectedNode(),
          }),
        }
      );
      if (!res.ok) {
        setError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const data: PromoteBindingsResult = await res.json();
      await fetchStatus();
      setSelectedPromote([]);
      if (data.failed.length > 0) {
        const failMsg = data.failed
          .map((f) => `${f.name}: ${f.error}`)
          .join("; ");
        setError(
          `Promoted ${data.promoted.length} binding(s); failed: ${failMsg}`
        );
      } else {
        setNotice(`Promoted to main: ${data.promoted.join(", ")}`);
      }
    } finally {
      setBusy(false);
    }
  };

  const inspectBinding = async (name: string) => {
    setInspectLoading(true);
    setError(null);
    try {
      const params = new URLSearchParams({ name });
      if (target() !== "main") {
        params.set("fork_id", target());
      }
      if (selectedNode() !== "local") {
        params.set("node", selectedNode());
      }
      const res = await fetch(`/api/kernel/inspect?${params.toString()}`);
      if (!res.ok) {
        setError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      setInspected(await res.json());
    } finally {
      setInspectLoading(false);
    }
  };

  const saveCellAsMessage = async (cellId: string) => {
    setError(null);
    const res = await fetch(
      `/api/kernel/cells/${encodeURIComponent(cellId)}/record`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          conversation_id: props.activeConversationId,
          node: selectedNode() === "local" ? null : selectedNode(),
        }),
      }
    );
    if (!res.ok) {
      setError((await res.text()) || `HTTP ${res.status}`);
      return;
    }
    const msg = await res.json();
    await fetchStatus();
    setNotice(`Saved cell as #${msg.id}`);
  };

  return (
    <section class="panel kernel-panel">
      <div class="review-topbar">
        <div>
          <h3>Python COW Kernel</h3>
          <p class="muted studio-sub">
            Copy-on-write <code>os.fork()</code> isolation for independent
            verification and explicit binding promotion.
          </p>
        </div>
        <div class="studio-actions">
          <span class="pill model-pill">node: {selectedNode()}</span>
          <span
            class={`pill ${
              status()?.status === "running"
                ? "ok-pill"
                : status()?.status === "error"
                ? "verdict"
                : "muted"
            }`}
          >
            {status()?.status ?? "stopped"}
            <Show when={status()?.pid}>{(pid) => ` · pid ${pid()}`}</Show>
          </span>
          <Show when={status()?.python_version}>
            {(ver) => <span class="pill muted">Python {ver()}</span>}
          </Show>
          <Show when={status()?.cwd_label}>
            {(lbl) => <span class="pill muted">cwd: {lbl()}</span>}
          </Show>
        </div>
      </div>

      <div class="card kernel-controls-card">
        <div class="field-grid">
          <label class="field">
            <span>Execution Node</span>
            <select
              value={selectedNode()}
              onChange={(e) => {
                const next = e.currentTarget.value;
                setSelectedNode(next);
                setTarget("main");
                setSelectedPromote([]);
                setInspected(null);
                void fetchStatus(next);
                void fetchNodeWorktrees(next);
              }}
            >
              <option value="local">local (Hub)</option>
              <For each={props.runners.filter((r) => !r.is_local)}>
                {(r) => (
                  <option value={r.id}>
                    {r.id} — {r.name}
                    {!r.enabled ? " (disabled)" : ""}
                  </option>
                )}
              </For>
            </select>
          </label>
          <label class="field">
            <span>Working Directory (Repo or Worktree)</span>
            <select
              value={worktreeSel()}
              onChange={(e) => setWorktreeSel(e.currentTarget.value)}
            >
              <option value="">repo (project root)</option>
              <For each={activeWorktrees()}>
                {(wt) => <option value={wt.slug}>{wt.slug}</option>}
              </For>
            </select>
          </label>
          <label class="field">
            <span>Python Binary Override (optional)</span>
            <input
              type="text"
              placeholder={status()?.python_bin || ".venv/bin/python3"}
              value={pythonBinInput()}
              onInput={(e) => setPythonBinInput(e.currentTarget.value)}
            />
          </label>
          <label class="field">
            <span>New Fork Label (optional)</span>
            <input
              type="text"
              placeholder="e.g. referee-null"
              value={forkLabelInput()}
              onInput={(e) => setForkLabelInput(e.currentTarget.value)}
            />
          </label>
        </div>

        <div class="wt-action-bar">
          <Show
            when={status()?.status === "running"}
            fallback={
              <button
                type="button"
                class="primary compact-btn"
                disabled={busy() || status()?.enabled === false}
                onClick={() => void startOrRestart("start")}
              >
                Start Kernel
              </button>
            }
          >
            <button
              type="button"
              class="compact-btn"
              disabled={busy()}
              onClick={() => void startOrRestart("restart")}
            >
              Restart
            </button>
            <button
              type="button"
              class="danger-btn"
              disabled={busy()}
              onClick={() => void stopKernel()}
            >
              Stop
            </button>
          </Show>
          <button
            type="button"
            class="primary compact-btn"
            disabled={busy() || status()?.enabled === false}
            onClick={() => void createFork()}
          >
            + Fork (COW)
          </button>
          <button
            type="button"
            class="compact-btn"
            onClick={() => void fetchStatus()}
          >
            Refresh
          </button>
          <span class="muted mono-small">bin: {status()?.python_bin}</span>
        </div>
      </div>

      <Show when={error()}>
        <div class="banner-err">{error()}</div>
      </Show>
      <Show when={notice()}>
        <div class="banner-ok">{notice()}</div>
      </Show>
      <Show when={status()?.last_error}>
        {(le) => <div class="banner-err">Last kernel error: {le()}</div>}
      </Show>

      <div class="kernel-target-strip">
        <button
          type="button"
          class={`chip-btn ${target() === "main" ? "active-chip" : ""}`}
          onClick={() => {
            setTarget("main");
            setSelectedPromote([]);
          }}
        >
          main ({status()?.main_bindings.length ?? 0} vars)
        </button>
        <For each={status()?.forks ?? []}>
          {(fork) => (
            <div class="kernel-fork-chip-wrap">
              <button
                type="button"
                class={`chip-btn ${
                  target() === fork.fork_id ? "active-chip" : ""
                }`}
                onClick={() => {
                  setTarget(fork.fork_id);
                  setSelectedPromote([]);
                }}
              >
                fork:{fork.label || fork.fork_id} ({fork.bindings.length} vars ·{" "}
                {fork.exec_count} runs)
              </button>
              <button
                type="button"
                class="fork-close-x"
                title="Close fork"
                onClick={() => void closeFork(fork.fork_id)}
              >
                ×
              </button>
            </div>
          )}
        </For>
      </div>

      <div class="kernel-layout">
        <div class="kernel-editor-col">
          <form class="card kernel-cell-form" onSubmit={runCell}>
            <div class="wt-files-hdr">
              <strong>
                Target:{" "}
                {activeFork()
                  ? `COW Fork ${activeFork()!.label || activeFork()!.fork_id} (isolated)`
                  : "Main Namespace"}
              </strong>
              <div class="kernel-cell-opts">
                <label class="mode-select-wrap">
                  <span class="muted">timeout</span>
                  <select
                    value={timeoutSel()}
                    onChange={(e) => setTimeoutSel(e.currentTarget.value)}
                  >
                    <option value="default">
                      default ({status()?.timeout_secs ?? 60}s)
                    </option>
                    <option value="5">5s</option>
                    <option value="30">30s</option>
                    <option value="120">120s</option>
                  </select>
                </label>
                <label class="checkbox-row">
                  <input
                    type="checkbox"
                    checked={recordCell()}
                    onChange={(e) => setRecordCell(e.currentTarget.checked)}
                  />
                  <span>Record as #ID Cell</span>
                </label>
              </div>
            </div>
            <textarea
              class="kernel-code-input"
              rows={6}
              placeholder="Write Python code... (Ctrl/Cmd+Enter to run)"
              value={code()}
              onInput={(e) => setCode(e.currentTarget.value)}
              onKeyDown={(e) => {
                if ((e.ctrlKey || e.metaKey) && e.key === "Enter") {
                  e.preventDefault();
                  void runCell();
                }
              }}
            />
            <div class="composer-actions">
              <button
                type="submit"
                class="primary"
                disabled={busy() || !code().trim()}
              >
                {busy()
                  ? "Running..."
                  : activeFork()
                  ? `Run in Fork (${activeFork()!.fork_id})`
                  : "Run in Main"}
              </button>
            </div>
          </form>

          <div class="kernel-history">
            <Show
              when={filteredCells().length > 0}
              fallback={
                <div class="card muted">
                  No kernel cells executed yet. Run code above in{" "}
                  <code>main</code> or fork a COW sandbox to test hypotheses
                  safely.
                </div>
              }
            >
              <For each={filteredCells()}>
                {(cell) => (
                  <article
                    class={`card kernel-cell-card ${
                      cell.error ? "has-error" : ""
                    }`}
                  >
                    <div class="card-meta">
                      <span class="pill model-pill">{cell.target}</span>
                      <span class="pill muted">{cell.duration_ms} ms</span>
                      <Show when={cell.fork_terminated}>
                        <span class="pill verdict">fork terminated</span>
                      </Show>
                      <Show when={cell.message_id}>
                        {(mid) => (
                          <button
                            type="button"
                            class="id-btn"
                            onClick={() => props.onCiteId(mid())}
                          >
                            #{mid()}
                          </button>
                        )}
                      </Show>
                    </div>
                    <pre class="kernel-cell-code">{cell.code}</pre>
                    <Show when={cell.stdout}>
                      <div class="kernel-out-block">
                        <span class="muted mono-small">stdout</span>
                        <pre class="card-body">{cell.stdout}</pre>
                      </div>
                    </Show>
                    <Show when={cell.value !== undefined && cell.value !== null}>
                      <div class="kernel-out-block">
                        <span class="muted mono-small">value</span>
                        <pre class="card-body kernel-val">{cell.value}</pre>
                      </div>
                    </Show>
                    <Show when={cell.stderr}>
                      <div class="kernel-out-block">
                        <span class="muted mono-small">stderr</span>
                        <pre class="card-body">{cell.stderr}</pre>
                      </div>
                    </Show>
                    <Show when={cell.error}>
                      <div class="kernel-out-block kernel-err-block">
                        <span class="mono-small">error</span>
                        <pre class="card-body">{cell.error}</pre>
                      </div>
                    </Show>
                    <div class="card-actions-bar">
                      <button
                        type="button"
                        class="link-btn"
                        onClick={() => setCode(cell.code)}
                      >
                        Reuse Code
                      </button>
                      <Show
                        when={cell.message_id}
                        fallback={
                          <button
                            type="button"
                            class="link-btn"
                            onClick={() => void saveCellAsMessage(cell.id)}
                          >
                            Save as #ID Cell
                          </button>
                        }
                      >
                        {(mid) => (
                          <>
                            <button
                              type="button"
                              class="link-btn"
                              onClick={() => props.onCiteId(mid())}
                            >
                              Cite #{mid()}
                            </button>
                            <button
                              type="button"
                              class="link-btn"
                              onClick={() =>
                                props.onAskReferee(
                                  `@${verifyRoleName()} verify kernel cell #${mid()}`
                                )
                              }
                            >
                              Verify (@{verifyRoleName()})
                            </button>
                          </>
                        )}
                      </Show>
                    </div>
                  </article>
                )}
              </For>
            </Show>
          </div>
        </div>

        <aside class="card kernel-bindings-col">
          <div class="wt-files-hdr">
            <strong>
              Bindings ({activeFork() ? `fork:${activeFork()!.fork_id}` : "main"})
            </strong>
            <span class="pill muted">{activeBindings().length}</span>
          </div>

          <Show when={activeFork()}>
            <div class="kernel-promote-bar">
              <label class="checkbox-row">
                <input
                  type="checkbox"
                  checked={promoteRecordMsg()}
                  onChange={(e) => setPromoteRecordMsg(e.currentTarget.checked)}
                />
                <span>Log promotion to Stream</span>
              </label>
              <button
                type="button"
                class="primary compact-btn"
                disabled={busy() || selectedPromote().length === 0}
                onClick={() => void promoteSelected()}
              >
                Promote Selected ({selectedPromote().length}) → Main
              </button>
            </div>
          </Show>

          <Show
            when={activeBindings().length > 0}
            fallback={
              <p class="muted side-empty">
                No bindings in this namespace yet.
              </p>
            }
          >
            <div class="kernel-bindings-list">
              <For each={activeBindings()}>
                {(b) => {
                  const badge = bindingBadge(b);
                  return (
                    <div class="kernel-binding-row">
                      <div class="kernel-binding-top">
                        <div class="wt-file-label">
                          <Show when={activeFork()}>
                            <input
                              type="checkbox"
                              checked={selectedPromote().includes(b.name)}
                              onChange={() => togglePromoteName(b.name)}
                            />
                          </Show>
                          <button
                            type="button"
                            class="link-btn mono-small"
                            onClick={() => void inspectBinding(b.name)}
                          >
                            {b.name}
                          </button>
                        </div>
                        <div class="role-top-btns">
                          <Show when={badge === "new"}>
                            <span class="pill ok-pill">new</span>
                          </Show>
                          <Show when={badge === "changed"}>
                            <span class="pill verdict">changed</span>
                          </Show>
                          <span class="pill muted">{b.kind}</span>
                          <Show when={b.size_hint}>
                            {(sh) => <span class="pill muted">{sh()}</span>}
                          </Show>
                        </div>
                      </div>
                      <div class="kernel-binding-summary mono-small muted">
                        {b.summary}
                      </div>
                    </div>
                  );
                }}
              </For>
            </div>
          </Show>

          <Show when={inspectLoading()}>
            <p class="muted mono-small">Inspecting binding...</p>
          </Show>

          <Show when={inspected()}>
            {(det) => (
              <div class="kernel-inspect-box">
                <div class="wt-files-hdr">
                  <strong>
                    Inspect: <code>{det().name}</code>
                  </strong>
                  <button
                    type="button"
                    class="link-btn"
                    onClick={() => setInspected(null)}
                  >
                    Close
                  </button>
                </div>
                <Show
                  when={det().found}
                  fallback={<p class="muted">Binding not found.</p>}
                >
                  <div class="wt-status-bar">
                    <span class="pill muted">{det().kind}</span>
                    <Show when={det().module}>
                      {(m) => <span class="pill muted">{m()}</span>}
                    </Show>
                    <Show when={det().dtype}>
                      {(dt) => <span class="pill muted">dtype: {dt()}</span>}
                    </Show>
                    <Show when={det().shape}>
                      {(sh) => (
                        <span class="pill muted">
                          shape: ({sh().join(", ")})
                        </span>
                      )}
                    </Show>
                    <Show when={det().length !== null && det().length !== undefined}>
                      <span class="pill muted">len: {det().length}</span>
                    </Show>
                  </div>
                  <pre class="md-code">{det().repr}</pre>
                  <Show when={det().doc}>
                    {(doc) => (
                      <details class="adv-details">
                        <summary>Docstring</summary>
                        <pre class="tool-io">{doc()}</pre>
                      </details>
                    )}
                  </Show>
                  <Show when={det().attributes.length > 0}>
                    <details class="adv-details">
                      <summary>
                        Attributes ({det().attributes.length})
                      </summary>
                      <div class="kv-pills" style="margin-top:6px">
                        <For each={det().attributes}>
                          {(attr) => <span class="kv-pill">{attr}</span>}
                        </For>
                      </div>
                    </details>
                  </Show>
                </Show>
              </div>
            )}
          </Show>
        </aside>
      </div>
    </section>
  );
}
