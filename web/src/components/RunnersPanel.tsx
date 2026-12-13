import { createSignal, For, Show } from "solid-js";
import type {
  RunnerNodeView,
  RunnerTransport,
  WorktreeInfo,
} from "../types";

function formatTransport(t?: RunnerTransport | null): string {
  if (!t) return "in-process hub";
  if (t.kind === "tcp") return `tcp://${t.address}`;
  if (t.kind === "ssh") {
    const portPart = t.port ? `:${t.port}` : "";
    return `ssh://${t.destination}${portPart}/${t.project_path}`;
  }
  return `stdio: ${[t.program, ...(t.args ?? [])].join(" ")}`;
}

export default function RunnersPanel(props: {
  runners: RunnerNodeView[];
  onRefreshRunners: () => void;
  onOpenKernel: (nodeId: string) => void;
}) {
  const [probingAll, setProbingAll] = createSignal(false);
  const [probingId, setProbingId] = createSignal<string | null>(null);
  const [err, setErr] = createSignal<string | null>(null);
  const [notice, setNotice] = createSignal<string | null>(null);

  // Expanded inline worktrees per node ID
  const [wtOpenId, setWtOpenId] = createSignal<string | null>(null);
  const [wtByNode, setWtByNode] = createSignal<Record<string, WorktreeInfo[]>>(
    {}
  );
  const [wtLoading, setWtLoading] = createSignal(false);

  // Add / Edit form state
  const [formOpen, setFormOpen] = createSignal(false);
  const [editingId, setEditingId] = createSignal<string | null>(null);
  const [nodeId, setNodeId] = createSignal("");
  const [nodeName, setNodeName] = createSignal("");
  const [transportKind, setTransportKind] = createSignal<
    "tcp" | "ssh" | "stdio"
  >("tcp");
  const [tcpAddress, setTcpAddress] = createSignal("127.0.0.1:7421");
  const [sshDest, setSshDest] = createSignal("");
  const [sshPort, setSshPort] = createSignal("");
  const [sshProjectPath, setSshProjectPath] = createSignal("~/code/project");
  const [sshBinary, setSshBinary] = createSignal("");
  const [stdioProgram, setStdioProgram] = createSignal("args0");
  const [stdioArgs, setStdioArgs] = createSignal("runner --stdio --project .");
  const [authTokenEnv, setAuthTokenEnv] = createSignal("ARGS0_RUNNER_TOKEN");
  const [authToken, setAuthToken] = createSignal("");
  const [clearAuthToken, setClearAuthToken] = createSignal(false);
  const [tagsText, setTagsText] = createSignal("gpu");
  const [timeoutSecs, setTimeoutSecs] = createSignal("30");
  const [enabled, setEnabled] = createSignal(true);
  const [saving, setSaving] = createSignal(false);

  const openCreateForm = () => {
    setEditingId(null);
    setNodeId("");
    setNodeName("");
    setTransportKind("tcp");
    setTcpAddress("127.0.0.1:7421");
    setSshDest("");
    setSshPort("");
    setSshProjectPath("~/code/project");
    setSshBinary("");
    setStdioProgram("args0");
    setStdioArgs("runner --stdio --project .");
    setAuthTokenEnv("ARGS0_RUNNER_TOKEN");
    setAuthToken("");
    setClearAuthToken(false);
    setTagsText("gpu");
    setTimeoutSecs("30");
    setEnabled(true);
    setErr(null);
    setFormOpen(true);
  };

  const openEditForm = (r: RunnerNodeView) => {
    setEditingId(r.id);
    setNodeId(r.id);
    setNodeName(r.name);
    const t = r.transport;
    if (t?.kind === "ssh") {
      setTransportKind("ssh");
      setSshDest(t.destination);
      setSshPort(t.port ? String(t.port) : "");
      setSshProjectPath(t.project_path);
      setSshBinary(t.binary ?? "");
    } else if (t?.kind === "stdio") {
      setTransportKind("stdio");
      setStdioProgram(t.program);
      setStdioArgs((t.args ?? []).join(" "));
    } else {
      setTransportKind("tcp");
      setTcpAddress(t?.kind === "tcp" ? t.address : "127.0.0.1:7421");
    }
    setAuthTokenEnv(r.auth_token_env ?? "");
    setAuthToken("");
    setClearAuthToken(false);
    setTagsText((r.tags ?? []).join(", "));
    setTimeoutSecs(String(r.timeout_secs || 30));
    setEnabled(r.enabled);
    setErr(null);
    setFormOpen(true);
  };

  const buildTransport = (): RunnerTransport => {
    const kind = transportKind();
    if (kind === "tcp") {
      return { kind: "tcp", address: tcpAddress().trim() };
    }
    if (kind === "ssh") {
      const p = sshPort().trim();
      return {
        kind: "ssh",
        destination: sshDest().trim(),
        port: p ? Number(p) || null : null,
        project_path: sshProjectPath().trim(),
        binary: sshBinary().trim() || null,
      };
    }
    return {
      kind: "stdio",
      program: stdioProgram().trim(),
      args: stdioArgs()
        .trim()
        .split(/\s+/)
        .filter(Boolean),
    };
  };

  const saveRunner = async (e: Event) => {
    e.preventDefault();
    setSaving(true);
    setErr(null);
    setNotice(null);
    try {
      const payload = {
        id: editingId() ? undefined : nodeId().trim(),
        name: nodeName().trim(),
        transport: buildTransport(),
        auth_token_env: authTokenEnv().trim() || null,
        auth_token: authToken().trim() || null,
        clear_auth_token: clearAuthToken(),
        tags: tagsText()
          .split(",")
          .map((t) => t.trim())
          .filter(Boolean),
        enabled: enabled(),
        timeout_secs: Math.max(3, Number(timeoutSecs()) || 30),
      };
      const isEdit = Boolean(editingId());
      const url = isEdit
        ? `/api/runners/${encodeURIComponent(editingId()!)}`
        : "/api/runners";
      const res = await fetch(url, {
        method: isEdit ? "PUT" : "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      if (!res.ok) {
        setErr((await res.text()) || "Failed saving runner node");
        return;
      }
      setFormOpen(false);
      setNotice(
        isEdit
          ? `Updated runner node "${editingId()}"`
          : `Added runner node "${nodeId().trim()}"`
      );
      props.onRefreshRunners();
    } catch (error) {
      setErr(String(error));
    } finally {
      setSaving(false);
    }
  };

  const probeAll = async () => {
    setProbingAll(true);
    setErr(null);
    try {
      const res = await fetch("/api/runners/probe", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: "{}",
      });
      if (!res.ok) {
        setErr((await res.text()) || "Probe failed");
      } else {
        props.onRefreshRunners();
      }
    } finally {
      setProbingAll(false);
    }
  };

  const probeOne = async (id: string) => {
    setProbingId(id);
    setErr(null);
    try {
      const res = await fetch("/api/runners/probe", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ id }),
      });
      if (!res.ok) {
        setErr((await res.text()) || `Probe failed for ${id}`);
      } else {
        props.onRefreshRunners();
      }
    } finally {
      setProbingId(null);
    }
  };

  const toggleEnabled = async (r: RunnerNodeView) => {
    if (r.is_local || !r.transport) return;
    setErr(null);
    const res = await fetch(`/api/runners/${encodeURIComponent(r.id)}`, {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        name: r.name,
        transport: r.transport,
        auth_token_env: r.auth_token_env ?? null,
        auth_token: null,
        clear_auth_token: false,
        tags: r.tags,
        enabled: !r.enabled,
        timeout_secs: r.timeout_secs || 30,
      }),
    });
    if (!res.ok) {
      setErr((await res.text()) || "Failed toggling runner");
      return;
    }
    props.onRefreshRunners();
  };

  const deleteRunner = async (id: string) => {
    setErr(null);
    const res = await fetch(`/api/runners/${encodeURIComponent(id)}`, {
      method: "DELETE",
    });
    if (!res.ok) {
      setErr((await res.text()) || `Failed deleting runner ${id}`);
      return;
    }
    setNotice(`Deleted runner node "${id}"`);
    props.onRefreshRunners();
  };

  const toggleWorktrees = async (id: string) => {
    if (wtOpenId() === id) {
      setWtOpenId(null);
      return;
    }
    setWtOpenId(id);
    setWtLoading(true);
    try {
      const res = await fetch(
        `/api/runners/${encodeURIComponent(id)}/worktrees`
      );
      if (res.ok) {
        const wts: WorktreeInfo[] = await res.json();
        setWtByNode((prev) => ({ ...prev, [id]: wts }));
      } else {
        setErr((await res.text()) || `Failed fetching worktrees for ${id}`);
      }
    } finally {
      setWtLoading(false);
    }
  };

  return (
    <div class="runners-panel">
      <div class="opt-header">
        <div>
          <h2>Multi-Machine Runner Nodes</h2>
          <p class="muted">
            Route <code>@Role</code> ACP turns and Python COW kernels to
            remote GPU or compute workstations over TCP, SSH, or stdio.
          </p>
        </div>
        <div class="runner-hdr-actions">
          <button
            type="button"
            class="secondary compact-btn"
            onClick={() => void probeAll()}
            disabled={probingAll()}
          >
            {probingAll() ? "Probing..." : "Probe All"}
          </button>
          <button
            type="button"
            class="primary compact-btn"
            onClick={openCreateForm}
          >
            + Add Runner Node
          </button>
        </div>
      </div>

      <Show when={err()}>{(e) => <div class="alert-err">{e()}</div>}</Show>
      <Show when={notice()}>{(n) => <div class="alert-ok">{n()}</div>}</Show>

      <Show when={formOpen()}>
        <form class="card opt-form" onSubmit={saveRunner}>
          <div class="opt-section-hdr">
            <h3>
              {editingId()
                ? `Edit Runner Node (${editingId()})`
                : "Add Remote Runner Node"}
            </h3>
            <button
              type="button"
              class="link-btn"
              onClick={() => setFormOpen(false)}
            >
              Cancel
            </button>
          </div>

          <div class="form-grid">
            <label>
              <span>Node ID (`[a-zA-Z0-9_-]`)</span>
              <input
                type="text"
                placeholder="gpu-box"
                value={nodeId()}
                disabled={Boolean(editingId())}
                onInput={(e) => setNodeId(e.currentTarget.value)}
                required
              />
            </label>
            <label>
              <span>Display Name</span>
              <input
                type="text"
                placeholder="Lab A100 Workstation"
                value={nodeName()}
                onInput={(e) => setNodeName(e.currentTarget.value)}
                required
              />
            </label>
            <label>
              <span>Transport</span>
              <select
                value={transportKind()}
                onChange={(e) =>
                  setTransportKind(
                    e.currentTarget.value as "tcp" | "ssh" | "stdio"
                  )
                }
              >
                <option value="tcp">TCP (Direct / Tailscale)</option>
                <option value="ssh">SSH Tunnel (`args0 runner --stdio`)</option>
                <option value="stdio">Local Stdio Subprocess</option>
              </select>
            </label>
            <label>
              <span>Timeout (secs)</span>
              <input
                type="number"
                min="3"
                value={timeoutSecs()}
                onInput={(e) => setTimeoutSecs(e.currentTarget.value)}
              />
            </label>
          </div>

          <Show when={transportKind() === "tcp"}>
            <div class="form-grid">
              <label class="span-2">
                <span>TCP Address (`host:port`)</span>
                <input
                  type="text"
                  placeholder="100.64.0.12:7421"
                  value={tcpAddress()}
                  onInput={(e) => setTcpAddress(e.currentTarget.value)}
                  required
                />
              </label>
            </div>
          </Show>

          <Show when={transportKind() === "ssh"}>
            <div class="form-grid">
              <label>
                <span>SSH Destination (`user@host`)</span>
                <input
                  type="text"
                  placeholder="debjit@popos-gpu"
                  value={sshDest()}
                  onInput={(e) => setSshDest(e.currentTarget.value)}
                  required
                />
              </label>
              <label>
                <span>SSH Port (optional)</span>
                <input
                  type="number"
                  placeholder="22"
                  value={sshPort()}
                  onInput={(e) => setSshPort(e.currentTarget.value)}
                />
              </label>
              <label>
                <span>Remote Project Path</span>
                <input
                  type="text"
                  placeholder="~/code/sri"
                  value={sshProjectPath()}
                  onInput={(e) => setSshProjectPath(e.currentTarget.value)}
                  required
                />
              </label>
              <label>
                <span>Remote `args0` Binary (optional)</span>
                <input
                  type="text"
                  placeholder="args0"
                  value={sshBinary()}
                  onInput={(e) => setSshBinary(e.currentTarget.value)}
                />
              </label>
            </div>
          </Show>

          <Show when={transportKind() === "stdio"}>
            <div class="form-grid">
              <label>
                <span>Program</span>
                <input
                  type="text"
                  value={stdioProgram()}
                  onInput={(e) => setStdioProgram(e.currentTarget.value)}
                  required
                />
              </label>
              <label>
                <span>Args (space-separated)</span>
                <input
                  type="text"
                  value={stdioArgs()}
                  onInput={(e) => setStdioArgs(e.currentTarget.value)}
                />
              </label>
            </div>
          </Show>

          <div class="form-grid">
            <label>
              <span>Auth Token Env Var (recommended)</span>
              <input
                type="text"
                placeholder="ARGS0_RUNNER_TOKEN"
                value={authTokenEnv()}
                onInput={(e) => setAuthTokenEnv(e.currentTarget.value)}
              />
            </label>
            <label>
              <span>
                Inline Auth Token{" "}
                {editingId() ? "(blank keeps existing)" : "(optional)"}
              </span>
              <input
                type="password"
                placeholder="shared-secret"
                value={authToken()}
                onInput={(e) => setAuthToken(e.currentTarget.value)}
              />
            </label>
            <label>
              <span>Tags (comma-separated)</span>
              <input
                type="text"
                placeholder="gpu, a100, sri"
                value={tagsText()}
                onInput={(e) => setTagsText(e.currentTarget.value)}
              />
            </label>
            <div class="checkbox-stack">
              <label class="checkbox-inline">
                <input
                  type="checkbox"
                  checked={enabled()}
                  onChange={(e) => setEnabled(e.currentTarget.checked)}
                />
                <span>Enabled</span>
              </label>
              <Show when={editingId()}>
                <label class="checkbox-inline">
                  <input
                    type="checkbox"
                    checked={clearAuthToken()}
                    onChange={(e) => setClearAuthToken(e.currentTarget.checked)}
                  />
                  <span>Clear stored inline token</span>
                </label>
              </Show>
            </div>
          </div>

          <div class="form-actions">
            <button type="submit" class="primary" disabled={saving()}>
              {saving() ? "Saving..." : editingId() ? "Save Node" : "Add Node"}
            </button>
          </div>
        </form>
      </Show>

      <div class="runner-grid">
        <For each={props.runners}>
          {(r) => {
            const st = () => r.status;
            const dotClass = () => {
              if (!r.enabled) return "offline";
              if (!st()) return "unprobed";
              return st()!.online ? "online" : "offline";
            };
            const worktrees = () => wtByNode()[r.id] ?? [];
            return (
              <article class={`card runner-card ${!r.enabled ? "disabled-card" : ""}`}>
                <div class="runner-card-hdr">
                  <div class="runner-title-row">
                    <span class={`status-dot ${dotClass()}`} />
                    <strong>{r.name}</strong>
                    <span class="pill muted mono-small">{r.id}</span>
                    <Show when={r.is_local}>
                      <span class="pill ok-pill">hub</span>
                    </Show>
                    <Show when={!r.enabled}>
                      <span class="pill verdict">disabled</span>
                    </Show>
                    <For each={r.tags}>
                      {(tag) => <span class="pill model-pill">{tag}</span>}
                    </For>
                  </div>
                  <Show when={st()?.latency_ms !== null && st()?.latency_ms !== undefined}>
                    <span class="muted mono-small">{st()!.latency_ms} ms</span>
                  </Show>
                </div>

                <div class="runner-transport mono-small muted">
                  {formatTransport(r.transport)}
                </div>

                <Show when={st()?.hardware}>
                  {(hw) => (
                    <div class="runner-hw">
                      <span>
                        {hw().hostname} · {hw().os}/{hw().arch} ·{" "}
                        {hw().cpu_cores} CPUs
                      </span>
                      <For each={hw().gpus}>
                        {(gpu) => <span class="pill thinking-pill">{gpu}</span>}
                      </For>
                    </div>
                  )}
                </Show>

                <Show when={st()?.acp}>
                  {(acp) => (
                    <div class="runner-acp-row">
                      <span class={`pill ${acp().agy ? "ok-pill" : "muted"}`}>
                        agy {acp().agy ? "ok" : "no"}
                      </span>
                      <span
                        class={`pill ${
                          acp().claude_code ? "ok-pill" : "muted"
                        }`}
                      >
                        claude {acp().claude_code ? "ok" : "no"}
                      </span>
                      <span class={`pill ${acp().codex ? "ok-pill" : "muted"}`}>
                        codex {acp().codex ? "ok" : "no"}
                      </span>
                    </div>
                  )}
                </Show>

                <Show when={st()}>
                  {(s) => (
                    <div class="runner-stats-row muted">
                      <span>Worktrees: {s().worktree_count}</span>
                      <span>
                        Kernel:{" "}
                        {s().kernel_running
                          ? `running (${s().kernel_forks}f)`
                          : "stopped"}
                      </span>
                      <span>Active runs: {s().active_runs}</span>
                      <Show when={r.has_auth_token}>
                        <span>Auth: token</span>
                      </Show>
                    </div>
                  )}
                </Show>

                <Show when={st()?.error}>
                  {(e) => <div class="alert-err">{e()}</div>}
                </Show>

                <div class="card-actions-bar">
                  <button
                    type="button"
                    class="link-btn"
                    onClick={() => void probeOne(r.id)}
                    disabled={probingId() === r.id}
                  >
                    {probingId() === r.id ? "Probing..." : "Probe"}
                  </button>
                  <button
                    type="button"
                    class="link-btn"
                    onClick={() => void toggleWorktrees(r.id)}
                  >
                    {wtOpenId() === r.id ? "Hide Worktrees" : "Worktrees"}
                  </button>
                  <button
                    type="button"
                    class="link-btn"
                    onClick={() => props.onOpenKernel(r.id)}
                  >
                    Open Kernel
                  </button>
                  <Show when={!r.is_local}>
                    <button
                      type="button"
                      class="link-btn"
                      onClick={() => openEditForm(r)}
                    >
                      Edit
                    </button>
                    <button
                      type="button"
                      class="link-btn"
                      onClick={() => void toggleEnabled(r)}
                    >
                      {r.enabled ? "Disable" : "Enable"}
                    </button>
                    <button
                      type="button"
                      class="link-btn danger-link"
                      onClick={() => void deleteRunner(r.id)}
                    >
                      Delete
                    </button>
                  </Show>
                </div>

                <Show when={wtOpenId() === r.id}>
                  <div class="runner-wt-drawer">
                    <Show
                      when={!wtLoading()}
                      fallback={<span class="muted">Loading worktrees...</span>}
                    >
                      <Show
                        when={worktrees().length > 0}
                        fallback={
                          <span class="muted">
                            No isolated worktrees on this node yet.
                          </span>
                        }
                      >
                        <For each={worktrees()}>
                          {(wt) => (
                            <div class="runner-wt-item">
                              <span class="wt-slug">{wt.slug}</span>
                              <span class="muted">
                                {wt.head ?? "?"} · {wt.dirty_files} dirty
                              </span>
                            </div>
                          )}
                        </For>
                      </Show>
                    </Show>
                  </div>
                </Show>
              </article>
            );
          }}
        </For>
      </div>

      <section class="card opt-section">
        <h3>Remote Runner Daemon Quickstart</h3>
        <p class="muted">
          On your GPU / remote Linux workstation (over Tailscale or LAN), launch:
        </p>
        <pre class="tool-io">{`export ARGS0_RUNNER_TOKEN="choose-a-strong-shared-secret"
args0 runner --project ~/code/sri --bind 0.0.0.0:7421 --token-env ARGS0_RUNNER_TOKEN`}</pre>
      </section>
    </div>
  );
}
