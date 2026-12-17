import { createResource, createSignal, For, Show } from "solid-js";

interface IsolationPolicy {
  mode: "inherit" | "project-only" | "strict";
  allow_mcp_servers?: string[];
}

interface AgentPolicy {
  role: string;
  binding: string;
  provider: string;
  supports_exceptions: boolean;
  enabled: boolean;
  runner: string | null;
  policy: IsolationPolicy;
  role_override: boolean;
}

interface ProjectMcp {
  policy: IsolationPolicy;
  agents: AgentPolicy[];
}

function accessSummary(agent: AgentPolicy): string {
  if (!agent.enabled) return "Disabled binding";
  if (agent.policy.mode === "inherit") return "Inherits provider configuration";
  if (!agent.supports_exceptions) return "Provider controls external MCP access";
  const names = agent.policy.allow_mcp_servers ?? [];
  const exceptions = names.length ? names.join(", ") : "None";
  if (agent.policy.mode === "project-only") {
    return `Project configuration plus user-server exceptions: ${exceptions}`;
  }
  return `Configured exceptions: ${exceptions}`;
}

export default function McpServersPanel() {
  const [names, setNames] = createSignal("");
  const [status, setStatus] = createSignal("");
  const [saving, setSaving] = createSignal(false);
  const [project, { mutate, refetch }] = createResource(async () => {
    const response = await fetch("/api/project/mcp");
    if (!response.ok) throw new Error(await response.text());
    const data: ProjectMcp = await response.json();
    setNames((data.policy.allow_mcp_servers ?? []).join("\n"));
    return data;
  });

  async function save(event: SubmitEvent) {
    event.preventDefault();
    setSaving(true);
    setStatus("");
    try {
      const response = await fetch("/api/project/mcp", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ allow_mcp_servers: names().split(/\r?\n/) }),
      });
      if (!response.ok) throw new Error(await response.text());
      const data: ProjectMcp = await response.json();
      mutate(data);
      setNames((data.policy.allow_mcp_servers ?? []).join("\n"));
      setStatus("Saved to .args0/config.toml");
    } catch (error) {
      setStatus(error instanceof Error ? error.message : String(error));
    } finally {
      setSaving(false);
    }
  }

  return (
    <section>
      <h3>External MCP servers</h3>
      <Show when={project.loading}><p>Loading MCP settings…</p></Show>
      <Show when={project.error}>
        <p role="alert">Could not load MCP settings.</p>
        <button type="button" onClick={() => void refetch()}>Retry</button>
      </Show>
      <Show when={!project.error && project()}>
        {(data) => (
          <>
            <form onSubmit={save}>
              <label class="field">
                <span>Project Codex server exceptions</span>
                <textarea
                  rows={4}
                  value={names()}
                  disabled={saving()}
                  onInput={(event) => setNames(event.currentTarget.value)}
                  aria-describedby="project-mcp-help"
                />
              </label>
              <p id="project-mcp-help">
                Enter one configured server name per line. These exceptions apply to Codex
                in project-only and strict modes when the role inherits project policy.
                Define server commands and URLs in your provider configuration.
              </p>
              <button type="submit" class="primary" disabled={saving()}>Save</button>
              <p role="status">{status()}</p>
            </form>
            <h4>Configured agent access</h4>
            <p>Server connectivity and access on the runner are unverified.</p>
            <For each={data().agents} fallback={<p>No configured agents.</p>}>
              {(agent) => (
                <div>
                  <strong>{agent.role} / {agent.binding}</strong>
                  <span> · {agent.provider} · {agent.runner ?? "local"} · {agent.policy.mode}</span>
                  <p>{accessSummary(agent)} ({agent.role_override ? "role policy" : "project policy"})</p>
                </div>
              )}
            </For>
          </>
        )}
      </Show>
    </section>
  );
}
