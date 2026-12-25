import { createEffect, createMemo, createSignal, For, Show } from "solid-js";
import {
  activeTheme,
  activeUiStyle,
  listThemes,
  setTheme,
  setUiStyle,
  type ThemeDefinition,
  type UiStyle,
} from "../themes";
import {
  Button,
  Checkbox,
  Collapsible,
  SegmentGroup,
  Switch,
  Tabs,
} from "../ui";
import type {
  AttachmentGcReport,
  AttachmentStats,
  BackupStatusView,
  ConfigReloadReport,
  DelegationConfig,
  McpBridgeConfig,
  ProjectProfileResponse,
  ProviderCatalog,
  ProviderQuota,
  Role,
  RunnerNodeView,
  WorkspaceProfile,
  WorktreeHydrationConfig,
  WorktreeInfo,
  WorktreeScope,
} from "../types";
import {
  notificationsOn,
  setNotificationsOn,
  setTabHighlightOn,
  tabHighlightOn,
} from "../utils/attention";
import AgentsPanel from "./AgentsPanel";
import BrandLogo from "./BrandLogo";
import McpServersPanel from "./McpServersPanel";
import OptimizerPanel from "./OptimizerPanel";
import RemoteAccess from "./RemoteAccess";
import RoleStudio from "./RoleStudio";
import RunnersPanel from "./RunnersPanel";
import VaultPanel from "./VaultPanel";
import { formatAttachmentBytes } from "../utils/attachments";

export type SettingsSection =
  | "appearance"
  | "notifications"
  | "workspace"
  | "roles"
  | "agents"
  | "mcp"
  | "runners"
  | "optimizer"
  | "backups"
  | "remote";

const SECTIONS: { id: SettingsSection; label: string }[] = [
  { id: "appearance", label: "Appearance & Themes" },
  { id: "notifications", label: "Notifications" },
  { id: "workspace", label: "Workspace & Profile" },
  { id: "roles", label: "Roles & Models" },
  { id: "agents", label: "Agents" },
  { id: "mcp", label: "MCP Servers" },
  { id: "runners", label: "Runner Nodes" },
  { id: "optimizer", label: "Tokens & Optimizer" },
  { id: "backups", label: "Hot Backups" },
  { id: "remote", label: "Remote Access" },
];

