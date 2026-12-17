import { createMemo, createResource, createSignal, For, Show } from "solid-js";

type IsolationMode = "inherit" | "project-only" | "strict";

interface IsolationPolicy {
  mode: IsolationMode;
  allow_mcp_servers?: string[];
}

interface DiscoveredServer {
  name: string;
  scope: "user" | "project";
  transport: string;
  enabled: boolean;
  source: string;
}

interface ProviderServers {
  provider: string;
  display_name: string;
  discoverable: boolean;
  servers: DiscoveredServer[];
}

interface AgentPolicy {
  role: string;
  binding: string;
  provider: string;
  enabled: boolean;
  runner: string | null;
  policy: IsolationPolicy;
  role_override: boolean;
}

interface ProjectMcp {
  policy: IsolationPolicy;
  providers: ProviderServers[];
  agents: AgentPolicy[];
}

const MODE_LABEL: Record<IsolationMode, string> = {
  inherit: "inherits every agent MCP server",
  "project-only": "project config + allowed servers",
  strict: "allowed servers only",
};

/** Explains when a server is reachable regardless of its checkbox. */
function availabilityNote(server: DiscoveredServer, mode: IsolationMode): string | null {
  if (!server.enabled) return "disabled in agent config";
  if (mode === "inherit") return "available (project inherits agent config)";
  if (server.scope === "project" && mode === "project-only") {
    return "always available in project-only mode";
  }
  return null;
}

function sameSet(a: Set<string>, b: Set<string>): boolean {
  return a.size === b.size && [...a].every((name) => b.has(name));
}

