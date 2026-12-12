import { createSignal, For, onCleanup, onMount, Show } from "solid-js";

interface Role {
  name: string;
  provider: string;
  role_class: string;
  git_policy: string;
  want_verdict: boolean;
}

interface Message {
  id: number;
  conversation_id: string;
  kind: string;
  role: string | null;
  content: string;
  refs: number[];
  created_at: number;
}

interface AcpAvailability {
  agy: boolean;
  claude_code: boolean;
  codex: boolean;
}

type Tab = "stream" | "review" | "ledger" | "roles";

export default function App() {
  const [connected, setConnected] = createSignal(false);
  const [project, setProject] = createSignal("args0");
  const [gitPolicy, setGitPolicy] = createSignal("review-gated");
  const [roles, setRoles] = createSignal<Role[]>([]);
  const [acp, setAcp] = createSignal<AcpAvailability>({
    agy: false,
    claude_code: false,
    codex: false,
  });
  const [messages, setMessages] = createSignal<Message[]>([]);
  const [draft, setDraft] = createSignal("");
  const [tab, setTab] = createSignal<Tab>("stream");
  const [searchQuery, setSearchQuery] = createSignal("");
  const [searchHits, setSearchHits] = createSignal<Message[]>([]);

  let ws: WebSocket | undefined;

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
      if (data.type === "snapshot") {
        setProject(data.project);
        setGitPolicy(data.git_policy);
        setRoles(data.roles ?? []);
        setAcp(data.acp ?? { agy: false, claude_code: false, codex: false });
        setMessages(data.messages ?? []);
      } else if (data.type === "message" && data.message) {
        setMessages((prev) => [...prev, data.message]);
      }
    };
  };

  onMount(connect);
  onCleanup(() => ws?.close());

  const sendEvent = (type: "dispatch" | "post_note") => {
    const content = draft().trim();
    if (!content || !ws || ws.readyState !== WebSocket.OPEN) return;
    ws.send(
      JSON.stringify({
        type,
        conversation_id: "main",
        content,
      })
    );
    setDraft("");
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

  return (
    <div class="shell">
      <header class="topbar">
        <div class="brand">
          <span class={`dot ${connected() ? "ok" : "off"}`} />
          <strong>args0</strong>
          <span class="pill">{project()}</span>
          <span class="pill muted">{gitPolicy()}</span>
        </div>
        <div class="acp-badges">
          <span class={`badge ${acp().agy ? "on" : ""}`}>agy</span>
          <span class={`badge ${acp().claude_code ? "on" : ""}`}>claude</span>
          <span class={`badge ${acp().codex ? "on" : ""}`}>codex</span>
        </div>
      </header>

      <main class="main">
        <Show when={tab() === "stream"}>
          <section class="stream">
            <Show
              when={messages().length > 0}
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
                {(m) => (
                  <article class={`card kind-${m.kind}`}>
                    <div class="card-meta">
                      <span class="id">#{m.id}</span>
                      <span class="kind">{m.kind}</span>
                      <Show when={m.role}>
                        <span class="role">@{m.role}</span>
                      </Show>
                      <Show when={m.refs.length > 0}>
                        <span class="refs">
                          refs: {m.refs.map((r) => `#${r}`).join(" ")}
                        </span>
                      </Show>
                    </div>
                    <pre class="card-body">{m.content}</pre>
                  </article>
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
            <textarea
              rows={2}
              placeholder="@Referee verify #1 on a kernel fork..."
              value={draft()}
              onInput={(e) => setDraft(e.currentTarget.value)}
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
            <h3>Review Console</h3>
            <p class="muted">
              Per-turn isolated worktree diffs, file inspection, and one-click
              Commit / Promote land in Milestone 1–2.
            </p>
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
                  </div>
                  <pre class="card-body">{m.content}</pre>
                </article>
              )}
            </For>
          </section>
        </Show>

        <Show when={tab() === "roles"}>
          <section class="panel">
            <h3>Configured Roles & Policies</h3>
            <For each={roles()}>
              {(r) => (
                <article class="card">
                  <div class="card-meta">
                    <span class="role">@{r.name}</span>
                    <span class="pill">{r.provider}</span>
                    <span class="pill muted">{r.git_policy}</span>
                    <Show when={r.want_verdict}>
                      <span class="pill verdict">verdict</span>
                    </Show>
                  </div>
                </article>
              )}
            </For>
          </section>
        </Show>
      </main>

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
          class={tab() === "ledger" ? "active" : ""}
          onClick={() => setTab("ledger")}
        >
          Ledger
        </button>
        <button
          class={tab() === "roles" ? "active" : ""}
          onClick={() => setTab("roles")}
        >
          Roles
        </button>
      </nav>
    </div>
  );
}