export default function SettingsPanel(props: {
  section: SettingsSection;
  onSelectSection: (section: SettingsSection) => void;
  onBack: () => void;
  // Workspace / Profile props
  profile: WorkspaceProfile | null;
  project: string;
  projectRoot: string;
  kernelEnabled: boolean;
  artifactsEnabled: boolean;
  detectedStacks: string[];
  worktreeConfig: WorktreeHydrationConfig | null;
  onProfileUpdated: (resp: ProjectProfileResponse) => Promise<void> | void;
  onReloadConfig?: () => Promise<ConfigReloadReport>;
  // RoleStudio props
  roles: Role[];
  defaultRole: string;
  verifyRole: string;
  worktreeScope: WorktreeScope;
  configPath: string;
  catalogs: ProviderCatalog[];
  providerQuotas?: ProviderQuota[];
  runners: RunnerNodeView[];
  delegationConfig: DelegationConfig | null;
  mcpConfig: McpBridgeConfig | null;
  onSaveRoles: (
    roles: Role[],
    defaultRole: string,
    verifyRole: string,
    worktreeScope: WorktreeScope
  ) => Promise<void>;
  onSaveDelegationConfig: (
    delegation: DelegationConfig,
    mcp: McpBridgeConfig
  ) => Promise<void>;
  onProbeAll: () => Promise<void>;
  onProbeProvider: (
    provider: string,
    overrides?: Record<string, unknown>
  ) => Promise<ProviderCatalog | null>;
  onResetSession: (roleName: string) => void;
  // AgentsPanel props
  onCatalogUpdated: (cat: ProviderCatalog) => void;
  // RunnersPanel props
  onRefreshRunners: () => void;
  onOpenKernel: (nodeId: string) => void;
  // OptimizerPanel props
  activeConversationId: string;
  optimizerTick?: number;
  onCiteId: (id: number) => void;
  // Backups props
  worktrees: WorktreeInfo[];
  backupsTick?: number;
  backupStatusEvent?: BackupStatusView | null;
  onAskReferee: (prompt: string) => void;
}) {
  const [modeFilter, setModeFilter] = createSignal<"all" | "dark" | "light">(
    "all"
  );
  const [notifyError, setNotifyError] = createSignal<string | null>(null);
  const [previewSwitch, setPreviewSwitch] = createSignal(true);
  const [previewCheck, setPreviewCheck] = createSignal(true);
  const [previewInput, setPreviewInput] = createSignal("args[0] tactile workbench");
  const [wsProfile, setWsProfile] = createSignal<WorkspaceProfile>(
    props.profile ?? "dev"
  );
  const [wsKernel, setWsKernel] = createSignal(props.kernelEnabled);
  const [wsArtifacts, setWsArtifacts] = createSignal(props.artifactsEnabled);
  const [wsApplyDefaults, setWsApplyDefaults] = createSignal(false);
  const [wsSaving, setWsSaving] = createSignal(false);
  const [wsErr, setWsErr] = createSignal<string | null>(null);
  const [wsOk, setWsOk] = createSignal<string | null>(null);
  const [configReloading, setConfigReloading] = createSignal(false);
  const [configReloadErr, setConfigReloadErr] = createSignal<string | null>(null);
  const [configReloadOk, setConfigReloadOk] = createSignal<string | null>(null);
  const [attStats, setAttStats] = createSignal<AttachmentStats | null>(null);
  const [attGcRunning, setAttGcRunning] = createSignal(false);
  const [attGcMsg, setAttGcMsg] = createSignal<string | null>(null);
  const [attGcErr, setAttGcErr] = createSignal<string | null>(null);

  const loadAttachmentStats = async () => {
    try {
      const res = await fetch("/api/attachments/stats");
      if (res.ok) {
        setAttStats((await res.json()) as AttachmentStats);
      }
    } catch {
      // Non-fatal; leave stats empty if offline.
    }
  };

  const handleRunAttachmentGc = async () => {
    setAttGcRunning(true);
    setAttGcErr(null);
    setAttGcMsg(null);
    try {
      const res = await fetch("/api/attachments/gc", { method: "POST" });
      if (!res.ok) {
        setAttGcErr((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const report = (await res.json()) as AttachmentGcReport;
      setAttGcMsg(
        `Scanned ${report.scanned} blobs: deleted ${report.deleted_blobs} orphaned (${formatAttachmentBytes(report.reclaimed_bytes)} reclaimed), kept ${report.kept_referenced} referenced.`
      );
      await loadAttachmentStats();
    } catch (err) {
      setAttGcErr(err instanceof Error ? err.message : String(err));
    } finally {
      setAttGcRunning(false);
    }
  };

  createEffect(() => {
    if (props.section === "workspace") {
      void loadAttachmentStats();
    }
  });

  createEffect(() => {
    if (props.profile) setWsProfile(props.profile);
    setWsKernel(props.kernelEnabled);
    setWsArtifacts(props.artifactsEnabled);
  });

  const handleReloadConfig = async () => {
    if (!props.onReloadConfig) return;
    setConfigReloading(true);
    setConfigReloadErr(null);
    setConfigReloadOk(null);
    try {
      const report = await props.onReloadConfig();
      if (report.changed_sections.length > 0) {
        setConfigReloadOk(
          `Reloaded config: ${report.changed_sections.join(", ")}${
            report.sessions_reset ? " (warm sessions reset)" : ""
          }`
        );
      } else {
        setConfigReloadOk("Config reloaded (no changes)");
      }
    } catch (err) {
      setConfigReloadErr(err instanceof Error ? err.message : String(err));
    } finally {
      setConfigReloading(false);
    }
  };

  const handleSaveWorkspaceProfile = async (e: Event) => {
    e.preventDefault();
    setWsSaving(true);
    setWsErr(null);
    setWsOk(null);
    try {
      const res = await fetch("/api/project/profile", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          profile: wsProfile(),
          apply_defaults: wsApplyDefaults(),
          kernel_enabled: wsApplyDefaults() ? undefined : wsKernel(),
          artifacts_enabled: wsApplyDefaults() ? undefined : wsArtifacts(),
        }),
      });
      if (!res.ok) {
        setWsErr((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const data: ProjectProfileResponse = await res.json();
      setWsApplyDefaults(false);
      await props.onProfileUpdated(data);
      setWsOk(`Updated workspace profile to "${data.profile ?? wsProfile()}"`);
    } catch (err) {
      setWsErr(err instanceof Error ? err.message : String(err));
    } finally {
      setWsSaving(false);
    }
  };

  const groupedThemes = createMemo(() => {
    const filter = modeFilter();
    const filtered = listThemes().filter(
      (t) => filter === "all" || t.mode === filter
    );
    const byFamily = new Map<string, ThemeDefinition[]>();
    for (const t of filtered) {
      const group = byFamily.get(t.family);
      if (group) group.push(t);
      else byFamily.set(t.family, [t]);
    }
    const orderedFamilies = Array.from(byFamily.keys()).sort((a, b) => {
      if (a === "Catppuccin") return -1;
      if (b === "Catppuccin") return 1;
      if (a === "Coding Themes") return -1;
      if (b === "Coding Themes") return 1;
      return a.localeCompare(b);
    });
    return orderedFamilies.map((family) => ({
      family,
      items: byFamily.get(family) ?? [],
    }));
  });

  const themeSwatches = (t: ThemeDefinition) => [
    t.palette.bg,
    t.palette.surface,
    t.palette.accent,
    t.palette.ok,
    t.palette.warn,
    t.palette.danger,
    t.palette.purple,
    t.palette.synNumber,
  ];

  return (
    <div class="settings-page">
      <aside class="settings-sidebar">
        <div class="settings-sidebar-top">
          <span class="settings-sidebar-title">Settings</span>
          <button
            type="button"
            class="compact-btn"
            onClick={() => props.onBack()}
          >
            ← Workbench
          </button>
        </div>

        <nav class="settings-nav" aria-label="Settings sections">
          <For each={SECTIONS}>
            {(sec) => (
              <button
                type="button"
                class={props.section === sec.id ? "active" : ""}
                onClick={() => props.onSelectSection(sec.id)}
              >
                {sec.label}
              </button>
            )}
          </For>
        </nav>
      </aside>

      <div class="settings-body">
        <Show when={props.section === "appearance"}>
          <section class="settings-section">
            <div class="settings-section-hdr">
              <div>
                <h2>Appearance &amp; Coding Themes</h2>
                <p class="muted">
                  Customize the workbench and CodeMirror editor palette. Saved
                  automatically in your browser.
                </p>
              </div>
              <SegmentGroup
                aria-label="Filter themes by mode"
                value={modeFilter()}
                onValueChange={(v) => setModeFilter(v)}
                options={[
                  { value: "all", label: "All" },
                  { value: "dark", label: "Dark" },
                  { value: "light", label: "Light" },
                ]}
              />
            </div>

            <div class="ui-style-bar">
              <div class="ui-style-bar-copy">
                <div class="ui-style-bar-title">
                  <span>Surface Style</span>
                  <span class="pill model-pill">
                    {activeUiStyle() === "tactile" ? "Tactile Bevel" : "Flat"}
                  </span>
                </div>
                <p class="ui-style-bar-desc">
                  Compact-density layout is always active. Optionally layer directional bevels,
                  recessed wells, and press physics on top of any theme.
                </p>
              </div>
              <SegmentGroup<UiStyle>
                aria-label="Surface style"
                value={activeUiStyle()}
                onValueChange={(v) => setUiStyle(v)}
                options={[
                  { value: "flat", label: "Flat" },
                  { value: "tactile", label: "Tactile Bevel" },
                ]}
              />
            </div>

            <div class="card theme-preview-card">
              <div class="theme-preview-brand">
                <BrandLogo size="lg" />
                <div class="catalog-stats">
                  <strong>{activeTheme().name}</strong>
                  <span class="pill model-pill">{activeTheme().family}</span>
                  <span class="pill muted">{activeTheme().mode}</span>
                </div>
                <p class="muted studio-sub">{activeTheme().description}</p>
              </div>

              <Tabs
                defaultValue="controls"
                items={[
                  {
                    value: "controls",
                    label: "Ark UI Controls",
                    content: (
                      <div class="tactile-showcase-grid">
                        <div class="tactile-showcase-group">
                          <span class="tactile-showcase-label">Actions</span>
                          <div class="tactile-showcase-row">
                            <Button size="sm">Default</Button>
                            <Button size="sm" variant="primary">
                              Primary
                            </Button>
                            <Button size="sm" variant="destructive">
                              Destructive
                            </Button>
                          </div>
                          <input
                            type="text"
                            class="ui-input"
                            value={previewInput()}
                            onInput={(e) => setPreviewInput(e.currentTarget.value)}
                            aria-label="Preview text input"
                          />
                        </div>

                        <div class="tactile-showcase-group">
                          <span class="tactile-showcase-label">State Primitives</span>
                          <div class="tactile-showcase-row">
                            <Switch
                              checked={previewSwitch()}
                              onCheckedChange={setPreviewSwitch}
                              label="Tactile physics"
                            />
                            <Checkbox
                              checked={previewCheck()}
                              onCheckedChange={setPreviewCheck}
                              label="Bevel focus"
                            />
                          </div>
                          <Collapsible title="Collapsible inspection well">
                            Uses Ark UI state attributes (<code>data-state</code>,{" "}
                            <code>data-selected</code>) derived from the active theme palette.
                          </Collapsible>
                        </div>
                      </div>
                    ),
                  },
                  {
                    value: "syntax",
                    label: "Syntax Preview",
                    content: (
                      <pre class="theme-preview-code">
                        <code>
                          <span class="syn-cmt">
                            {"// Syntax-highlighted workbench & CodeMirror preview\n"}
                          </span>
                          <span class="syn-kw">export async function</span>{" "}
                          <span class="syn-fn">dispatch</span>
                          <span class="syn-brk">(</span>
                          <span class="syn-var">args</span>
                          <span class="syn-op">:</span>{" "}
                          <span class="syn-type">ResearchArg</span>
                          <span class="syn-brk">[]) {"{\n"}</span>
                          {"  "}
                          <span class="syn-kw">const</span>{" "}
                          <span class="syn-var">entry</span>{" "}
                          <span class="syn-op">=</span>{" "}
                          <span class="syn-fn">args</span>
                          <span class="syn-brk">[</span>
                          <span class="syn-num">0</span>
                          <span class="syn-brk">]</span>
                          <span class="syn-op">;</span>
                          {"\n  "}
                          <span class="syn-kw">return</span>{" "}
                          <span class="syn-fn">verifyGate</span>
                          <span class="syn-brk">(</span>
                          <span class="syn-var">entry</span>
                          <span class="syn-op">,</span>{" "}
                          <span class="syn-str">"confirmed"</span>
                          <span class="syn-brk">)</span>
                          <span class="syn-op">;</span>
                          {"\n"}
                          <span class="syn-brk">{"}"}</span>
                        </code>
                      </pre>
                    ),
                  },
                ]}
              />
            </div>

            <For each={groupedThemes()}>
              {(group) => (
                <div class="theme-family-group">
                  <div class="theme-family-hdr">
                    <h3>{group.family}</h3>
                    <span class="pill muted">{group.items.length}</span>
                  </div>
                  <div class="theme-grid">
                    <For each={group.items}>
                      {(theme) => {
                        const isActive = () => activeTheme().id === theme.id;
                        return (
                          <button
                            type="button"
                            class={`theme-card ${isActive() ? "active" : ""}`}
                            onClick={() => setTheme(theme.id)}
                          >
                            <div class="theme-card-top">
                              <span class="theme-card-name">{theme.name}</span>
                              <div class="catalog-stats">
                                <span class="pill muted">{theme.mode}</span>
                                <Show when={isActive()}>
                                  <span class="pill ok-pill">active</span>
                                </Show>
                              </div>
                            </div>
                            <p class="theme-card-desc">{theme.description}</p>
                            <div class="theme-swatches">
                              <For each={themeSwatches(theme)}>
                                {(hex) => (
                                  <span
                                    class="theme-swatch"
                                    style={{ background: hex }}
                                  />
                                )}
                              </For>
                            </div>
                          </button>
                        );
                      }}
                    </For>
                  </div>
                </div>
              )}
            </For>
          </section>
        </Show>

        <Show when={props.section === "notifications"}>
          <section class="settings-section">
            <div class="settings-section-hdr">
              <div>
                <h2>Notifications</h2>
                <p class="muted">
                  Get your attention when a thread is waiting for an answer, a
                  permission, or a handoff approval. Saved in this browser.
                </p>
              </div>
            </div>
            <Show when={notifyError()}>
              {(err) => <div class="banner-err" role="alert">{err()}</div>}
            </Show>
            <div class="ui-style-bar">
              <Switch
                checked={notificationsOn()}
                onCheckedChange={(on) =>
                  void setNotificationsOn(on).then(setNotifyError)
                }
                label="Desktop notifications"
              />
              <p class="ui-style-bar-desc">
                Shown only while this window is not focused.
              </p>
            </div>
            <div class="ui-style-bar">
              <Switch
                checked={tabHighlightOn()}
                onCheckedChange={setTabHighlightOn}
                label="Highlight browser tab"
              />
              <p class="ui-style-bar-desc">
                Adds a waiting count to the tab title and a dot to its icon.
              </p>
            </div>
          </section>
        </Show>

        <Show when={props.section === "workspace"}>
          <section class="settings-section">
            <div class="settings-section-hdr">
              <div>
                <h2>Workspace &amp; Profile</h2>
                <p class="muted">
                  Configure the repository persona, optional research subsystems,
                  and inspect worktree cache hydration for{" "}
                  <code>{props.project}</code>.
                </p>
              </div>
              <Show when={props.profile}>
                {(p) => (
                  <span class="pill model-pill">profile = "{p()}"</span>
                )}
              </Show>
            </div>

            <form class="card opt-form" onSubmit={handleSaveWorkspaceProfile}>
              <div class="wt-status-bar">
                <span class="pill mono-small" title={props.projectRoot}>
                  {props.projectRoot || props.project}
                </span>
                <Show when={props.configPath}>
                  <span class="pill muted mono-small">{props.configPath}</span>
                </Show>
                <For each={props.detectedStacks}>
                  {(st) => <span class="pill ok-pill">{st}</span>}
                </For>
              </div>

              <div class="field-grid">
                <label class="field">
                  <span>Repository Profile</span>
                  <select
                    value={wsProfile()}
                    onChange={(e) => {
                      const next = e.currentTarget.value as WorkspaceProfile;
                      setWsProfile(next);
                      if (wsApplyDefaults()) {
                        setWsKernel(next === "research");
                        setWsArtifacts(next === "research");
                      }
                    }}
                  >
                    <option value="dev">
                      Developer (dev) — @Coder / @Planner / @Reviewer
                    </option>
                    <option value="research">
                      Researcher (research) — @Proposer / @Runner / @Referee
                    </option>
                  </select>
                </label>

                <label class="field checkbox-field">
                  <span>Python COW Kernel</span>
                  <div class="checkbox-row">
                    <input
                      type="checkbox"
                      checked={wsKernel()}
                      disabled={wsApplyDefaults()}
                      onChange={(e) => setWsKernel(e.currentTarget.checked)}
                    />
                    <span class="muted">
                      Show Kernel tab &amp; expose <code>kernel_*</code> MCP
                      tools
                    </span>
                  </div>
                </label>

                <label class="field checkbox-field">
                  <span>Sealed Artifacts CAS</span>
                  <div class="checkbox-row">
                    <input
                      type="checkbox"
                      checked={wsArtifacts()}
                      disabled={wsApplyDefaults()}
                      onChange={(e) => setWsArtifacts(e.currentTarget.checked)}
                    />
                    <span class="muted">
                      Show Artifacts tab &amp; expose <code>artifact_*</code>{" "}
                      MCP tools
                    </span>
                  </div>
                </label>
              </div>

              <label class="checkbox-row">
                <input
                  type="checkbox"
                  checked={wsApplyDefaults()}
                  onChange={(e) => {
                    const checked = e.currentTarget.checked;
                    setWsApplyDefaults(checked);
                    if (checked) {
                      setWsKernel(wsProfile() === "research");
                      setWsArtifacts(wsProfile() === "research");
                    }
                  }}
                />
                <span>
                  Apply starter defaults for <code>{wsProfile()}</code>{" "}
                  (replaces roles, <code>allowed_paths</code>,{" "}
                  <code>ignore_paths</code>, and <code>[worktree]</code>{" "}
                  hydration)
                </span>
              </label>

              <Show when={wsErr()}>
                {(err) => <div class="banner-err">{err()}</div>}
              </Show>
              <Show when={wsOk()}>
                {(ok) => <div class="banner-ok">{ok()}</div>}
              </Show>

              <div class="composer-actions">
                <button
                  type="submit"
                  class="primary"
                  disabled={wsSaving()}
                >
                  {wsSaving() ? "Saving..." : "Save Workspace Profile"}
                </button>
                <Show when={props.onReloadConfig}>
                  <button
                    type="button"
                    disabled={configReloading()}
                    onClick={() => void handleReloadConfig()}
                  >
                    {configReloading()
                      ? "Reloading..."
                      : "Reload Config from Disk"}
                  </button>
                </Show>
              </div>
              <Show when={configReloadErr()}>
                {(err) => <div class="banner-err">{err()}</div>}
              </Show>
              <Show when={configReloadOk()}>
                {(ok) => <div class="banner-ok">{ok()}</div>}
              </Show>
            </form>

            <div class="card opt-section">
              <h3>Worktree Hydration &amp; Context Loading</h3>
              <p class="muted studio-sub">
                Always loads <code>.args0/memory.md</code>,{" "}
                <code>AGENTS.md</code>, and <code>CLAUDE.md</code>{" "}
                (deduplicated) into the cache-stable system prefix regardless of
                profile.
              </p>
              <div class="field-grid">
                <div>
                  <span class="muted">Worktree Env</span>
                  <Show
                    when={
                      Object.keys(props.worktreeConfig?.env ?? {}).length > 0
                    }
                    fallback={<p class="muted">None configured</p>}
                  >
                    <div class="profile-hydration-items">
                      <For
                        each={Object.entries(props.worktreeConfig?.env ?? {})}
                      >
                        {([k, v]) => (
                          <code class="mono-small">
                            {k}={v}
                          </code>
                        )}
                      </For>
                    </div>
                  </Show>
                </div>
                <div>
                  <span class="muted">Symlinked Caches (gitignored)</span>
                  <Show
                    when={(props.worktreeConfig?.symlink_paths ?? []).length > 0}
                    fallback={<p class="muted">None configured</p>}
                  >
                    <div class="profile-hydration-items">
                      <For each={props.worktreeConfig?.symlink_paths ?? []}>
                        {(p) => <code class="mono-small">{p}</code>}
                      </For>
                    </div>
                  </Show>
                </div>
                <div>
                  <span class="muted">Copied Files (gitignored)</span>
                  <Show
                    when={(props.worktreeConfig?.copy_paths ?? []).length > 0}
                    fallback={<p class="muted">None configured</p>}
                  >
                    <div class="profile-hydration-items">
                      <For each={props.worktreeConfig?.copy_paths ?? []}>
                        {(p) => <code class="mono-small">{p}</code>}
                      </For>
                    </div>
                  </Show>
                </div>
              </div>
              <Show when={props.worktreeConfig?.setup_cmd}>
                {(cmd) => (
                  <div>
                    <span class="muted">Setup Command: </span>
                    <code class="mono-small">{cmd()}</code>
                  </div>
                )}
              </Show>
            </div>

            <div class="card opt-section">
              <div class="settings-section-hdr" style={{ "margin-bottom": "0.5rem" }}>
                <div>
                  <h3>Attachments &amp; Storage</h3>
                  <p class="muted studio-sub">
                    Canonical blobs are deduplicated in{" "}
                    <code>attachments/</code> and staged per thread inside{" "}
                    <code>.args0/attachments/</code>. Staged files sweep
                    automatically; orphaned blobs are reclaimed after the grace
                    window.
                  </p>
                </div>
                <button
                  type="button"
                  class="secondary"
                  disabled={attGcRunning()}
                  onClick={() => void handleRunAttachmentGc()}
                >
                  {attGcRunning() ? "Cleaning..." : "Clean Up Now"}
                </button>
              </div>
              <div class="wt-status-bar">
                <span class="pill mono-small">
                  {attStats()
                    ? `${attStats()!.blob_count} blob${attStats()!.blob_count === 1 ? "" : "s"} · ${formatAttachmentBytes(attStats()!.total_bytes)}`
                    : "Loading storage stats..."}
                </span>
              </div>
              <Show when={attGcErr()}>
                {(err) => <div class="banner-err">{err()}</div>}
              </Show>
              <Show when={attGcMsg()}>
                {(msg) => <div class="banner-ok">{msg()}</div>}
              </Show>
            </div>
          </section>
        </Show>

        <Show when={props.section === "roles"}>
          <RoleStudio
            profile={props.profile}
            kernelEnabled={props.kernelEnabled}
            artifactsEnabled={props.artifactsEnabled}
            roles={props.roles}
            defaultRole={props.defaultRole}
            verifyRole={props.verifyRole}
            worktreeScope={props.worktreeScope}
            configPath={props.configPath}
            catalogs={props.catalogs}
            providerQuotas={props.providerQuotas}
            runners={props.runners}
            delegationConfig={props.delegationConfig}
            mcpConfig={props.mcpConfig}
            onSaveRoles={props.onSaveRoles}
            onSaveDelegationConfig={props.onSaveDelegationConfig}
            onProbeAll={props.onProbeAll}
            onProbeProvider={props.onProbeProvider}
            onResetSession={props.onResetSession}
            onManageAgents={() => props.onSelectSection("agents")}
          />
        </Show>

        <Show when={props.section === "agents"}>
          <AgentsPanel
            catalogs={props.catalogs}
            onCatalogUpdated={props.onCatalogUpdated}
          />
        </Show>

        <Show when={props.section === "mcp"}>
          <McpServersPanel />
        </Show>

        <Show when={props.section === "runners"}>
          <RunnersPanel
            runners={props.runners}
            onRefreshRunners={props.onRefreshRunners}
            onOpenKernel={props.onOpenKernel}
          />
        </Show>

        <Show when={props.section === "optimizer"}>
          <OptimizerPanel
            activeConversationId={props.activeConversationId}
            roles={props.roles}
            optimizerTick={props.optimizerTick}
            onCiteId={props.onCiteId}
          />
        </Show>

        <Show when={props.section === "backups"}>
          <VaultPanel
            mode="backups"
            activeConversationId={props.activeConversationId}
            worktrees={props.worktrees}
            backupsTick={props.backupsTick}
            backupStatusEvent={props.backupStatusEvent}
            verifyRole={props.verifyRole}
            onAskReferee={props.onAskReferee}
          />
        </Show>

        <Show when={props.section === "remote"}>
          <RemoteAccess />
        </Show>
      </div>
    </div>
  );
}
