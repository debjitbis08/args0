import { createMemo, createSignal, For, Show } from "solid-js";
import { activeTheme, listThemes, setTheme, type ThemeDefinition } from "../themes";
import type {
  DelegationConfig,
  McpBridgeConfig,
  ProviderCatalog,
  Role,
  RunnerNodeView,
  WorktreeScope,
} from "../types";
import AgentsPanel from "./AgentsPanel";
import BrandLogo from "./BrandLogo";
import OptimizerPanel from "./OptimizerPanel";
import RoleStudio from "./RoleStudio";
import RunnersPanel from "./RunnersPanel";

export type SettingsSection =
  | "appearance"
  | "roles"
  | "agents"
  | "runners"
  | "optimizer";

const SECTIONS: { id: SettingsSection; label: string }[] = [
  { id: "appearance", label: "Appearance & Themes" },
  { id: "roles", label: "Roles & Models" },
  { id: "agents", label: "Agents" },
  { id: "runners", label: "Runner Nodes" },
  { id: "optimizer", label: "Tokens & Optimizer" },
];

export default function SettingsPanel(props: {
  section: SettingsSection;
  onSelectSection: (section: SettingsSection) => void;
  onBack: () => void;
  // RoleStudio props
  roles: Role[];
  defaultRole: string;
  verifyRole: string;
  worktreeScope: WorktreeScope;
  configPath: string;
  catalogs: ProviderCatalog[];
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
}) {
  const [modeFilter, setModeFilter] = createSignal<"all" | "dark" | "light">(
    "all"
  );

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
              <div class="role-top-btns">
                <For each={["all", "dark", "light"] as const}>
                  {(m) => (
                    <button
                      type="button"
                      class={`chip-btn ${
                        modeFilter() === m ? "active-chip" : ""
                      }`}
                      onClick={() => setModeFilter(m)}
                    >
                      {m === "all" ? "All" : m === "dark" ? "Dark" : "Light"}
                    </button>
                  )}
                </For>
              </div>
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

        <Show when={props.section === "roles"}>
          <RoleStudio
            roles={props.roles}
            defaultRole={props.defaultRole}
            verifyRole={props.verifyRole}
            worktreeScope={props.worktreeScope}
            configPath={props.configPath}
            catalogs={props.catalogs}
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
      </div>
    </div>
  );
}
