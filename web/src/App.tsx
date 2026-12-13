import {
  createEffect,
  createMemo,
  createSignal,
  For,
  onCleanup,
  onMount,
  Show,
} from "solid-js";
import AgentsPanel from "./components/AgentsPanel";
import DiffViewer from "./components/DiffViewer";
import RoleStudio from "./components/RoleStudio";
import RunCard from "./components/RunCard";
import {
  formatProvider,
  type AcpAvailability,
  type ActiveRunView,
  type DiffFileStat,
  type DiffSummaryItem,
  type Message,
  type MessageDiffResponse,
  type PendingPermissionView,
  type ProviderCatalog,
  type Role,
  type SessionMode,
  type ToolCallState,
  type WorktreeInfo,
} from "./types";

type Tab = "stream" | "review" | "ledger" | "agents" | "roles";

export default function App() {
  const [connected, setConnected] = createSignal(false);
  const [project, setProject] = createSignal("args0");
  const [gitPolicy, setGitPolicy] = createSignal("review-gated");
  const [defaultRole, setDefaultRole] = createSignal("Proposer");
  const [configPath, setConfigPath] = createSignal("");
  const [roles, setRoles] = createSignal<Role[]>([]);
  const [acp, setAcp] = createSignal<AcpAvailability>({
    agy: false,
    claude_code: false,
    codex: false,
  });
  const [catalogs, setCatalogs] = createSignal<ProviderCatalog[]>([]);
  const [messages, setMessages] = createSignal<Message[]>([]);
  const [activeRuns, setActiveRuns] = createSignal<ActiveRunView[]>([]);
  const [pendingPermissions, setPendingPermissions] = createSignal<
    PendingPermissionView[]
  >([]);
  const [draft, setDraft] = createSignal("");
  const [modeOverride, setModeOverride] = createSignal<"auto" | SessionMode>(
    "auto"
  );
  const [tab, setTab] = createSignal<Tab>("stream");
  const [inspectorOpen, setInspectorOpen] = createSignal(true);
  const [searchQuery, setSearchQuery] = createSignal("");
  const [searchHits, setSearchHits] = createSignal<Message[]>([]);
  const [diffList, setDiffList] = createSignal<DiffSummaryItem[]>([]);
  const [worktrees, setWorktrees] = createSignal<WorktreeInfo[]>([]);
  const [selectedDiffId, setSelectedDiffId] = createSignal<number | null>(null);
  const [diffCache, setDiffCache] = createSignal<
    Record<number, MessageDiffResponse>
  >({});
  const [notice, setNotice] = createSignal<string | null>(null);

  let ws: WebSocket | undefined;
  let streamEl: HTMLElement | undefined;

  const scrollStreamToBottom = () => {
    queueMicrotask(() => {
      if (streamEl) {
        streamEl.scrollTop = streamEl.scrollHeight;
      }
    });
  };

  const showNotice = (msg: string) => {
    setNotice(msg);
    setTimeout(() => {
      if (notice() === msg) setNotice(null);
    }, 3000);
  };

  const refreshReviewData = async (autoSelectFirst = false) => {
    const [diffsRes, wtRes] = await Promise.all([
      fetch("/api/diffs"),
      fetch("/api/worktrees"),
    ]);
    if (diffsRes.ok) {
      const items: DiffSummaryItem[] = await diffsRes.json();
      setDiffList(items);
      if (autoSelectFirst && items.length > 0 && selectedDiffId() === null) {
        void openDiff(items[0].id);
      }
    }
    if (wtRes.ok) {
      setWorktrees(await wtRes.json());
    }
  };

  const openDiff = async (messageId: number) => {
    setSelectedDiffId(messageId);
    if (diffCache()[messageId]) return;
    const res = await fetch(`/api/messages/${messageId}/diff`);
    if (res.ok) {
      const data: MessageDiffResponse = await res.json();
      setDiffCache((prev) => ({ ...prev, [messageId]: data }));
    }
  };

  const upsertCatalog = (cat: ProviderCatalog) => {
    setCatalogs((prev) => {
      const idx = prev.findIndex((c) => c.provider === cat.provider);
      if (idx >= 0) {
        return prev.map((c, i) => (i === idx ? cat : c));
      }
      return [...prev, cat];
    });
  };

  const connect = () => {
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    ws = new WebSocket(`${proto}//${location.host}/ws`);
    ws.onopen = () => setConnected(true);
    ws.onclose = () => {
      setConnected(false);
      setTimeout(connect, 2000);
    };
    ws.onmessage = (evt) => {
      const data = JSON.parse(evt.data);
      switch (data.type) {
        case "snapshot":
          setProject(data.project);
          setGitPolicy(data.git_policy);
          if (data.default_role) setDefaultRole(data.default_role);
          if (data.config_path) setConfigPath(data.config_path);
          setRoles(data.roles ?? []);
          setAcp(data.acp ?? { agy: false, claude_code: false, codex: false });
          if (Array.isArray(data.provider_catalogs)) {
            setCatalogs(data.provider_catalogs);
          }
          setMessages(data.messages ?? []);
          setActiveRuns(data.active_runs ?? []);
          setPendingPermissions(data.pending_permissions ?? []);
          scrollStreamToBottom();
          void refreshReviewData(true);
          break;
        case "provider_catalog":
          if (data.catalog) {
            upsertCatalog(data.catalog);
          }
          break;
        case "acp_updated":
          if (data.acp) {
            setAcp(data.acp);
          }
          if (data.catalog) {
            upsertCatalog(data.catalog);
          }
          if (data.removed_provider) {
            setCatalogs((prev) =>
              prev.filter((c) => c.provider !== data.removed_provider)
            );
          }
          break;
        case "roles_updated":
          if (Array.isArray(data.roles)) {
            setRoles(data.roles);
          }
          if (data.default_role) {
            setDefaultRole(data.default_role);
          }
          showNotice("Roles updated");
          break;
        case "message":
          if (data.message) {
            const msg: Message = data.message;
            setMessages((prev) =>
              prev.some((m) => m.id === msg.id) ? prev : [...prev, msg]
            );
            scrollStreamToBottom();
            if (msg.diff_blob) {
              void refreshReviewData(false).then(() => {
                if (selectedDiffId() === null) {
                  void openDiff(msg.id);
                }
              });
            }
          }
          break;
        case "run_started":
          if (data.run) {
            const run: ActiveRunView = data.run;
            setActiveRuns((prev) =>
              prev.some((r) => r.run_id === run.run_id) ? prev : [...prev, run]
            );
            scrollStreamToBottom();
          }
          break;
        case "run_delta":
          setActiveRuns((prev) =>
            prev.map((r) => {
              if (r.run_id !== data.run_id) return r;
              if (data.channel === "thinking") {
                return { ...r, thinking: r.thinking + (data.text ?? "") };
              }
              return { ...r, text: r.text + (data.text ?? "") };
            })
          );
          scrollStreamToBottom();
          break;
        case "run_tool_call":
          if (data.tool_call) {
            const tc: ToolCallState = data.tool_call;
            setActiveRuns((prev) =>
              prev.map((r) => {
                if (r.run_id !== data.run_id) return r;
                const idx = r.tool_calls.findIndex(
                  (t) =>
                    tc.tool_call_id !== "" &&
                    t.tool_call_id === tc.tool_call_id
                );
                const nextCalls =
                  idx >= 0
                    ? r.tool_calls.map((t, i) => (i === idx ? tc : t))
                    : [...r.tool_calls, tc];
                return { ...r, tool_calls: nextCalls };
              })
            );
          }
          break;
        case "run_tool_update":
          setActiveRuns((prev) =>
            prev.map((r) => {
              if (r.run_id !== data.run_id) return r;
              const exists = r.tool_calls.some(
                (t) =>
                  data.tool_call_id && t.tool_call_id === data.tool_call_id
              );
              const nextCalls = exists
                ? r.tool_calls.map((t) =>
                    t.tool_call_id === data.tool_call_id
                      ? {
                          ...t,
                          status: data.status ?? t.status,
                          title: data.title ?? t.title,
                          output:
                            data.output !== undefined && data.output !== null
                              ? data.output
                              : t.output,
                        }
                      : t
                  )
                : [
                    ...r.tool_calls,
                    {
                      tool_call_id: data.tool_call_id ?? "",
                      title: data.title ?? "tool",
                      status: data.status ?? "in_progress",
                      output: data.output,
                    },
                  ];
              return { ...r, tool_calls: nextCalls };
            })
          );
          break;
        case "run_usage":
          if (data.usage) {
            setActiveRuns((prev) =>
              prev.map((r) =>
                r.run_id === data.run_id ? { ...r, usage: data.usage } : r
              )
            );
          }
          break;
        case "permission_request":
          if (data.permission) {
            const perm: PendingPermissionView = data.permission;
            setPendingPermissions((prev) =>
              prev.some((p) => p.request_id === perm.request_id)
                ? prev
                : [...prev, perm]
            );
            scrollStreamToBottom();
          }
          break;
        case "permission_resolved":
          setPendingPermissions((prev) =>
            prev.filter((p) => p.request_id !== data.request_id)
          );
          break;
        case "run_finished":
          setActiveRuns((prev) =>
            prev.filter((r) => r.run_id !== data.run_id)
          );
          setPendingPermissions((prev) =>
            prev.filter((p) => p.run_id !== data.run_id)
          );
          break;
        case "session_reset":
          showNotice(`Reset @${data.role} session`);
          break;
      }
    };
  };

  onMount(connect);
  onCleanup(() => ws?.close());

  createEffect(() => {
    if (tab() === "review") {
      void refreshReviewData(true);
    }
  });

  const sendWs = (payload: Record<string, unknown>) => {
    if (!ws || ws.readyState !== WebSocket.OPEN) return false;
    ws.send(JSON.stringify(payload));
    return true;
  };

  const sendEvent = (type: "dispatch" | "post_note") => {
    const content = draft().trim();
    if (!content) return;
    const payload: Record<string, unknown> = {
      type,
      conversation_id: "main",
      content,
    };
    if (type === "dispatch" && modeOverride() !== "auto") {
      payload.mode = modeOverride();
    }
    if (sendWs(payload)) {
      setDraft("");
    }
  };

  const cancelRun = (runId: string) => {
    sendWs({ type: "cancel_run", run_id: runId });
  };

  const respondPermission = (
    requestId: string,
    optionId: string | null,
    cancel: boolean
  ) => {
    sendWs({
      type: "respond_permission",
      request_id: requestId,
      option_id: optionId,
      cancel,
    });
  };

  const resetRoleSession = (roleName: string) => {
    sendWs({
      type: "reset_session",
      conversation_id: "main",
      role: roleName,
    });
  };

  const saveRoles = async (nextRoles: Role[], nextDefault: string) => {
    const res = await fetch("/api/roles", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ roles: nextRoles, default_role: nextDefault }),
    });
    if (!res.ok) {
      throw new Error((await res.text()) || `HTTP ${res.status}`);
    }
    const data = await res.json();
    setRoles(data.roles);
    setDefaultRole(data.default_role);
    if (data.config_path) setConfigPath(data.config_path);
  };

  const probeAllCatalogs = async () => {
    const res = await fetch("/api/acp/probe", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({}),
    });
    if (res.ok) {
      const list: ProviderCatalog[] = await res.json();
      for (const cat of list) upsertCatalog(cat);
    }
  };

  const probeProviderCatalog = async (
    provider: string,
    overrides?: Record<string, unknown>
  ): Promise<ProviderCatalog | null> => {
    const res = await fetch("/api/acp/probe", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        provider,
        config_overrides: overrides ?? {},
      }),
    });
    if (!res.ok) return null;
    const list: ProviderCatalog[] = await res.json();
    const first = list[0] ?? null;
    if (first && !overrides) {
      upsertCatalog(first);
    }
    return first;
  };

  const insertToken = (token: string) => {
    const cur = draft();
    if (cur.includes(token)) return;
    const prefix = cur.length > 0 && !/\s$/.test(cur) ? " " : "";
    setDraft(`${cur}${prefix}${token} `);
  };

  const inspectMessageDiff = (messageId: number) => {
    const isWideDesktop =
      typeof window !== "undefined" &&
      window.matchMedia("(min-width: 1280px)").matches;
    if (tab() === "stream" && isWideDesktop && inspectorOpen()) {
      void refreshReviewData(false).then(() => openDiff(messageId));
      return;
    }
    setTab("review");
    void refreshReviewData(false).then(() => openDiff(messageId));
  };

  const runSearch = async (e: Event) => {
    e.preventDefault();
    const q = searchQuery().trim();
    if (!q) return;
    const res = await fetch(`/api/search?q=${encodeURIComponent(q)}`);
    if (res.ok) {
      setSearchHits(await res.json());
    }
  };

  const selectedDiff = createMemo(() => {
    const id = selectedDiffId();
    return id !== null ? diffCache()[id] : undefined;
  });

  const modelDisplayName = (
    providerKey: string,
    modelId: string | null | undefined
  ): string | null => {
    if (!modelId) return null;
    const cat = catalogs().find((c) => c.provider === providerKey);
    const match = cat?.models.find((m) => m.model_id === modelId);
    return match ? match.name : modelId;
  };

  const messageMetaStr = (m: Message, key: string): string | null => {
    const val = m.meta?.[key];
    return typeof val === "string" ? val : null;
  };

  const messageMetaNum = (m: Message, key: string): number => {
    const val = m.meta?.[key];
    return typeof val === "number" ? val : 0;
  };

  const messageDiffFiles = (m: Message): DiffFileStat[] => {
    const val = m.meta?.diff_files;
    return Array.isArray(val) ? (val as DiffFileStat[]) : [];
  };

  const messageToolCalls = (m: Message): ToolCallState[] => {
    const val = m.meta?.tool_calls;
    return Array.isArray(val) ? (val as ToolCallState[]) : [];
  };

  const showRightInspector = () => tab() === "stream" && inspectorOpen();

  return (
    <div class="shell">
      <header class="topbar">
        <div class="brand">
          <span class={`dot ${connected() ? "ok" : "off"}`} />
          <strong>args0</strong>
          <span class="pill">{project()}</span>
          <span class="pill muted">{gitPolicy()}</span>
          <Show when={activeRuns().length > 0}>
            <span class="pill running">{activeRuns().length} live</span>
          </Show>
          <Show when={notice()}>
            <span class="pill">{notice()}</span>
          </Show>
        </div>
        <div class="acp-badges">
          <Show when={tab() === "stream"}>
            <button
              type="button"
              class="secondary compact-btn desktop-wide-only"
              onClick={() => setInspectorOpen((v) => !v)}
            >
              {inspectorOpen() ? "Hide Inspector" : "Show Inspector"}
            </button>
          </Show>
          <button
            type="button"
            class={`badge badge-btn ${acp().agy ? "on" : ""}`}
            title="Configure Antigravity ACP"
            onClick={() => setTab("agents")}
          >
            agy
          </button>
          <button
            type="button"
            class={`badge badge-btn ${acp().claude_code ? "on" : ""}`}
            title="Configure Claude Code ACP"
            onClick={() => setTab("agents")}
          >
            claude
          </button>
          <button
            type="button"
            class={`badge badge-btn ${acp().codex ? "on" : ""}`}
            title="Configure Codex ACP"
            onClick={() => setTab("agents")}
          >
            codex
          </button>
        </div>
      </header>

      <div
        class={`workspace ${showRightInspector() ? "has-inspector" : ""}`}
      >
        <aside class="sidebar">
          <nav class="side-nav">
            <button
              type="button"
              class={tab() === "stream" ? "active" : ""}
              onClick={() => setTab("stream")}
            >
              <span>Stream</span>
              <Show when={activeRuns().length > 0}>
                <span class="pill running">{activeRuns().length}</span>
              </Show>
            </button>
            <button
              type="button"
              class={tab() === "review" ? "active" : ""}
              onClick={() => setTab("review")}
            >
              <span>Review</span>
              <Show when={diffList().length > 0}>
                <span class="pill muted">{diffList().length}</span>
              </Show>
            </button>
            <button
              type="button"
              class={tab() === "ledger" ? "active" : ""}
              onClick={() => setTab("ledger")}
            >
              <span>Ledger</span>
            </button>
            <button
              type="button"
              class={tab() === "agents" ? "active" : ""}
              onClick={() => setTab("agents")}
            >
              <span>Agents</span>
            </button>
            <button
              type="button"
              class={tab() === "roles" ? "active" : ""}
              onClick={() => setTab("roles")}
            >
              <span>Roles & Models</span>
            </button>
          </nav>

          <div class="side-section">
            <div class="side-section-hdr">
              <span>Roles</span>
              <button
                type="button"
                class="link-btn"
                onClick={() => setTab("roles")}
              >
                Configure
              </button>
            </div>
            <div class="side-role-list">
              <For each={roles()}>
                {(r) => {
                  const prov = formatProvider(r.provider);
                  const modelLabel = modelDisplayName(prov, r.model);
                  return (
                    <button
                      type="button"
                      class="side-role-item"
                      onClick={() => {
                        setTab("stream");
                        insertToken(`@${r.name}`);
                      }}
                    >
                      <div class="side-role-top">
                        <span class="role">@{r.name}</span>
                        <Show
                          when={
                            defaultRole().toLowerCase() === r.name.toLowerCase()
                          }
                        >
                          <span class="pill muted">default</span>
                        </Show>
                      </div>
                      <div class="side-role-sub">
                        <span>{prov}</span>
                        <Show when={modelLabel}>
                          <span>· {modelLabel}</span>
                        </Show>
                        <Show when={r.thinking_level}>
                          <span>· {r.thinking_level}</span>
                        </Show>
                      </div>
                    </button>
                  );
                }}
              </For>
            </div>
          </div>

          <div class="side-section">
            <div class="side-section-hdr">
              <span>Worktrees</span>
              <button
                type="button"
                class="link-btn"
                onClick={() => void refreshReviewData()}
              >
                Refresh
              </button>
            </div>
            <Show
              when={worktrees().length > 0}
              fallback={<p class="muted side-empty">No isolated worktrees yet.</p>}
            >
              <div class="side-wt-list">
                <For each={worktrees()}>
                  {(wt) => (
                    <div class="side-wt-item">
                      <span class="wt-slug">{wt.slug}</span>
                      <span class="muted">
                        {wt.head ?? "?"} · {wt.dirty_files} dirty
                      </span>
                    </div>
                  )}
                </For>
              </div>
            </Show>
          </div>
        </aside>

        <main class="main">
          <Show when={tab() === "stream"}>
            <section class="stream" ref={streamEl}>
              <Show
                when={messages().length > 0 || activeRuns().length > 0}
                fallback={
                  <div class="empty">
                    <h3>No dispatches yet</h3>
                    <p>
                      Cite specific items with <code>#ID</code> and route to{" "}
                      <code>@Proposer</code>, <code>@Runner</code>, or cold{" "}
                      <code>@Referee</code>.
                    </p>
                  </div>
                }
              >
                <For each={messages()}>
                  {(m) => {
                    const provider = messageMetaStr(m, "provider");
                    const model = messageMetaStr(m, "model");
                    const thinking = messageMetaStr(m, "thinking_level");
                    const agentMode = messageMetaStr(m, "agent_mode");
                    const mode = messageMetaStr(m, "session_mode");
                    const stopReason = messageMetaStr(m, "stop_reason");
                    const hasError =
                      Boolean(m.meta?.error) || stopReason === "error";
                    const toolCalls = messageToolCalls(m);
                    const diffFiles = messageDiffFiles(m);
                    const adds = messageMetaNum(m, "diff_additions");
                    const dels = messageMetaNum(m, "diff_deletions");

                    return (
                      <article
                        class={`card kind-${m.kind} ${hasError ? "has-error" : ""}`}
                      >
                        <div class="card-meta">
                          <button
                            type="button"
                            class="id-btn"
                            title="Insert #ID reference"
                            onClick={() => insertToken(`#${m.id}`)}
                          >
                            #{m.id}
                          </button>
                          <span class="kind">{m.kind}</span>
                          <Show when={m.role}>
                            <span class="role">@{m.role}</span>
                          </Show>
                          <Show when={provider}>
                            <span class="pill muted">{provider}</span>
                          </Show>
                          <Show when={model}>
                            <span class="pill model-pill">{model}</span>
                          </Show>
                          <Show when={thinking}>
                            <span class="pill thinking-pill">
                              think:{thinking}
                            </span>
                          </Show>
                          <Show when={agentMode}>
                            <span class="pill muted">mode:{agentMode}</span>
                          </Show>
                          <Show when={mode}>
                            <span class="pill muted">{mode}</span>
                          </Show>
                          <Show when={stopReason && stopReason !== "end_turn"}>
                            <span class="pill verdict">{stopReason}</span>
                          </Show>
                          <Show when={m.refs.length > 0}>
                            <span class="refs">
                              refs: {m.refs.map((r) => `#${r}`).join(" ")}
                            </span>
                          </Show>
                          <Show when={m.usage}>
                            {(u) => (
                              <span class="pill muted">
                                {u().input_tokens}in/{u().output_tokens}out
                                <Show when={u().saved_tokens_estimate > 0}>
                                  {` (-${u().saved_tokens_estimate} saved)`}
                                </Show>
                              </span>
                            )}
                          </Show>
                          <Show when={m.diff_blob}>
                            <button
                              type="button"
                              class="diff-badge-btn"
                              onClick={() => inspectMessageDiff(m.id)}
                            >
                              +{adds} -{dels} · {diffFiles.length} files
                            </button>
                          </Show>
                        </div>

                        <Show when={toolCalls.length > 0}>
                          <details class="tool-log">
                            <summary>
                              {toolCalls.length} tool call
                              {toolCalls.length === 1 ? "" : "s"}
                            </summary>
                            <div class="tool-list">
                              <For each={toolCalls}>
                                {(tc) => (
                                  <div class="tool-row">
                                    <span
                                      class={`tool-status status-${tc.status}`}
                                    >
                                      {tc.status}
                                    </span>
                                    <span class="tool-title">{tc.title}</span>
                                  </div>
                                )}
                              </For>
                            </div>
                          </details>
                        </Show>

                        <pre class="card-body">{m.content}</pre>
                      </article>
                    );
                  }}
                </For>

                <For each={activeRuns()}>
                  {(run) => (
                    <RunCard
                      run={run}
                      permissions={pendingPermissions().filter(
                        (p) => p.run_id === run.run_id
                      )}
                      onCancel={cancelRun}
                      onRespondPermission={respondPermission}
                    />
                  )}
                </For>
              </Show>
            </section>

            <form
              class="composer"
              onSubmit={(e) => {
                e.preventDefault();
                sendEvent("dispatch");
              }}
            >
              <div class="composer-toolbar">
                <div class="role-chips">
                  <For each={roles()}>
                    {(r) => (
                      <button
                        type="button"
                        class="chip-btn"
                        title={
                          r.model
                            ? `${formatProvider(r.provider)} · ${r.model}`
                            : formatProvider(r.provider)
                        }
                        onClick={() => insertToken(`@${r.name}`)}
                      >
                        @{r.name}
                      </button>
                    )}
                  </For>
                </div>
                <label class="mode-select-wrap">
                  <span class="muted">mode</span>
                  <select
                    value={modeOverride()}
                    onChange={(e) =>
                      setModeOverride(
                        e.currentTarget.value as "auto" | SessionMode
                      )
                    }
                  >
                    <option value="auto">role default</option>
                    <option value="continue">continue</option>
                    <option value="fresh">fresh</option>
                  </select>
                </label>
              </div>
              <textarea
                rows={2}
                placeholder={`@${defaultRole()} verify #1... (Ctrl/Cmd+Enter to dispatch)`}
                value={draft()}
                onInput={(e) => setDraft(e.currentTarget.value)}
                onKeyDown={(e) => {
                  if ((e.ctrlKey || e.metaKey) && e.key === "Enter") {
                    e.preventDefault();
                    sendEvent("dispatch");
                  }
                }}
              />
              <div class="composer-actions">
                <button
                  type="button"
                  class="secondary"
                  onClick={() => sendEvent("post_note")}
                >
                  Note
                </button>
                <button type="submit" class="primary">
                  Dispatch
                </button>
              </div>
            </form>
          </Show>

          <Show when={tab() === "review"}>
            <section class="panel">
              <div class="review-topbar">
                <h3>Review Console</h3>
                <button
                  type="button"
                  class="secondary"
                  onClick={() => void refreshReviewData()}
                >
                  Refresh
                </button>
              </div>

              <Show when={worktrees().length > 0}>
                <div class="worktree-strip">
                  <For each={worktrees()}>
                    {(wt) => (
                      <span class="pill">
                        {wt.slug} ({wt.branch ?? "detached"}{" "}
                        {wt.head ?? "?"} · {wt.dirty_files} dirty)
                      </span>
                    )}
                  </For>
                </div>
              </Show>

              <Show
                when={diffList().length > 0}
                fallback={
                  <p class="muted">
                    No per-turn diffs captured yet. Dispatch an agent that edits
                    files in its isolated worktree to inspect diffs here.
                  </p>
                }
              >
                <div class="review-layout">
                  <div class="diff-list">
                    <For each={diffList()}>
                      {(item) => (
                        <button
                          type="button"
                          class={`diff-item-btn ${
                            selectedDiffId() === item.id ? "selected" : ""
                          }`}
                          onClick={() => void openDiff(item.id)}
                        >
                          <div class="card-meta">
                            <span class="id">#{item.id}</span>
                            <Show when={item.role}>
                              <span class="role">@{item.role}</span>
                            </Show>
                            <span class="stat-add">+{item.additions}</span>
                            <span class="stat-del">-{item.deletions}</span>
                          </div>
                          <div class="diff-item-sub">
                            <span>{item.files.length} files</span>
                            <Show when={item.worktree}>
                              <span>{item.worktree}</span>
                            </Show>
                          </div>
                        </button>
                      )}
                    </For>
                  </div>

                  <div class="diff-detail">
                    <Show
                      when={selectedDiff()}
                      fallback={
                        <p class="muted">Select a turn diff to inspect.</p>
                      }
                    >
                      {(d) => (
                        <DiffViewer
                          unifiedDiff={d().unified_diff}
                          files={d().files}
                        />
                      )}
                    </Show>
                  </div>
                </div>
              </Show>
            </section>
          </Show>

          <Show when={tab() === "ledger"}>
            <section class="panel">
              <h3>Research Ledger (FTS5)</h3>
              <form class="search-row" onSubmit={runSearch}>
                <input
                  type="search"
                  placeholder="Search records, verdicts, citations..."
                  value={searchQuery()}
                  onInput={(e) => setSearchQuery(e.currentTarget.value)}
                />
                <button type="submit" class="primary">
                  Search
                </button>
              </form>
              <For each={searchHits()}>
                {(m) => (
                  <article class="card">
                    <div class="card-meta">
                      <span class="id">#{m.id}</span>
                      <span class="kind">{m.kind}</span>
                      <Show when={m.role}>
                        <span class="role">@{m.role}</span>
                      </Show>
                    </div>
                    <pre class="card-body">{m.content}</pre>
                  </article>
                )}
              </For>
            </section>
          </Show>

          <Show when={tab() === "agents"}>
            <AgentsPanel
              catalogs={catalogs()}
              onCatalogUpdated={upsertCatalog}
            />
          </Show>

          <Show when={tab() === "roles"}>
            <RoleStudio
              roles={roles()}
              defaultRole={defaultRole()}
              configPath={configPath()}
              catalogs={catalogs()}
              onSaveRoles={saveRoles}
              onProbeAll={probeAllCatalogs}
              onProbeProvider={probeProviderCatalog}
              onResetSession={resetRoleSession}
              onManageAgents={() => setTab("agents")}
            />
          </Show>
        </main>

        <Show when={showRightInspector()}>
          <aside class="inspector">
            <div class="inspector-hdr">
              <strong>Diff Inspector</strong>
              <button
                type="button"
                class="link-btn"
                onClick={() => setTab("review")}
              >
                Open Review
              </button>
            </div>
            <Show
              when={diffList().length > 0}
              fallback={
                <p class="muted side-empty">
                  Per-turn diffs from worktree edits appear here automatically.
                </p>
              }
            >
              <select
                class="inspector-select"
                value={selectedDiffId() ?? ""}
                onChange={(e) => {
                  const id = Number(e.currentTarget.value);
                  if (!Number.isNaN(id)) void openDiff(id);
                }}
              >
                <For each={diffList()}>
                  {(item) => (
                    <option value={item.id}>
                      #{item.id} @{item.role ?? "agent"} (+{item.additions} -
                      {item.deletions})
                    </option>
                  )}
                </For>
              </select>
              <div class="inspector-body">
                <Show
                  when={selectedDiff()}
                  fallback={<p class="muted">Select a diff above.</p>}
                >
                  {(d) => (
                    <DiffViewer
                      unifiedDiff={d().unified_diff}
                      files={d().files}
                    />
                  )}
                </Show>
              </div>
            </Show>
          </aside>
        </Show>
      </div>

      <nav class="bottom-nav">
        <button
          class={tab() === "stream" ? "active" : ""}
          onClick={() => setTab("stream")}
        >
          Stream
        </button>
        <button
          class={tab() === "review" ? "active" : ""}
          onClick={() => setTab("review")}
        >
          Review
        </button>
        <button
          class={tab() === "agents" ? "active" : ""}
          onClick={() => setTab("agents")}
        >
          Agents
        </button>
        <button
          class={tab() === "roles" ? "active" : ""}
          onClick={() => setTab("roles")}
        >
          Roles
        </button>
        <button
          class={tab() === "ledger" ? "active" : ""}
          onClick={() => setTab("ledger")}
        >
          Ledger
        </button>
      </nav>
    </div>
  );
}