export default function McpServersPanel() {
  const [allowed, setAllowed] = createSignal<Set<string>>(new Set());
  const [status, setStatus] = createSignal("");
  const [error, setError] = createSignal("");
  const [saving, setSaving] = createSignal(false);

  const load = (data: ProjectMcp) => {
    setAllowed(new Set(data.policy.allow_mcp_servers ?? []));
    return data;
  };
  const [project, { mutate, refetch }] = createResource(async () => {
    const response = await fetch("/api/project/mcp");
    if (!response.ok) throw new Error(await response.text());
    return load(await response.json());
  });

  const saved = createMemo(() => new Set(project()?.policy.allow_mcp_servers ?? []));
  const dirty = createMemo(() => !sameSet(allowed(), saved()));
  const mode = createMemo<IsolationMode>(() => project()?.policy.mode ?? "project-only");

  // Allowlist entries that no agent on this machine declares any more.
  const orphaned = createMemo(() => {
    const known = new Set(
      (project()?.providers ?? []).flatMap((p) => p.servers.map((s) => s.name))
    );
    return [...allowed()].filter((name) => !known.has(name)).sort();
  });

  function toggle(name: string, on: boolean) {
    const next = new Set(allowed());
    if (on) next.add(name);
    else next.delete(name);
    setAllowed(next);
    setStatus("");
  }

  async function save() {
    setSaving(true);
    setStatus("");
    setError("");
    try {
      const response = await fetch("/api/project/mcp", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ allow_mcp_servers: [...allowed()] }),
      });
      if (!response.ok) throw new Error(await response.text());
      mutate(load(await response.json()));
      setStatus("Saved to .args0/config.toml");
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setSaving(false);
    }
  }

  const ServerRow = (props: { server: DiscoveredServer }) => {
    const note = () => availabilityNote(props.server, mode());
    return (
      <label class="checkbox-row">
        <input
          type="checkbox"
          checked={allowed().has(props.server.name)}
          disabled={saving() || !props.server.enabled}
          onChange={(e) => toggle(props.server.name, e.currentTarget.checked)}
        />
        <span>
          <strong>{props.server.name}</strong>{" "}
          <span class="pill muted mono-small">{props.server.scope}</span>{" "}
          <span class="pill muted mono-small">{props.server.transport}</span>
          <Show when={note()}>
            {(text) => <span class="muted"> · {text()}</span>}
          </Show>
          <br />
          <span class="muted mono-small" title={props.server.source}>
            {props.server.source}
          </span>
        </span>
      </label>
    );
  };

  return (
    <section class="settings-section">
      <div class="settings-section-hdr">
        <div>
          <h2>MCP Servers</h2>
          <p class="muted">
            Choose which MCP servers already configured in each agent CLI this project's
            agents may use. Agents are isolated from their own MCP servers by default;
            ticked servers are re-enabled. Server names are shared, so allowing a name
            allows it for every agent that defines it.
          </p>
        </div>
        <div class="role-top-btns">
          <button
            type="button"
            onClick={() => void refetch()}
            disabled={project.loading || saving()}
          >
            Rescan
          </button>
          <button
            type="button"
            class="primary"
            onClick={() => void save()}
            disabled={!dirty() || saving()}
          >
            {saving() ? "Saving…" : "Save"}
          </button>
        </div>
      </div>

      <Show when={status()}>
        <p role="status" class="muted">{status()}</p>
      </Show>
      <Show when={error()}>
        <p role="alert" class="alert-err">{error()}</p>
      </Show>
      <Show when={project.loading && !project()}>
        <p class="muted">Scanning agent configuration…</p>
      </Show>
      <Show when={project.error}>
        <p role="alert" class="alert-err">Could not load MCP settings.</p>
        <button type="button" onClick={() => void refetch()}>Retry</button>
      </Show>

      <Show when={project()}>
        {(data) => (
          <>
            <Show when={mode() === "inherit"}>
              <p class="muted">
                Project tool isolation is <code>inherit</code>: agents load all of their
                own MCP servers and this allowlist has no effect.
              </p>
            </Show>

            <For
              each={data().providers}
              fallback={<p class="muted">No agents are configured for this project.</p>}
            >
              {(provider) => (
                <div class="card opt-section">
                  <h3>{provider.display_name}</h3>
                  <Show
                    when={provider.discoverable}
                    fallback={
                      <p class="muted">
                        args0 cannot read this agent's MCP configuration, so its servers
                        can't be listed or allowed here.
                      </p>
                    }
                  >
                    <For
                      each={provider.servers}
                      fallback={
                        <p class="muted">No MCP servers configured for this agent.</p>
                      }
                    >
                      {(server) => <ServerRow server={server} />}
                    </For>
                  </Show>
                </div>
              )}
            </For>

            <Show when={orphaned().length > 0}>
              <div class="card opt-section">
                <h3>Not found in any agent</h3>
                <p class="muted">
                  These allowed names are not configured in any agent on this machine
                  (they may exist on a remote runner). Untick to remove them.
                </p>
                <For each={orphaned()}>
                  {(name) => (
                    <label class="checkbox-row">
                      <input
                        type="checkbox"
                        checked
                        disabled={saving()}
                        onChange={(e) => toggle(name, e.currentTarget.checked)}
                      />
                      <strong>{name}</strong>
                    </label>
                  )}
                </For>
              </div>
            </Show>

            <div class="card opt-section">
              <h3>Roles</h3>
              <p class="muted">
                Servers are listed from this machine's agent config; remote runners use
                their own.
              </p>
              <For each={data().agents} fallback={<p class="muted">No roles.</p>}>
                {(agent) => (
                  <div>
                    <strong>{agent.role}</strong>
                    <span class="muted">
                      {" "}/ {agent.binding} · {agent.provider} · {agent.runner ?? "local"}
                      {agent.enabled ? "" : " · disabled"}
                    </span>
                    <span>
                      {" "}— <code>{agent.policy.mode}</code>: {MODE_LABEL[agent.policy.mode]}
                    </span>
                    <Show when={agent.role_override}>
                      <span class="muted">
                        {" "}(role override; allows{" "}
                        {(agent.policy.allow_mcp_servers ?? []).join(", ") || "none"})
                      </span>
                    </Show>
                  </div>
                )}
              </For>
            </div>
          </>
        )}
      </Show>
    </section>
  );
}
