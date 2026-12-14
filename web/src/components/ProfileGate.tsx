import { createSignal, For, Show } from "solid-js";
import BrandLogo from "./BrandLogo";
import type {
  ProjectProfileResponse,
  WorkspaceProfile,
  WorktreeHydrationConfig,
} from "../types";

export default function ProfileGate(props: {
  project: string;
  projectRoot: string;
  configExists: boolean;
  configPath: string;
  detectedStacks: string[];
  detectedWorktree: WorktreeHydrationConfig | null;
  onProfileSelected: (resp: ProjectProfileResponse) => void;
}) {
  const [selected, setSelected] = createSignal<WorkspaceProfile>(
    props.detectedStacks.length > 0 ? "dev" : "research"
  );
  const [applyDefaults, setApplyDefaults] = createSignal(!props.configExists);
  const [submitting, setSubmitting] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);

  const hasDetectedHydration = () => {
    const wt = props.detectedWorktree;
    if (!wt) return false;
    return (
      Object.keys(wt.env ?? {}).length > 0 ||
      (wt.symlink_paths ?? []).length > 0 ||
      (wt.copy_paths ?? []).length > 0
    );
  };

  const handleSubmit = async (e: Event) => {
    e.preventDefault();
    setSubmitting(true);
    setError(null);
    try {
      const res = await fetch("/api/project/profile", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          profile: selected(),
          apply_defaults: props.configExists ? applyDefaults() : true,
        }),
      });
      if (!res.ok) {
        setError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const data: ProjectProfileResponse = await res.json();
      props.onProfileSelected(data);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div
      class="profile-gate-backdrop"
      role="dialog"
      aria-modal="true"
      aria-labelledby="profile-gate-title"
    >
      <form class="card profile-gate-modal" onSubmit={handleSubmit}>
        <div class="profile-gate-hdr">
          <BrandLogo size="lg" />
          <div>
            <h1 id="profile-gate-title">Choose Repository Profile</h1>
            <p class="muted">
              Select how <strong>args[0]</strong> configures roles, verdicts,
              worktree caches, and workbench tabs for{" "}
              <code>{props.project}</code>.
            </p>
          </div>
        </div>

        <div class="profile-gate-repo-meta">
          <span class="pill mono-small" title={props.projectRoot}>
            {props.projectRoot || props.project}
          </span>
          <Show when={props.detectedStacks.length > 0}>
            <For each={props.detectedStacks}>
              {(stack) => <span class="pill ok-pill">{stack}</span>}
            </For>
          </Show>
          <Show when={props.configExists}>
            <span class="pill warn-pill">existing .args0/config.toml</span>
          </Show>
        </div>

        <div class="profile-gate-grid">
          <button
            type="button"
            class={`profile-card ${selected() === "dev" ? "active" : ""}`}
            onClick={() => setSelected("dev")}
          >
            <div class="profile-card-top">
              <strong>Developer</strong>
              <span class="pill model-pill">profile = "dev"</span>
            </div>
            <p class="profile-card-desc">
              Streamlined engineering workbench for normal apps, services, and
              CLI/web repos.
            </p>
            <ul class="profile-card-list">
              <li>
                <strong>Roles:</strong> <code>@Coder</code> (default),{" "}
                <code>@Planner</code>, cold <code>@Reviewer</code>
              </li>
              <li>
                <strong>Verdicts:</strong> Code-review schema (
                <code>approve</code> / <code>request-changes</code> /{" "}
                <code>needs-tests</code> + <code>file:line</code> findings)
              </li>
              <li>
                <strong>Worktrees:</strong> Open <code>allowed_paths</code> +
                build cache &amp; dependency hydration
              </li>
              <li>
                <strong>UI &amp; MCP:</strong> Engineering Ledger (ADRs/Specs);
                hides Python Kernel &amp; Artifacts tabs (backups stay in
                Settings)
              </li>
            </ul>
          </button>

          <button
            type="button"
            class={`profile-card ${selected() === "research" ? "active" : ""}`}
            onClick={() => setSelected("research")}
          >
            <div class="profile-card-top">
              <strong>Researcher</strong>
              <span class="pill accent">profile = "research"</span>
            </div>
            <p class="profile-card-desc">
              Scientific &amp; ML experimentation workbench with falsification
              gates and provenance.
            </p>
            <ul class="profile-card-list">
              <li>
                <strong>Roles:</strong> <code>@Proposer</code> (default),{" "}
                <code>@Runner</code>, cold <code>@Referee</code>
              </li>
              <li>
                <strong>Verdicts:</strong> Null-test schema (
                <code>confirmed</code> / <code>artifact</code> /{" "}
                <code>needs-this-null</code>)
              </li>
              <li>
                <strong>Tools:</strong> Python COW-fork Kernel &amp; Sealed
                Artifacts CAS enabled
              </li>
              <li>
                <strong>UI &amp; MCP:</strong> Research Ledger (Records,
                Citations, Knowledge), Kernel &amp; Vault tabs
              </li>
            </ul>
          </button>
        </div>

        <Show when={selected() === "dev" && hasDetectedHydration()}>
          <div class="profile-hydration-preview">
            <strong>Auto-detected worktree cache hydration:</strong>
            <div class="profile-hydration-items">
              <For each={Object.entries(props.detectedWorktree?.env ?? {})}>
                {([k, v]) => (
                  <code class="mono-small">
                    {k}={v}
                  </code>
                )}
              </For>
              <For each={props.detectedWorktree?.symlink_paths ?? []}>
                {(p) => <code class="mono-small">symlink: {p}</code>}
              </For>
            </div>
          </div>
        </Show>

        <Show when={props.configExists}>
          <label class="checkbox-row profile-defaults-toggle">
            <input
              type="checkbox"
              checked={applyDefaults()}
              onChange={(e) => setApplyDefaults(e.currentTarget.checked)}
            />
            <span>
              Reset roles and path defaults to this profile&apos;s starter
              template (uncheck to preserve existing{" "}
              <code>{props.configPath || ".args0/config.toml"}</code> settings)
            </span>
          </label>
        </Show>

        <Show when={error()}>{(err) => <div class="banner-err">{err()}</div>}</Show>

        <div class="profile-gate-actions">
          <span class="muted mono-small">
            Always loads <code>AGENTS.md</code>, <code>CLAUDE.md</code> &amp;{" "}
            <code>.args0/memory.md</code> regardless of profile.
          </span>
          <button
            type="submit"
            class="primary"
            disabled={submitting()}
          >
            {submitting()
              ? "Saving profile..."
              : `Continue as ${selected() === "dev" ? "Developer" : "Researcher"}`}
          </button>
        </div>
      </form>
    </div>
  );
}
