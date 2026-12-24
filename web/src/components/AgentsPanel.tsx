import {
  createEffect,
  createMemo,
  createSignal,
  For,
  onMount,
  Show,
} from "solid-js";
import { Lamp, type LampColor } from "../ui";
import type {
  AgentsOverviewResponse,
  ConfiguredAgentView,
  ProviderCatalog,
  RegistryAgentView,
  RegistryResponse,
} from "../types";

interface AgentFormDraft {
  program: string;
  argsText: string;
  envText: string;
}

function serializeEnv(env: Record<string, string>): string {
  return Object.entries(env ?? {})
    .map(([k, v]) => `${k}=${v}`)
    .join("\n");
}

function parseEnv(raw: string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const line of raw.split("\n")) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    const eq = trimmed.indexOf("=");
    if (eq <= 0) continue;
    const key = trimmed.slice(0, eq).trim();
    const val = trimmed.slice(eq + 1).trim();
    if (key) out[key] = val;
  }
  return out;
}

function parseArgs(raw: string): string[] {
  return raw
    .split(/\s+/)
    .map((s) => s.trim())
    .filter((s) => s.length > 0);
}

export default function AgentsPanel(props: {
  catalogs: ProviderCatalog[];
  onCatalogUpdated: (cat: ProviderCatalog) => void;
}) {
  const [overview, setOverview] = createSignal<AgentsOverviewResponse | null>(
    null
  );
  const [registry, setRegistry] = createSignal<RegistryResponse | null>(null);
  const [filterText, setFilterText] = createSignal("");
  const [drafts, setDrafts] = createSignal<Record<string, AgentFormDraft>>({});
  const [testingKey, setTestingKey] = createSignal<string | null>(null);
  const [savingKey, setSavingKey] = createSignal<string | null>(null);
  const [installingId, setInstallingId] = createSignal<string | null>(null);
  const [refreshingReg, setRefreshingReg] = createSignal(false);
  const [actionError, setActionError] = createSignal<string | null>(null);
  const [actionSuccess, setActionSuccess] = createSignal<string | null>(null);

  const [customProvider, setCustomProvider] = createSignal("");
  const [customProgram, setCustomProgram] = createSignal("");
  const [customArgs, setCustomArgs] = createSignal("");
  const [customEnv, setCustomEnv] = createSignal("");
  const [addingCustom, setAddingCustom] = createSignal(false);

  const loadAgents = async () => {
    const res = await fetch("/api/acp/agents");
    if (!res.ok) return;
    const data: AgentsOverviewResponse = await res.json();
    setOverview(data);
    setDrafts((prev) => {
      const next = { ...prev };
      for (const a of data.agents) {
        if (!next[a.provider]) {
          next[a.provider] = {
            program: a.command.program,
            argsText: (a.command.args ?? []).join(" "),
            envText: serializeEnv(a.command.env ?? {}),
          };
        }
      }
      return next;
    });
  };

  const loadRegistry = async (refresh = false) => {
    if (refresh) setRefreshingReg(true);
    try {
      const res = await fetch(
        refresh ? "/api/acp/registry?refresh=true" : "/api/acp/registry"
      );
      if (res.ok) {
        setRegistry(await res.json());
      }
    } finally {
      if (refresh) setRefreshingReg(false);
    }
  };

  onMount(() => {
    void loadAgents();
    void loadRegistry(false);
  });

  // Sync catalog updates streamed over WebSocket into the agents overview.
  createEffect(() => {
    const liveCats = props.catalogs;
    setOverview((prev) => {
      if (!prev) return prev;
      return {
        ...prev,
        agents: prev.agents.map((agent) => {
          const match = liveCats.find((c) => c.provider === agent.provider);
          if (!match) return agent;
          return {
            ...agent,
            available: match.available,
            catalog: match,
          };
        }),
      };
    });
  });

  const registryByProvider = createMemo(() => {
    const map = new Map<string, RegistryAgentView>();
    for (const item of registry()?.agents ?? []) {
      if (!map.has(item.provider_key)) {
        map.set(item.provider_key, item);
      }
    }
    return map;
  });

  const filteredRegistry = createMemo(() => {
    const q = filterText().trim().toLowerCase();
    const list = registry()?.agents ?? [];
    if (!q) return list;
    return list.filter(
      (a) =>
        a.name.toLowerCase().includes(q) ||
        a.id.toLowerCase().includes(q) ||
        (a.description ?? "").toLowerCase().includes(q)
    );
  });

  const testAgent = async (provider: string) => {
    setTestingKey(provider);
    setActionError(null);
    setActionSuccess(null);
    try {
      const res = await fetch("/api/acp/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ provider }),
      });
      if (!res.ok) {
        setActionError((await res.text()) || `Test failed (${res.status})`);
        return;
      }
      const cat: ProviderCatalog = await res.json();
      props.onCatalogUpdated(cat);
      await loadAgents();
      await loadRegistry(false);
    } finally {
      if (testingKey() === provider) setTestingKey(null);
    }
  };

  const currentAgent = (provider: string) =>
    overview()?.agents.find((a) => a.provider === provider);
  const originalArgsText = (provider: string) =>
    (currentAgent(provider)?.command.args ?? []).join(" ");
  const originalEnvText = (provider: string) =>
    serializeEnv(currentAgent(provider)?.command.env ?? {});

  const saveAndTestAgent = async (provider: string) => {
    const d = drafts()[provider];
    if (!d) return;
    setSavingKey(provider);
    setActionError(null);
    setActionSuccess(null);
    try {
      const res = await fetch("/api/acp/agents", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        // Only send args/env the user actually edited; omitted fields keep their current
        // values server-side, so untouched inherited settings never become overrides.
        body: JSON.stringify({
          provider,
          program: d.program,
          args:
            d.argsText === originalArgsText(provider)
              ? undefined
              : parseArgs(d.argsText),
          env:
            d.envText === originalEnvText(provider)
              ? undefined
              : parseEnv(d.envText),
        }),
      });
      if (!res.ok) {
        setActionError((await res.text()) || `Save failed (${res.status})`);
        return;
      }
      await loadAgents();
      await testAgent(provider);
      setActionSuccess(`Saved and tested ${provider}`);
    } finally {
      if (savingKey() === provider) setSavingKey(null);
    }
  };

  const removeCustomAgent = async (provider: string) => {
    setActionError(null);
    setActionSuccess(null);
    const res = await fetch(
      `/api/acp/agents/${encodeURIComponent(provider)}`,
      { method: "DELETE" }
    );
    if (!res.ok) {
      setActionError((await res.text()) || `Remove failed (${res.status})`);
      return;
    }
    setActionSuccess(`Removed ${provider}`);
    await loadAgents();
  };

  const installFromRegistry = async (agentId: string) => {
    setInstallingId(agentId);
    setActionError(null);
    setActionSuccess(null);
    try {
      const res = await fetch("/api/acp/registry/install", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ agent_id: agentId }),
      });
      if (!res.ok) {
        setActionError((await res.text()) || `Install failed (${res.status})`);
        return;
      }
      const data: { provider_key: string; catalog: ProviderCatalog } =
        await res.json();
      props.onCatalogUpdated(data.catalog);
      // Sync draft fields with the installed command spec.
      setDrafts((prev) => {
        const copy = { ...prev };
        delete copy[data.provider_key];
        return copy;
      });
      await loadAgents();
      await loadRegistry(false);
      if (data.catalog.error) {
        setActionError(
          `${data.provider_key} installed, but handshake needs attention: ${data.catalog.error}`
        );
      } else {
        setActionSuccess(
          `Connected ${data.provider_key} (${data.catalog.models.length} models)`
        );
      }
    } finally {
      if (installingId() === agentId) setInstallingId(null);
    }
  };

  const addCustomAgent = async (e: Event) => {
    e.preventDefault();
    const prov = customProvider().trim();
    const prog = customProgram().trim();
    if (!prov || !prog) return;
    setAddingCustom(true);
    setActionError(null);
    setActionSuccess(null);
    try {
      const res = await fetch("/api/acp/agents", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          provider: prov,
          program: prog,
          args: parseArgs(customArgs()),
          env: parseEnv(customEnv()),
        }),
      });
      if (!res.ok) {
        setActionError((await res.text()) || `Save failed (${res.status})`);
        return;
      }
      setCustomProvider("");
      setCustomProgram("");
      setCustomArgs("");
      setCustomEnv("");
      await loadAgents();
      await testAgent(prov);
      setActionSuccess(`Added custom agent ${prov}`);
    } finally {
      setAddingCustom(false);
    }
  };

  const agentStatus = (
    agent: ConfiguredAgentView
  ): { color: LampColor; on: boolean; blink: boolean; label: string } => {
    const cat = agent.catalog;
    if (testingKey() === agent.provider || cat.probing) {
      return { color: "blue", on: true, blink: true, label: "Testing..." };
    }
    if (!agent.available) {
      return { color: "amber", on: false, blink: false, label: "Not Connected" };
    }
    if (cat.probed && !cat.error) {
      return { color: "green", on: true, blink: false, label: "Connected" };
    }
    if (cat.probed && cat.error) {
      const needsAuth =
        (cat.auth_methods?.length ?? 0) > 0 ||
        /auth|login|sign in|token/i.test(cat.error);
      return {
        color: "amber",
        on: false,
        blink: false,
        label: needsAuth ? "Sign-in Required" : "Connection Error",
      };
    }
    return { color: "green", on: true, blink: false, label: "Ready to Test" };
  };

  const updateDraft = (provider: string, patch: Partial<AgentFormDraft>) => {
    setDrafts((prev) => ({
      ...prev,
      [provider]: {
        program: prev[provider]?.program ?? "",
        argsText: prev[provider]?.argsText ?? "",
        envText: prev[provider]?.envText ?? "",
        ...patch,
      },
    }));
  };

  return (
    <section class="panel agents-panel">
      <div class="studio-section">
        <div class="review-topbar">
          <div>
            <h3>Your Agents</h3>
            <Show when={overview()?.config_path}>
              <p class="muted studio-sub mono-small">
                {overview()?.config_path}
              </p>
            </Show>
          </div>
          <button
            type="button"
            class="secondary"
            onClick={() => void loadAgents()}
          >
            Refresh
          </button>
        </div>

        <Show when={actionError()}>
          {(err) => <div class="banner-err">{err()}</div>}
        </Show>
        <Show when={actionSuccess()}>
          {(ok) => <div class="banner-ok">{ok()}</div>}
        </Show>

        <div class="agents-list">
          <For each={overview()?.agents ?? []}>
            {(agent) => {
              const status = () => agentStatus(agent);
              const regMatch = () => registryByProvider().get(agent.provider);
              const draft = () =>
                drafts()[agent.provider] ?? {
                  program: agent.command.program,
                  argsText: (agent.command.args ?? []).join(" "),
                  envText: serializeEnv(agent.command.env ?? {}),
                };
              const cat = () => agent.catalog;

              return (
                <article class="card agent-card">
                  <div class="role-editor-top">
                    <div class="run-hdr-left">
                      <Lamp
                        color={status().color}
                        on={status().on}
                        blink={status().blink}
                      />
                      <strong>{agent.display_name}</strong>
                      <span class="pill muted">{agent.provider}</span>
                      <span class="pill">{status().label}</span>
                      <Show when={cat().latency_ms !== null && cat().latency_ms !== undefined}>
                        <span class="pill muted">{cat().latency_ms} ms</span>
                      </Show>
                      <Show when={cat().agent_name}>
                        <span class="pill muted">
                          {cat().agent_name}
                          {cat().agent_version ? ` ${cat().agent_version}` : ""}
                        </span>
                      </Show>
                    </div>

                    <div class="role-top-btns">
                      <Show when={(!agent.available || Boolean(cat().error) || regMatch()?.update_available) && regMatch()}>
                        {(rm) => (
                          <button
                            type="button"
                            class="primary compact-btn"
                            disabled={installingId() === rm().id}
                            onClick={() => void installFromRegistry(rm().id)}
                          >
                            {installingId() === rm().id
                              ? "Connecting..."
                              : rm().update_available
                                ? `Update to v${rm().version}`
                                : agent.available
                                  ? "Reconnect"
                                  : "Connect"}
                          </button>
                        )}
                      </Show>
                      <button
                        type="button"
                        class="secondary compact-btn"
                        disabled={testingKey() === agent.provider}
                        onClick={() => void testAgent(agent.provider)}
                      >
                        {testingKey() === agent.provider ? "Testing..." : "Test"}
                      </button>
                      <Show when={!agent.is_builtin}>
                        <button
                          type="button"
                          class="danger-btn"
                          onClick={() =>
                            void removeCustomAgent(agent.provider)
                          }
                        >
                          Remove
                        </button>
                      </Show>
                    </div>
                  </div>

                  <Show when={!agent.available && agent.native_cli_detected}>
                    <div class="cli-hint">
                      Local <code>{agent.native_cli_detected}</code> CLI
                      detected on your machine — click{" "}
                      <strong>Connect</strong> to install its ACP adapter
                      automatically.
                    </div>
                  </Show>

                  <Show when={cat().probed && !cat().error}>
                    <div class="diag-box">
                      <div class="catalog-stats">
                        <span class="pill">
                          {cat().models.length} models
                        </span>
                        <span class="pill muted">
                          {cat().thinking_levels.length} thinking levels
                        </span>
                        <span class="pill muted">
                          {cat().modes.length} modes
                        </span>
                      </div>
                      <Show
                        when={
                          cat().current_model_id ||
                          cat().current_thinking_level ||
                          cat().current_mode_id
                        }
                      >
                        <div class="effective-bar">
                          <span class="effective-label">Active defaults:</span>
                          <Show when={cat().current_model_id}>
                            {(mid) => (
                              <span class="pill model-pill">
                                Model:{" "}
                                {cat().models.find((m) => m.model_id === mid())
                                  ?.name ?? mid()}
                              </span>
                            )}
                          </Show>
                          <Show when={cat().current_thinking_level}>
                            {(tl) => (
                              <span class="pill thinking-pill">
                                Thinking:{" "}
                                {cat().thinking_levels.find(
                                  (t) => t.value === tl()
                                )?.name ?? tl()}
                              </span>
                            )}
                          </Show>
                          <Show when={cat().current_mode_id}>
                            {(md) => (
                              <span class="pill muted">
                                Mode:{" "}
                                {cat().modes.find((m) => m.id === md())?.name ??
                                  md()}
                              </span>
                            )}
                          </Show>
                        </div>
                      </Show>
                      <Show when={cat().models.length > 0}>
                        <div class="diag-models">
                          Models:{" "}
                          {cat()
                            .models.slice(0, 6)
                            .map((m) => m.name)
                            .join(", ")}
                          {cat().models.length > 6
                            ? ` (+${cat().models.length - 6} more)`
                            : ""}
                        </div>
                      </Show>
                    </div>
                  </Show>

                  <Show when={cat().external_defaults}>
                    {(ed) => (
                      <div class="defaults-note">
                        <div class="defaults-note-hdr">
                          <strong>Local CLI Settings</strong>
                          <Show when={ed().settings_path}>
                            {(sp) => (
                              <span class="pill muted mono-small">
                                {sp()}{" "}
                                {ed().settings_exists
                                  ? "(found)"
                                  : "(not created)"}
                              </span>
                            )}
                          </Show>
                        </div>
                        <Show
                          when={ed().entries.length > 0}
                          fallback={
                            <p class="field-hint">
                              {ed().settings_exists
                                ? "No custom model or thinking overrides saved — using built-in agent defaults."
                                : "Settings file not created yet — using built-in agent defaults."}
                            </p>
                          }
                        >
                          <p class="field-hint">
                            Saved CLI overrides (any model or setting not listed
                            uses the agent's built-in defaults):
                          </p>
                          <div class="kv-pills">
                            <For each={ed().entries}>
                              {(entry) => (
                                <span class="kv-pill">
                                  <span class="muted">{entry.label}=</span>
                                  <span>{entry.value}</span>
                                </span>
                              )}
                            </For>
                          </div>
                        </Show>
                        <p class="field-hint">
                          <strong>How to change:</strong> {ed().how_to_change}
                        </p>
                      </div>
                    )}
                  </Show>

                  <Show when={cat().error}>
                    {(err) => (
                      <div class="catalog-err">
                        <div>{err()}</div>
                        <Show when={(cat().auth_methods?.length ?? 0) > 0}>
                          <div class="auth-methods">
                            <span class="muted">Sign-in options:</span>
                            <For each={cat().auth_methods ?? []}>
                              {(am) => (
                                <span
                                  class="pill"
                                  title={am.description ?? am.id}
                                >
                                  {am.name}
                                </span>
                              )}
                            </For>
                          </div>
                        </Show>
                      </div>
                    )}
                  </Show>

                  <details class="adv-details">
                    <summary>Advanced Settings</summary>
                    <div class="adv-body">
                      <div class="field-grid">
                        <label class="field">
                          <span>Executable / Command</span>
                          <input
                            type="text"
                            value={draft().program}
                            onInput={(e) =>
                              updateDraft(agent.provider, {
                                program: e.currentTarget.value,
                              })
                            }
                          />
                        </label>
                        <label class="field">
                          <span>Arguments</span>
                          <input
                            type="text"
                            placeholder="e.g. acp"
                            value={draft().argsText}
                            onInput={(e) =>
                              updateDraft(agent.provider, {
                                argsText: e.currentTarget.value,
                              })
                            }
                          />
                        </label>
                      </div>
                      <label class="field full-width">
                        <span>Environment Variables (KEY=VALUE per line)</span>
                        <textarea
                          rows={2}
                          placeholder="KEY=VALUE"
                          value={draft().envText}
                          onInput={(e) =>
                            updateDraft(agent.provider, {
                              envText: e.currentTarget.value,
                            })
                          }
                        />
                      </label>
                      <div class="composer-actions">
                        <button
                          type="button"
                          class="primary compact-btn"
                          disabled={savingKey() === agent.provider}
                          onClick={() => void saveAndTestAgent(agent.provider)}
                        >
                          {savingKey() === agent.provider
                            ? "Saving..."
                            : "Save & Test"}
                        </button>
                      </div>
                    </div>
                  </details>
                </article>
              );
            }}
          </For>
        </div>
      </div>

      <div class="studio-section">
        <div class="review-topbar">
          <div>
            <h3>ACP Registry</h3>
            <p class="muted studio-sub">
              One-click install and verification from the open Agent Client
              Protocol registry.
            </p>
          </div>
          <button
            type="button"
            class="secondary"
            disabled={refreshingReg()}
            onClick={() => void loadRegistry(true)}
          >
            {refreshingReg() ? "Refreshing..." : "Refresh Registry"}
          </button>
        </div>

        <Show when={registry()?.warning}>
          {(w) => <div class="cli-hint">{w()}</div>}
        </Show>

        <div class="search-row">
          <input
            type="search"
            placeholder="Filter registry agents..."
            value={filterText()}
            onInput={(e) => setFilterText(e.currentTarget.value)}
          />
        </div>

        <div class="registry-grid">
          <For each={filteredRegistry()}>
            {(item) => (
              <article class="card registry-card">
                <div class="role-editor-top">
                  <div class="run-hdr-left">
                    <Lamp
                      color={
                        item.connected
                          ? "green"
                          : item.installed
                            ? "blue"
                            : "amber"
                      }
                      on={item.connected || item.installed}
                      blink={!item.connected && item.installed}
                    />
                    <strong>{item.name}</strong>
                    <Show when={item.version}>
                      {(v) => (
                        <span class="pill muted">
                          {item.update_available
                            ? `v${item.installed_version} → v${v()}`
                            : `v${v()}`}
                        </span>
                      )}
                    </Show>
                  </div>
                  <button
                    type="button"
                    class={item.connected && !item.update_available ? "secondary compact-btn" : "primary compact-btn"}
                    disabled={
                      !item.supported_on_platform ||
                      installingId() === item.id
                    }
                    onClick={() => void installFromRegistry(item.id)}
                  >
                    {installingId() === item.id
                      ? "Connecting..."
                      : !item.supported_on_platform
                        ? "Unsupported"
                        : item.update_available
                          ? "Update"
                          : item.connected
                            ? "Connected"
                            : item.installed
                              ? "Reconnect"
                              : "Install"}
                  </button>
                </div>

                <Show when={item.description}>
                  {(d) => <p class="muted reg-desc">{d()}</p>}
                </Show>

                <div class="registry-meta">
                  <span class="pill muted">{item.provider_key}</span>
                  <Show when={item.repository}>
                    {(repo) => (
                      <a
                        class="reg-link"
                        href={repo()}
                        target="_blank"
                        rel="noreferrer"
                      >
                        Source
                      </a>
                    )}
                  </Show>
                </div>
              </article>
            )}
          </For>
        </div>
      </div>

      <details class="adv-details custom-agent-box">
        <summary>+ Add Custom ACP Agent</summary>
        <form class="adv-body" onSubmit={(e) => void addCustomAgent(e)}>
          <div class="field-grid">
            <label class="field">
              <span>Agent Key (e.g. goose)</span>
              <input
                type="text"
                placeholder="goose"
                value={customProvider()}
                onInput={(e) => setCustomProvider(e.currentTarget.value)}
              />
            </label>
            <label class="field">
              <span>Executable / Command</span>
              <input
                type="text"
                placeholder="/path/to/agent-acp"
                value={customProgram()}
                onInput={(e) => setCustomProgram(e.currentTarget.value)}
              />
            </label>
            <label class="field">
              <span>Arguments</span>
              <input
                type="text"
                placeholder="acp"
                value={customArgs()}
                onInput={(e) => setCustomArgs(e.currentTarget.value)}
              />
            </label>
          </div>
          <label class="field full-width">
            <span>Environment Variables (KEY=VALUE per line)</span>
            <textarea
              rows={2}
              value={customEnv()}
              onInput={(e) => setCustomEnv(e.currentTarget.value)}
            />
          </label>
          <div class="composer-actions">
            <button
              type="submit"
              class="primary compact-btn"
              disabled={addingCustom()}
            >
              {addingCustom() ? "Adding..." : "Add & Test"}
            </button>
          </div>
        </form>
      </details>
    </section>
  );
}
