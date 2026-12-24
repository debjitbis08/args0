import { createEffect, createMemo, createSignal, For, Index, Show } from "solid-js";
import { Lamp } from "../ui";
import {
  formatProvider,
  toAcpProviderValue,
  type AgentConfigOption,
  type AgentModelInfo,
  type CrossFamilyReviewPolicy,
  type DelegationConfig,
  type DelegationPolicy,
  type ExternalDefaultEntry,
  type McpBridgeConfig,
  type McpTransport,
  type ModelTier,
  type ProviderCatalog,
  type ProviderQuota,
  type QuotaRoutingMode,
  type ReviewStrategy,
  type Role,
  type RoleModelBinding,
  type RoleRoutingPolicy,
  type RunnerNodeView,
  type SessionMode,
  type VerdictSchema,
  type WorkspaceProfile,
  type WorktreeScope,
} from "../types";
import {
  bindingDisplayOrder,
  defaultRoleRoutingPolicy,
  exactModelCatalog,
  formatQuotaPoolOption,
  resetBindingForProviderChange,
  seedModelPoolFromRole,
  summarizeBindingQuota,
} from "../utils/roleRouting";

function cloneRole(r: Role): Role {
  return {
    ...r,
    acp_config: r.acp_config ? { ...r.acp_config } : {},
    models: r.models ? r.models.map((b) => ({ ...b })) : undefined,
    routing: r.routing ? { ...r.routing } : undefined,
  };
}

function groupModels(models: AgentModelInfo[]): {
  ungrouped: AgentModelInfo[];
  groups: { label: string; items: AgentModelInfo[] }[];
} {
  const ungrouped: AgentModelInfo[] = [];
  const byGroup = new Map<string, AgentModelInfo[]>();
  for (const m of models) {
    const g = m.group?.trim();
    if (!g) {
      ungrouped.push(m);
    } else {
      const list = byGroup.get(g);
      if (list) list.push(m);
      else byGroup.set(g, [m]);
    }
  }
  const groups = Array.from(byGroup.entries()).map(([label, items]) => ({
    label,
    items,
  }));
  return { ungrouped, groups };
}

function isPrimaryCategoryOpt(
  opt: AgentConfigOption,
  catalog: ProviderCatalog | undefined
): boolean {
  if (!catalog) return false;
  return (
    catalog.model_config_id === opt.id ||
    catalog.mode_config_id === opt.id ||
    catalog.thinking_config_id === opt.id
  );
}

function friendlyModelName(
  cat: ProviderCatalog | undefined,
  modelId: string | null | undefined
): string | null {
  if (!modelId) return null;
  return cat?.models.find((m) => m.model_id === modelId)?.name ?? modelId;
}

function friendlyThinkingName(
  cat: ProviderCatalog | undefined,
  val: string | null | undefined
): string | null {
  if (!val) return null;
  return cat?.thinking_levels.find((t) => t.value === val)?.name ?? val;
}

const GLOBAL_DEFAULT_MODEL_KEYS = new Set([
  "model",
  "defaultmodel",
  "selectedmodel",
  "model.name",
  "model.default",
  "model.id",
]);

const GLOBAL_THINKING_KEYWORDS = [
  "orchestrator",
  "planner",
  "executor",
  "thinking",
  "thought",
  "reasoning",
  "effort",
];

function filterEntriesForModel(
  entries: ExternalDefaultEntry[],
  allModels: AgentModelInfo[],
  effectiveModelId: string | null,
  isOrchestrator: boolean
): {
  modelSpecific: ExternalDefaultEntry[];
  globalRelevant: ExternalDefaultEntry[];
} {
  const sortedModels = [...allModels].sort(
    (a, b) => b.model_id.length - a.model_id.length
  );
  const effLower = effectiveModelId?.toLowerCase() ?? "";
  let selectedVariant: "neon" | "argon" | "carbon" | null = null;
  if (isOrchestrator && effLower) {
    if (effLower.includes("neon")) {
      selectedVariant = "neon";
    } else if (effLower.includes("argon")) {
      selectedVariant = "argon";
    } else if (
      effLower.includes("carbon") ||
      effLower === "gemini-pro-orchestrator"
    ) {
      selectedVariant = "carbon";
    }
  }

  const modelSpecific: ExternalDefaultEntry[] = [];
  const globalRelevant: ExternalDefaultEntry[] = [];

  for (const entry of entries) {
    const labelLower = entry.label.toLowerCase();
    const segments = labelLower.split(".");
    const matchedModel = sortedModels.find((m) => {
      const midLower = m.model_id.toLowerCase();
      return segments.includes(midLower) || labelLower.includes(midLower);
    });

    if (matchedModel) {
      if (matchedModel.model_id === effectiveModelId) {
        const prefixToken = `${matchedModel.model_id.toLowerCase()}.`;
        const idxPos = labelLower.indexOf(prefixToken);
        const remainder =
          idxPos !== -1 ? entry.label.slice(idxPos + prefixToken.length) : "";
        modelSpecific.push({
          label: remainder.trim() ? remainder : entry.label,
          value: entry.value,
        });
      }
      continue;
    }

    if (labelLower.includes("orchestrator")) {
      const tokens = labelLower.split(/[._-]+/);
      const variantToken = tokens.find(
        (t) => t === "neon" || t === "carbon" || t === "argon"
      );
      if (variantToken) {
        if (isOrchestrator && variantToken === selectedVariant) {
          modelSpecific.push(entry);
        }
        continue;
      }
    }

    if (GLOBAL_DEFAULT_MODEL_KEYS.has(labelLower)) {
      continue;
    }

    if (GLOBAL_THINKING_KEYWORDS.some((kw) => labelLower.includes(kw))) {
      globalRelevant.push(entry);
    }
  }

  return { modelSpecific, globalRelevant };
}

function friendlyModeName(
  cat: ProviderCatalog | undefined,
  val: string | null | undefined
): string | null {
  if (!val) return null;
  return cat?.modes.find((m) => m.id === val)?.name ?? val;
}

export default function RoleStudio(props: {
  profile?: WorkspaceProfile | null;
  kernelEnabled?: boolean;
  artifactsEnabled?: boolean;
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
  onManageAgents?: () => void;
}) {
  const [draftRoles, setDraftRoles] = createSignal<Role[]>([]);
  const [draftDefaultRole, setDraftDefaultRole] = createSignal("");
  const [draftVerifyRole, setDraftVerifyRole] = createSignal("");
  const [draftWorktreeScope, setDraftWorktreeScope] =
    createSignal<WorktreeScope>("thread");
  const [dirty, setDirty] = createSignal(false);
  const [saving, setSaving] = createSignal(false);
  const [saveError, setSaveError] = createSignal<string | null>(null);
  const [saveSuccess, setSaveSuccess] = createSignal<string | null>(null);
  const [probingAll, setProbingAll] = createSignal(false);
  const [probingKey, setProbingKey] = createSignal<string | null>(null);
  const [overrideCatalogs, setOverrideCatalogs] = createSignal<
    Record<string, ProviderCatalog>
  >({});
  const [expandedBindings, setExpandedBindings] = createSignal<
    Record<string, boolean>
  >({});
  const bindingExpandKey = (roleIdx: number, bindingIdx: number) =>
    `${roleIdx}:${bindingIdx}`;
  const toggleBindingExpanded = (roleIdx: number, bindingIdx: number) => {
    const key = bindingExpandKey(roleIdx, bindingIdx);
    setExpandedBindings((prev) => ({ ...prev, [key]: !prev[key] }));
  };
  const clearRoleExpandedBindings = (roleIdx: number) => {
    const prefix = `${roleIdx}:`;
    setExpandedBindings((prev) => {
      const next: Record<string, boolean> = {};
      for (const [k, v] of Object.entries(prev)) {
        if (!k.startsWith(prefix)) next[k] = v;
      }
      return next;
    });
  };
  const [draftDelegation, setDraftDelegation] = createSignal<DelegationConfig>({
    policy: "approval-gated",
    max_depth: 3,
    max_chain_runs: 8,
    max_chain_tokens: null,
    detect_cycles: true,
    allow_peer_delegation: false,
  });
  const [draftMcp, setDraftMcp] = createSignal<McpBridgeConfig>({
    enabled: true,
    transport: "stdio",
  });
  const [policyDirty, setPolicyDirty] = createSignal(false);
  const [policySaving, setPolicySaving] = createSignal(false);
  const [policyErr, setPolicyErr] = createSignal<string | null>(null);
  const [policyOk, setPolicyOk] = createSignal<string | null>(null);

  createEffect(() => {
    const incoming = props.roles;
    const def = props.defaultRole;
    const ver = props.verifyRole;
    const scope = props.worktreeScope;
    if (!dirty()) {
      setDraftRoles(incoming.map(cloneRole));
      setDraftDefaultRole(def);
      setDraftVerifyRole(ver);
      setDraftWorktreeScope(scope);
    }
  });

  createEffect(() => {
    if (!policyDirty()) {
      if (props.delegationConfig) {
        setDraftDelegation({ ...props.delegationConfig });
      }
      if (props.mcpConfig) {
        setDraftMcp({ ...props.mcpConfig });
      }
    }
  });

  const handleSavePolicy = async () => {
    setPolicySaving(true);
    setPolicyErr(null);
    setPolicyOk(null);
    try {
      await props.onSaveDelegationConfig(draftDelegation(), draftMcp());
      setPolicyDirty(false);
      setPolicyOk("Saved MCP & Delegation policy to config.toml");
    } catch (err) {
      setPolicyErr(err instanceof Error ? err.message : String(err));
    } finally {
      setPolicySaving(false);
    }
  };

  const catalogByProvider = createMemo(() => {
    const map = new Map<string, ProviderCatalog>();
    for (const c of props.catalogs) {
      map.set(c.provider, c);
    }
    return map;
  });

  const quotaByProvider = createMemo(() => {
    const map = new Map<string, ProviderQuota>();
    for (const q of props.providerQuotas ?? []) {
      map.set(q.provider, q);
    }
    return map;
  });

  const effectiveCatalogFor = (
    providerKey: string,
    modelId: string | null | undefined
  ): ProviderCatalog | undefined => {
    if (modelId) {
      const ov = overrideCatalogs()[`${providerKey}:${modelId}`];
      if (ov) return ov;
    }
    return catalogByProvider().get(providerKey);
  };

  const autoProbedKeys = new Set<string>();

  createEffect(() => {
    const roles = draftRoles();
    const byProv = catalogByProvider();
    const overrides = overrideCatalogs();
    const targets: { provKey: string; modelId: string }[] = [];
    const seenTargets = new Set<string>();
    const pushTarget = (provKey: string, rawModel: string | null | undefined) => {
      const modelId = rawModel?.trim();
      if (!modelId) return;
      const cacheKey = `${provKey}:${modelId}`;
      if (seenTargets.has(cacheKey)) return;
      seenTargets.add(cacheKey);
      targets.push({ provKey, modelId });
    };
    for (const r of roles) {
      pushTarget(formatProvider(r.provider), r.model);
      for (const b of r.models ?? []) {
        pushTarget(formatProvider(b.provider), b.model);
      }
    }

    for (const { provKey, modelId } of targets) {
      const baseCat = byProv.get(provKey);
      if (!baseCat || !baseCat.available || !baseCat.probed || baseCat.error) {
        continue;
      }
      if (modelId === baseCat.current_model_id) continue;
      if (
        baseCat.models.length > 0 &&
        !baseCat.models.some((m) => m.model_id === modelId)
      ) {
        continue;
      }
      const cacheKey = `${provKey}:${modelId}`;
      if (overrides[cacheKey] || autoProbedKeys.has(cacheKey)) continue;

      autoProbedKeys.add(cacheKey);
      const modelConfigId = baseCat.model_config_id ?? "model";
      void props
        .onProbeProvider(provKey, { [modelConfigId]: modelId })
        .then((probed) => {
          if (probed) {
            setOverrideCatalogs((prev) => ({ ...prev, [cacheKey]: probed }));
          }
        })
        .catch(() => {
          autoProbedKeys.delete(cacheKey);
        });
    }
  });

  const providerOptions = createMemo(() => {
    const seen = new Set<string>();
    const list: string[] = [];
    for (const c of props.catalogs) {
      if (!seen.has(c.provider)) {
        seen.add(c.provider);
        list.push(c.provider);
      }
    }
    for (const r of draftRoles()) {
      const p = formatProvider(r.provider);
      if (!seen.has(p)) {
        seen.add(p);
        list.push(p);
      }
    }
    return list;
  });

  const updateRole = (idx: number, patch: Partial<Role>) => {
    setDirty(true);
    setSaveError(null);
    setSaveSuccess(null);
    setDraftRoles((prev) =>
      prev.map((r, i) => (i === idx ? { ...r, ...patch } : r))
    );
  };

  const handleProviderChange = (idx: number, nextProvider: string) => {
    updateRole(idx, {
      provider: toAcpProviderValue(nextProvider),
      model: null,
      thinking_level: null,
      agent_mode: null,
      acp_config: {},
    });
  };

  const reconcileExecutionPatch = (
    thinkingLevel: string | null | undefined,
    agentMode: string | null | undefined,
    cat: ProviderCatalog
  ): { thinking_level?: null; agent_mode?: null } => {
    const patch: { thinking_level?: null; agent_mode?: null } = {};
    if (
      thinkingLevel &&
      (cat.thinking_levels.length === 0 ||
        !cat.thinking_levels.some((t) => t.value === thinkingLevel))
    ) {
      patch.thinking_level = null;
    }
    if (
      agentMode &&
      cat.modes.length > 0 &&
      !cat.modes.some((m) => m.id === agentMode)
    ) {
      patch.agent_mode = null;
    }
    return patch;
  };

  const reconcileRoleForCatalog = (
    idx: number,
    expectedModel: string | null,
    cat: ProviderCatalog
  ) => {
    if (!cat.probed || cat.error) return;
    const cur = draftRoles()[idx];
    if (!cur || (cur.model ?? null) !== expectedModel) return;
    const patch = reconcileExecutionPatch(cur.thinking_level, cur.agent_mode, cat);
    if (Object.keys(patch).length > 0) {
      updateRole(idx, patch);
    }
  };

  const reconcileBindingForCatalog = (
    idx: number,
    bIdx: number,
    expectedProvider: string,
    expectedModel: string | null,
    cat: ProviderCatalog
  ) => {
    if (!cat.probed || cat.error) return;
    const role = draftRoles()[idx];
    const cur = role?.models?.[bIdx];
    if (
      !cur ||
      formatProvider(cur.provider) !== expectedProvider ||
      (cur.model ?? null) !== expectedModel
    ) {
      return;
    }
    const patch = reconcileExecutionPatch(cur.thinking_level, cur.agent_mode, cat);
    if (Object.keys(patch).length > 0) {
      const nextModels = (role.models ?? []).map((item, i) =>
        i === bIdx ? { ...item, ...patch } : item
      );
      updateRole(idx, { models: nextModels });
    }
  };

  const handleModelChange = async (
    idx: number,
    providerKey: string,
    nextModelRaw: string
  ) => {
    const nextModel = nextModelRaw.trim() || null;
    updateRole(idx, { model: nextModel });
    const baseCat = catalogByProvider().get(providerKey);
    if (!nextModel) {
      if (baseCat) reconcileRoleForCatalog(idx, null, baseCat);
      return;
    }
    if (!baseCat?.available) return;
    if (nextModel === baseCat.current_model_id) {
      reconcileRoleForCatalog(idx, nextModel, baseCat);
      return;
    }

    const cacheKey = `${providerKey}:${nextModel}`;
    const cached = overrideCatalogs()[cacheKey];
    if (cached?.probed && !cached.error) {
      reconcileRoleForCatalog(idx, nextModel, cached);
      return;
    }

    const modelConfigId = baseCat.model_config_id ?? "model";
    setProbingKey(cacheKey);
    try {
      const probed = await props.onProbeProvider(providerKey, {
        [modelConfigId]: nextModel,
      });
      if (probed) {
        setOverrideCatalogs((prev) => ({ ...prev, [cacheKey]: probed }));
        reconcileRoleForCatalog(idx, nextModel, probed);
      }
    } finally {
      if (probingKey() === cacheKey) setProbingKey(null);
    }
  };

  const handleBindingModelChange = async (
    idx: number,
    bIdx: number,
    providerKey: string,
    nextModelRaw: string
  ) => {
    const nextModel = nextModelRaw.trim() || null;
    const role = draftRoles()[idx];
    if (!role?.models) return;
    updateRole(idx, {
      models: role.models.map((item, i) =>
        i === bIdx ? { ...item, model: nextModel } : item
      ),
    });
    const baseCat = catalogByProvider().get(providerKey);
    if (!nextModel) {
      if (baseCat) {
        reconcileBindingForCatalog(idx, bIdx, providerKey, null, baseCat);
      }
      return;
    }
    if (!baseCat?.available) return;
    if (nextModel === baseCat.current_model_id) {
      reconcileBindingForCatalog(idx, bIdx, providerKey, nextModel, baseCat);
      return;
    }

    const cacheKey = `${providerKey}:${nextModel}`;
    const cached = overrideCatalogs()[cacheKey];
    if (cached?.probed && !cached.error) {
      reconcileBindingForCatalog(idx, bIdx, providerKey, nextModel, cached);
      return;
    }

    const modelConfigId = baseCat.model_config_id ?? "model";
    setProbingKey(cacheKey);
    try {
      const probed = await props.onProbeProvider(providerKey, {
        [modelConfigId]: nextModel,
      });
      if (probed) {
        setOverrideCatalogs((prev) => ({ ...prev, [cacheKey]: probed }));
        reconcileBindingForCatalog(idx, bIdx, providerKey, nextModel, probed);
      }
    } finally {
      if (probingKey() === cacheKey) setProbingKey(null);
    }
  };

  const updateExtraConfig = (
    idx: number,
    configId: string,
    val: unknown | undefined
  ) => {
    const role = draftRoles()[idx];
    if (!role) return;
    const next = { ...(role.acp_config ?? {}) };
    if (val === undefined) {
      delete next[configId];
    } else {
      next[configId] = val;
    }
    updateRole(idx, { acp_config: next });
  };

  const addRole = () => {
    const existing = new Set(draftRoles().map((r) => r.name.toLowerCase()));
    let n = draftRoles().length + 1;
    let name = `Agent${n}`;
    while (existing.has(name.toLowerCase())) {
      n += 1;
      name = `Agent${n}`;
    }
    const defaultProv =
      props.catalogs.find((c) => c.available)?.provider ?? "agy";
    setDirty(true);
    setSaveError(null);
    setSaveSuccess(null);
    setDraftRoles((prev) => [
      ...prev,
      {
        name,
        provider: toAcpProviderValue(defaultProv),
        model: null,
        thinking_level: null,
        agent_mode: null,
        acp_config: {},
        role_class: "worker",
        default_mode: "continue",
        git_policy: "review-gated",
        worktree_scope: null,
        default_lease: null,
        kernel_access: Boolean(props.kernelEnabled ?? (props.profile !== "dev")),
        want_verdict: false,
        verdict_schema: null,
        can_record: true,
        can_search_records: true,
        can_delegate: false,
        auto_approve_permissions: null,
        runner_node: null,
        standing_discipline: "",
      },
    ]);
  };

  const deleteRole = (idx: number) => {
    if (draftRoles().length <= 1) return;
    const removed = draftRoles()[idx];
    const next = draftRoles().filter((_, i) => i !== idx);
    setDirty(true);
    setSaveError(null);
    setSaveSuccess(null);
    setDraftRoles(next);
    if (
      removed &&
      draftDefaultRole().toLowerCase() === removed.name.toLowerCase()
    ) {
      setDraftDefaultRole(next[0]?.name ?? "");
    }
    if (
      removed &&
      draftVerifyRole().toLowerCase() === removed.name.toLowerCase()
    ) {
      const fallback =
        next.find((r) => r.role_class === "reviewer") ??
        next.find((r) => r.want_verdict) ??
        next[0];
      setDraftVerifyRole(fallback?.name ?? "");
    }
  };

  const discardChanges = () => {
    setDraftRoles(props.roles.map(cloneRole));
    setDraftDefaultRole(props.defaultRole);
    setDraftVerifyRole(props.verifyRole);
    setDraftWorktreeScope(props.worktreeScope);
    setDirty(false);
    setSaveError(null);
    setSaveSuccess(null);
  };

  const handleSave = async () => {
    setSaving(true);
    setSaveError(null);
    setSaveSuccess(null);
    try {
      const sanitized = draftRoles().map((r) => {
        if (r.models && r.models.length > 0) {
          const nextModels = r.models.map((b) => {
            const bProv = formatProvider(b.provider);
            const bCat = exactModelCatalog(
              catalogByProvider().get(bProv),
              overrideCatalogs(),
              bProv,
              b.model
            );
            if (
              bCat?.probed &&
              !bCat.error &&
              bCat.thinking_levels.length === 0 &&
              b.thinking_level
            ) {
              return { ...b, thinking_level: null };
            }
            return b;
          });
          return { ...r, models: nextModels };
        }
        const cat = effectiveCatalogFor(formatProvider(r.provider), r.model);
        if (
          cat?.probed &&
          !cat.error &&
          cat.thinking_levels.length === 0 &&
          r.thinking_level
        ) {
          return { ...r, thinking_level: null };
        }
        return r;
      });
      await props.onSaveRoles(
        sanitized,
        draftDefaultRole(),
        draftVerifyRole(),
        draftWorktreeScope()
      );
      setDraftRoles(sanitized);
      setDirty(false);
      setSaveSuccess("Saved to config.toml and applied live");
    } catch (err) {
      setSaveError(err instanceof Error ? err.message : String(err));
    } finally {
      setSaving(false);
    }
  };

  const triggerProbeAll = async () => {
    setProbingAll(true);
    autoProbedKeys.clear();
    setOverrideCatalogs({});
    try {
      await props.onProbeAll();
    } finally {
      setProbingAll(false);
    }
  };

  const triggerProbeOne = async (provider: string) => {
    setProbingKey(provider);
    const prefix = `${provider}:`;
    for (const key of Array.from(autoProbedKeys)) {
      if (key.startsWith(prefix)) autoProbedKeys.delete(key);
    }
    setOverrideCatalogs((prev) => {
      const next: Record<string, ProviderCatalog> = {};
      for (const [k, v] of Object.entries(prev)) {
        if (!k.startsWith(prefix)) next[k] = v;
      }
      return next;
    });
    try {
      await props.onProbeProvider(provider);
    } finally {
      if (probingKey() === provider) setProbingKey(null);
    }
  };

  return (
    <section class="panel role-studio">
      <div class="studio-section">
        <div class="review-topbar">
          <div>
            <h3>External ACP Agents</h3>
            <p class="muted studio-sub">
              Live models, modes, and thinking levels probed directly from your
              installed ACP harnesses.
            </p>
          </div>
          <div class="studio-actions">
            <Show when={props.onManageAgents}>
              <button
                type="button"
                class="secondary"
                onClick={() => props.onManageAgents?.()}
              >
                Manage Agents →
              </button>
            </Show>
            <button
              type="button"
              class="secondary"
              disabled={probingAll()}
              onClick={() => void triggerProbeAll()}
            >
              {probingAll() ? "Probing..." : "Probe All"}
            </button>
          </div>
        </div>

        <div class="catalog-grid">
          <For each={props.catalogs}>
            {(cat) => {
              const statusLabel = () => {
                if (cat.probing || probingKey() === cat.provider)
                  return "probing";
                if (!cat.available) return "missing";
                if (cat.error) return "error";
                if (cat.probed) return "ready";
                return "unprobed";
              };
              return (
                <article class="card catalog-card">
                  <div class="card-meta role-card-hdr">
                    <div class="run-hdr-left">
                      <Lamp
                        color={
                          statusLabel() === "ready"
                            ? "green"
                            : statusLabel() === "probing"
                              ? "blue"
                              : "amber"
                        }
                        on={
                          statusLabel() === "ready" ||
                          statusLabel() === "probing"
                        }
                        blink={statusLabel() === "probing"}
                      />
                      <strong>{cat.provider}</strong>
                      <span class="pill muted">{cat.program}</span>
                      <Show when={cat.agent_name}>
                        <span class="pill">
                          {cat.agent_name}
                          {cat.agent_version ? ` ${cat.agent_version}` : ""}
                        </span>
                      </Show>
                    </div>
                    <button
                      type="button"
                      class="secondary compact-btn"
                      disabled={!cat.available || probingKey() === cat.provider}
                      onClick={() => void triggerProbeOne(cat.provider)}
                    >
                      {probingKey() === cat.provider ? "Probing..." : "Probe"}
                    </button>
                  </div>

                  <div class="catalog-stats">
                    <span class="pill muted">{cat.models.length} models</span>
                    <span class="pill muted">
                      {cat.thinking_levels.length} thinking levels
                    </span>
                    <span class="pill muted">{cat.modes.length} modes</span>
                    <Show when={cat.current_model_id}>
                      {(m) => <span class="pill">default: {m()}</span>}
                    </Show>
                  </div>

                  <Show when={cat.error}>
                    {(err) => <div class="catalog-err">{err()}</div>}
                  </Show>
                </article>
              );
            }}
          </For>
        </div>
      </div>

      <div class="studio-section">
        <div class="review-topbar studio-roles-hdr">
          <div>
            <h3>Configured Roles</h3>
            <Show when={props.configPath}>
              <p class="muted studio-sub mono-small">{props.configPath}</p>
            </Show>
          </div>
          <div class="studio-actions">
            <button type="button" class="secondary" onClick={addRole}>
              + Add Role
            </button>
            <Show when={dirty()}>
              <button type="button" class="secondary" onClick={discardChanges}>
                Discard
              </button>
            </Show>
            <button
              type="button"
              class="primary"
              disabled={!dirty() || saving()}
              onClick={() => void handleSave()}
            >
              {saving() ? "Saving..." : dirty() ? "Save Changes" : "Saved"}
            </button>
          </div>
        </div>

        <Show when={saveError()}>
          {(err) => <div class="banner-err">{err()}</div>}
        </Show>
        <Show when={saveSuccess()}>
          {(ok) => <div class="banner-ok">{ok()}</div>}
        </Show>

        <div class="card policy-card" style={{ "margin-bottom": "12px" }}>
          <div class="field-grid">
            <label class="field">
              <span>Project Worktree Scope</span>
              <select
                value={draftWorktreeScope()}
                onChange={(e) => {
                  setDirty(true);
                  setSaveError(null);
                  setSaveSuccess(null);
                  setDraftWorktreeScope(e.currentTarget.value as WorktreeScope);
                }}
              >
                <option value="thread">
                  Shared per thread (Recommended — @Proposer &amp; @Runner edit same worktree)
                </option>
                <option value="role">
                  Isolated per role (each role gets its own worktree)
                </option>
              </select>
              <span class="field-hint">
                Shared per thread lets @Proposer and @Runner collaborate in{" "}
                <code>thread-&lt;id&gt;</code> while keeping separate sessions and per-turn diffs.
              </span>
            </label>

            <label class="field">
              <span>Verify / Review Role</span>
              <select
                value={draftVerifyRole()}
                onChange={(e) => {
                  setDirty(true);
                  setSaveError(null);
                  setSaveSuccess(null);
                  setDraftVerifyRole(e.currentTarget.value);
                }}
              >
                <For each={draftRoles()}>
                  {(r) => (
                    // `selected` per option: draftRoles is re-cloned on every props update, which re-creates
                    // these options and makes the browser fall back to the first one despite `value` on <select>.
                    <option
                      value={r.name}
                      selected={r.name.toLowerCase() === draftVerifyRole().toLowerCase()}
                    >
                      @{r.name}
                      {r.role_class === "reviewer" ? " (reviewer)" : ""}
                    </option>
                  )}
                </For>
              </select>
              <span class="field-hint">
                Targeted by quick <code>Verify (@Role)</code> buttons across the
                Stream, Review Console, Kernel, Vault, and Files views.
              </span>
            </label>
          </div>
        </div>

        <div class="role-cards-grid">
          <Index each={draftRoles()}>
            {(role, idx) => {
              const provKey = () => formatProvider(role().provider);
              const hasModelPool = () => (role().models?.length ?? 0) > 0;
              const baseCat = () => catalogByProvider().get(provKey());
              const effCat = () => effectiveCatalogFor(provKey(), role().model);
              const grouped = () => groupModels(baseCat()?.models ?? []);
              const hasConfiguredModelInList = () =>
                Boolean(
                  role().model &&
                    (baseCat()?.models ?? []).some(
                      (m) => m.model_id === role().model
                    )
                );
              const thinkingLevels = () => effCat()?.thinking_levels ?? [];
              const hasThinkingInList = () =>
                Boolean(
                  role().thinking_level &&
                    thinkingLevels().some(
                      (t) => t.value === role().thinking_level
                    )
                );
              const modes = () => effCat()?.modes ?? [];
              const hasModeInList = () =>
                Boolean(
                  role().agent_mode &&
                    modes().some((m) => m.id === role().agent_mode)
                );
              const extraOpts = () =>
                (effCat()?.config_options ?? []).filter(
                  (o) => !isPrimaryCategoryOpt(o, effCat())
                );
              const selectedModelDesc = () =>
                (baseCat()?.models ?? []).find(
                  (m) =>
                    m.model_id ===
                    (role().model || baseCat()?.current_model_id || "")
                )?.description;
              const selectedModeDesc = () =>
                modes().find(
                  (m) =>
                    m.id ===
                    (role().agent_mode || effCat()?.current_mode_id || "")
                )?.description;
              const extDefaults = () =>
                effCat()?.external_defaults ?? baseCat()?.external_defaults;
              const effectiveModelId = () =>
                role().model || effCat()?.current_model_id || baseCat()?.current_model_id || null;
              const effectiveModelLabel = () =>
                friendlyModelName(baseCat(), effectiveModelId());
              const effectiveThinkingLabel = () => {
                if (
                  effCat()?.probed &&
                  !effCat()?.error &&
                  thinkingLevels().length === 0
                ) {
                  return null;
                }
                return friendlyThinkingName(
                  effCat(),
                  role().thinking_level || effCat()?.current_thinking_level || null
                );
              };
              const effectiveModeLabel = () =>
                friendlyModeName(
                  effCat(),
                  role().agent_mode || effCat()?.current_mode_id || null
                );
              const isOrchestratorModel = () =>
                (effectiveModelId() ?? "").toLowerCase().includes("orchestrator");
              const showDefaultsNote = () => {
                const ed = extDefaults();
                if (!ed) return false;
                return (
                  isOrchestratorModel() ||
                  (Boolean(effCat()?.probed) &&
                    !effCat()?.error &&
                    thinkingLevels().length === 0)
                );
              };
              const filteredExt = () =>
                filterEntriesForModel(
                  extDefaults()?.entries ?? [],
                  baseCat()?.models ?? [],
                  effectiveModelId(),
                  isOrchestratorModel()
                );
              const isDefault = () =>
                draftDefaultRole().toLowerCase() === role().name.toLowerCase();
              const isVerify = () =>
                draftVerifyRole().toLowerCase() === role().name.toLowerCase();

              return (
                <article class="card role-editor-card">
                  <div class="role-editor-top">
                    <div class="role-name-row">
                      <span class="role-at">@</span>
                      <input
                        type="text"
                        class="role-name-input"
                        value={role().name}
                        onInput={(e) => {
                          const prevName = role().name;
                          const nextName = e.currentTarget.value;
                          updateRole(idx, { name: nextName });
                          if (
                            draftDefaultRole().toLowerCase() ===
                            prevName.toLowerCase()
                          ) {
                            setDraftDefaultRole(nextName);
                          }
                          if (
                            draftVerifyRole().toLowerCase() ===
                            prevName.toLowerCase()
                          ) {
                            setDraftVerifyRole(nextName);
                          }
                        }}
                      />
                      <button
                        type="button"
                        class={`chip-btn ${isDefault() ? "active-chip" : ""}`}
                        onClick={() => {
                          setDirty(true);
                          setDraftDefaultRole(role().name);
                        }}
                      >
                        {isDefault() ? "Default Role" : "Set Default"}
                      </button>
                      <button
                        type="button"
                        class={`chip-btn ${isVerify() ? "active-chip" : ""}`}
                        onClick={() => {
                          setDirty(true);
                          setDraftVerifyRole(role().name);
                        }}
                      >
                        {isVerify() ? "Verify Role" : "Set Verify"}
                      </button>
                    </div>
                    <div class="role-top-btns">
                      <Show when={role().default_mode === "continue"}>
                        <button
                          type="button"
                          class="secondary compact-btn"
                          onClick={() => props.onResetSession(role().name)}
                        >
                          Reset Session
                        </button>
                      </Show>
                      <Show when={draftRoles().length > 1}>
                        <button
                          type="button"
                          class="danger-btn"
                          onClick={() => deleteRole(idx)}
                        >
                          Delete
                        </button>
                      </Show>
                    </div>
                  </div>

                  <Show
                    when={
                      !hasModelPool() &&
                      (effectiveModelLabel() ||
                        effectiveThinkingLabel() ||
                        effectiveModeLabel())
                    }
                  >
                    <div class="effective-bar">
                      <span class="effective-label">Active on dispatch:</span>
                      <Show when={effectiveModelLabel()}>
                        {(m) => (
                          <span class="pill model-pill">
                            Model: {m()}
                            <Show when={!role().model}> (default)</Show>
                          </span>
                        )}
                      </Show>
                      <Show when={effectiveThinkingLabel()}>
                        {(t) => (
                          <span class="pill thinking-pill">
                            Thinking: {t()}
                            <Show when={!role().thinking_level}> (default)</Show>
                          </span>
                        )}
                      </Show>
                      <Show when={effectiveModeLabel()}>
                        {(am) => (
                          <span class="pill muted">
                            Mode: {am()}
                            <Show when={!role().agent_mode}> (default)</Show>
                          </span>
                        )}
                      </Show>
                    </div>
                  </Show>

                  <div class="field-grid">
                    <Show when={!hasModelPool()}>
                      <label class="field">
                        <span>External Agent</span>
                      <select
                        value={provKey()}
                        onChange={(e) =>
                          handleProviderChange(idx, e.currentTarget.value)
                        }
                      >
                        <For each={providerOptions()}>
                          {(p) => <option value={p}>{p}</option>}
                        </For>
                      </select>
                    </label>

                    <label class="field">
                      <span>
                        Model / Mode
                        <Show
                          when={
                            probingKey() === `${provKey()}:${role().model ?? ""}`
                          }
                        >
                          {" "}
                          (refreshing options...)
                        </Show>
                      </span>
                      <select
                        value={role().model ?? ""}
                        onChange={(e) =>
                          void handleModelChange(
                            idx,
                            provKey(),
                            e.currentTarget.value
                          )
                        }
                      >
                        <option value="">
                          Agent Default
                          {baseCat()?.current_model_id
                            ? ` — ${friendlyModelName(baseCat(), baseCat()?.current_model_id)}`
                            : ""}
                        </option>
                        <For each={grouped().ungrouped}>
                          {(m) => (
                            <option value={m.model_id}>{m.name}</option>
                          )}
                        </For>
                        <For each={grouped().groups}>
                          {(g) => (
                            <optgroup label={g.label}>
                              <For each={g.items}>
                                {(m) => (
                                  <option value={m.model_id}>{m.name}</option>
                                )}
                              </For>
                            </optgroup>
                          )}
                        </For>
                        <Show when={role().model && !hasConfiguredModelInList()}>
                          <option value={role().model ?? ""}>
                            {role().model} (configured)
                          </option>
                        </Show>
                      </select>
                      <Show when={(baseCat()?.models.length ?? 0) === 0}>
                        <input
                          type="text"
                          placeholder="Custom model ID (optional, agent unprobed)"
                          value={role().model ?? ""}
                          onInput={(e) =>
                            updateRole(idx, {
                              model: e.currentTarget.value.trim() || null,
                            })
                          }
                        />
                      </Show>
                      <Show when={selectedModelDesc()}>
                        {(d) => <span class="field-hint">{d()}</span>}
                      </Show>
                    </label>

                    <label class="field">
                      <span>Thinking Level</span>
                      <Show
                        when={thinkingLevels().length > 0}
                        fallback={
                          <Show
                            when={effCat()?.probed && !effCat()?.error}
                            fallback={
                              <input
                                type="text"
                                placeholder={
                                  effCat()?.current_thinking_level
                                    ? `Default (${effCat()?.current_thinking_level})`
                                    : "Agent Default (e.g. low, medium, high)"
                                }
                                value={role().thinking_level ?? ""}
                                onInput={(e) =>
                                  updateRole(idx, {
                                    thinking_level:
                                      e.currentTarget.value.trim() || null,
                                  })
                                }
                              />
                            }
                          >
                            <div class="field-static-row">
                              <span class="muted">
                                {isOrchestratorModel()
                                  ? "Managed in Antigravity CLI (not via ACP)"
                                  : "Not configurable via ACP for this model"}
                              </span>
                            </div>
                            <Show when={role().thinking_level}>
                              <span class="field-hint">
                                Saved value <code>{role().thinking_level}</code>{" "}
                                is ignored by this model.{" "}
                                <button
                                  type="button"
                                  class="link-btn"
                                  onClick={() =>
                                    updateRole(idx, { thinking_level: null })
                                  }
                                >
                                  Remove unused setting
                                </button>
                              </span>
                            </Show>
                          </Show>
                        }
                      >
                        <select
                          value={role().thinking_level ?? ""}
                          onChange={(e) =>
                            updateRole(idx, {
                              thinking_level:
                                e.currentTarget.value.trim() || null,
                            })
                          }
                        >
                          <option value="">
                            Agent Default
                            {effCat()?.current_thinking_level
                              ? ` — ${friendlyThinkingName(effCat(), effCat()?.current_thinking_level)}`
                              : ""}
                          </option>
                          <For each={thinkingLevels()}>
                            {(t) => <option value={t.value}>{t.name}</option>}
                          </For>
                          <Show
                            when={
                              role().thinking_level && !hasThinkingInList()
                            }
                          >
                            <option value={role().thinking_level ?? ""}>
                              {role().thinking_level} (configured)
                            </option>
                          </Show>
                        </select>
                      </Show>
                    </label>

                    <Show when={modes().length > 0 || role().agent_mode}>
                      <label class="field">
                        <span>Agent Mode</span>
                        <Show
                          when={modes().length > 0}
                          fallback={
                            <input
                              type="text"
                              placeholder="Agent Default"
                              value={role().agent_mode ?? ""}
                              onInput={(e) =>
                                updateRole(idx, {
                                  agent_mode:
                                    e.currentTarget.value.trim() || null,
                                })
                              }
                            />
                          }
                        >
                          <select
                            value={role().agent_mode ?? ""}
                            onChange={(e) =>
                              updateRole(idx, {
                                agent_mode:
                                  e.currentTarget.value.trim() || null,
                              })
                            }
                          >
                            <option value="">
                              Agent Default
                              {effCat()?.current_mode_id
                                ? ` — ${friendlyModeName(effCat(), effCat()?.current_mode_id)}`
                                : ""}
                            </option>
                            <For each={modes()}>
                              {(m) => <option value={m.id}>{m.name}</option>}
                            </For>
                            <Show when={role().agent_mode && !hasModeInList()}>
                              <option value={role().agent_mode ?? ""}>
                                {role().agent_mode} (configured)
                              </option>
                            </Show>
                          </select>
                        </Show>
                        <Show when={selectedModeDesc()}>
                          {(d) => <span class="field-hint">{d()}</span>}
                        </Show>
                      </label>
                    </Show>
                    </Show>

                    <label class="field">
                      <span>Role Class</span>
                      <select
                        value={role().role_class}
                        onChange={(e) =>
                          updateRole(idx, {
                            role_class: e.currentTarget.value,
                          })
                        }
                      >
                        <option value="worker">worker</option>
                        <option value="reviewer">reviewer (cold-isolated)</option>
                      </select>
                    </label>

                    <label class="field">
                      <span>Thread Session</span>
                      <select
                        value={role().default_mode}
                        onChange={(e) =>
                          updateRole(idx, {
                            default_mode: e.currentTarget.value as SessionMode,
                          })
                        }
                      >
                        <option value="continue">continue (persistent)</option>
                        <option value="fresh">fresh (cold per turn)</option>
                      </select>
                    </label>

                    <label class="field">
                      <span>Git Policy</span>
                      <select
                        value={role().git_policy}
                        onChange={(e) =>
                          updateRole(idx, {
                            git_policy: e.currentTarget.value,
                          })
                        }
                      >
                        <option value="review-gated">
                          review-gated (edit worktree, human merges)
                        </option>
                        <option value="branch-auto">
                          branch-auto (commit args0/* branch, human merges)
                        </option>
                        <option value="workspace-repo">
                          workspace-repo (separate scratch repo)
                        </option>
                        <option value="scratch">
                          scratch (ephemeral snapshot for cold review)
                        </option>
                      </select>
                    </label>

                    <label class="field">
                      <span>Worktree Scope</span>
                      <select
                        disabled={
                          role().git_policy === "scratch" ||
                          role().git_policy === "workspace-repo"
                        }
                        value={role().worktree_scope ?? ""}
                        onChange={(e) => {
                          const v = e.currentTarget.value;
                          updateRole(idx, {
                            worktree_scope:
                              v === "thread" || v === "role" ? v : null,
                          });
                        }}
                      >
                        <option value="">
                          Inherit project default ({draftWorktreeScope()})
                        </option>
                        <option value="thread">Shared per thread</option>
                        <option value="role">Isolated per role</option>
                      </select>
                      <Show
                        when={
                          role().git_policy === "scratch" ||
                          role().git_policy === "workspace-repo"
                        }
                      >
                        <span class="field-hint">
                          Not used by {role().git_policy} policy
                        </span>
                      </Show>
                    </label>

                    <label class="field">
                      <span>Shared Worktree Lease</span>
                      <select
                        disabled={
                          role().git_policy === "scratch" ||
                          role().git_policy === "workspace-repo"
                        }
                        value={
                          role().default_lease === "read-only"
                            ? "read-only"
                            : "auto"
                        }
                        onChange={(e) => {
                          const v = e.currentTarget.value;
                          updateRole(idx, {
                            default_lease: v === "read-only" ? "read-only" : null,
                          });
                        }}
                      >
                        <option value="auto">
                          Auto (read-only on /plan, writer otherwise)
                        </option>
                        <option value="read-only">
                          Read-only by default (concurrent with writers)
                        </option>
                      </select>
                    </label>

                    <label class="field">
                      <span>Runner Node</span>
                      <select
                        value={role().runner_node ?? ""}
                        onChange={(e) =>
                          updateRole(idx, {
                            runner_node: e.currentTarget.value.trim() || null,
                          })
                        }
                      >
                        <option value="">local (Hub)</option>
                        <For each={props.runners.filter((rn) => !rn.is_local)}>
                          {(rn) => (
                            <option value={rn.id}>
                              {rn.id} — {rn.name}
                            </option>
                          )}
                        </For>
                        <Show
                          when={
                            role().runner_node &&
                            !props.runners.some(
                              (rn) => rn.id === role().runner_node
                            )
                          }
                        >
                          <option value={role().runner_node ?? ""}>
                            {role().runner_node} (unconfigured)
                          </option>
                        </Show>
                      </select>
                    </label>

                    <label class="field">
                      <span>Tool Permissions</span>
                      <select
                        value={
                          role().auto_approve_permissions === true
                            ? "true"
                            : role().auto_approve_permissions === false
                              ? "false"
                              : "inherit"
                        }
                        onChange={(e) => {
                          const v = e.currentTarget.value;
                          updateRole(idx, {
                            auto_approve_permissions:
                              v === "true" ? true : v === "false" ? false : null,
                          });
                        }}
                      >
                        <option value="inherit">Inherit global default</option>
                        <option value="false">Prompt in UI</option>
                        <option value="true">Auto-approve</option>
                      </select>
                    </label>

                    <label class="field checkbox-field">
                      <span>Structured Verdict</span>
                      <div class="checkbox-row">
                        <input
                          type="checkbox"
                          checked={role().want_verdict}
                          onChange={(e) =>
                            updateRole(idx, {
                              want_verdict: e.currentTarget.checked,
                            })
                          }
                        />
                        <span class="muted">
                          Require{" "}
                          {props.profile === "dev" ? "review" : "referee"}{" "}
                          verdict
                        </span>
                      </div>
                    </label>

                    <Show when={role().role_class === "reviewer"}>
                      <label class="field">
                        <span>Review Strategy</span>
                        <select
                          value={role().review_strategy ?? ""}
                          title="Changes only the optional hint card; the live diff and checks stay identical"
                          onChange={(e) => {
                            const v = e.currentTarget.value;
                            updateRole(idx, {
                              review_strategy: v === "" ? null : (v as ReviewStrategy),
                            });
                          }}
                        >
                          <option value="">Automatic (group allocation when enabled)</option>
                          <option value="current">Current — diff-ranked entry points</option>
                          <option value="correctness">Correctness — contracts, errors, removals</option>
                          <option value="impact">Impact — consumers of changed identifiers</option>
                          <option value="independent">Independent — no suggested locations</option>
                        </select>
                      </label>
                    </Show>

                    <Show when={role().want_verdict}>
                      <label class="field">
                        <span>Verdict Schema</span>
                        <select
                          value={role().verdict_schema ?? ""}
                          onChange={(e) => {
                            const v = e.currentTarget.value;
                            updateRole(idx, {
                              verdict_schema:
                                v === "code-review" || v === "research"
                                  ? (v as VerdictSchema)
                                  : null,
                            });
                          }}
                        >
                          <option value="">
                            Auto (
                            {props.profile === "dev"
                              ? "Code Review"
                              : "Research"}
                            )
                          </option>
                          <option value="code-review">Code Review</option>
                          <option value="research">Research (Null Test)</option>
                        </select>
                      </label>
                    </Show>

                    <Show when={!hasModelPool()}>
                      <For each={extraOpts()}>
                      {(opt) => {
                        const rawVal = () => role().acp_config?.[opt.id];
                        return (
                          <label class="field">
                            <span>{opt.name}</span>
                            <Show
                              when={opt.option_type === "boolean"}
                              fallback={
                                <Show
                                  when={opt.options.length > 0}
                                  fallback={
                                    <input
                                      type="text"
                                      placeholder={`Default (${String(
                                        opt.current_value ?? ""
                                      )})`}
                                      value={
                                        rawVal() !== undefined
                                          ? String(rawVal())
                                          : ""
                                      }
                                      onInput={(e) => {
                                        const v = e.currentTarget.value.trim();
                                        updateExtraConfig(
                                          idx,
                                          opt.id,
                                          v || undefined
                                        );
                                      }}
                                    />
                                  }
                                >
                                  <select
                                    value={
                                      rawVal() !== undefined
                                        ? String(rawVal())
                                        : ""
                                    }
                                    onChange={(e) => {
                                      const v = e.currentTarget.value;
                                      updateExtraConfig(
                                        idx,
                                        opt.id,
                                        v ? v : undefined
                                      );
                                    }}
                                  >
                                    <option value="">
                                      Agent Default ({String(opt.current_value)}
                                      )
                                    </option>
                                    <For each={opt.options}>
                                      {(ch) => (
                                        <option value={ch.value}>
                                          {ch.name}
                                        </option>
                                      )}
                                    </For>
                                  </select>
                                </Show>
                              }
                            >
                              <select
                                value={
                                  rawVal() === true
                                    ? "true"
                                    : rawVal() === false
                                      ? "false"
                                      : ""
                                }
                                onChange={(e) => {
                                  const v = e.currentTarget.value;
                                  updateExtraConfig(
                                    idx,
                                    opt.id,
                                    v === "true"
                                      ? true
                                      : v === "false"
                                        ? false
                                        : undefined
                                  );
                                }}
                              >
                                <option value="">
                                  Agent Default ({String(opt.current_value)})
                                </option>
                                <option value="true">Enabled</option>
                                <option value="false">Disabled</option>
                              </select>
                            </Show>
                          </label>
                        );
                      }}
                    </For>
                    </Show>
                  </div>

                  <Show when={!hasModelPool() && showDefaultsNote() && extDefaults()}>
                    {(ed) => (
                      <div class="defaults-note">
                        <div class="defaults-note-hdr">
                          <strong>
                            {isOrchestratorModel()
                              ? "Orchestrator Thinking Levels"
                              : "External CLI Settings"}
                          </strong>
                          <Show when={ed().settings_path}>
                            {(sp) => (
                              <span class="pill muted mono-small">{sp()}</span>
                            )}
                          </Show>
                        </div>
                        <Show when={isOrchestratorModel()}>
                          <p class="field-hint">
                            All Orchestrator models pair a planner and executor
                            model. ACP doesn't expose per-model thinking
                            controls, so Antigravity reads your CLI settings and
                            uses built-in defaults for anything not customized.
                          </p>
                        </Show>
                        <Show when={filteredExt().modelSpecific.length > 0}>
                          <p class="field-hint">
                            Custom overrides in <code>settings.json</code> for{" "}
                            {effectiveModelLabel()}:
                          </p>
                          <div class="kv-pills">
                            <For each={filteredExt().modelSpecific}>
                              {(entry) => (
                                <span class="kv-pill">
                                  <span class="muted">{entry.label}=</span>
                                  <span>{entry.value}</span>
                                </span>
                              )}
                            </For>
                          </div>
                        </Show>
                        <Show when={filteredExt().globalRelevant.length > 0}>
                          <p class="field-hint">
                            Global thinking overrides in{" "}
                            <code>settings.json</code>:
                          </p>
                          <div class="kv-pills">
                            <For each={filteredExt().globalRelevant}>
                              {(entry) => (
                                <span class="kv-pill">
                                  <span class="muted">{entry.label}=</span>
                                  <span>{entry.value}</span>
                                </span>
                              )}
                            </For>
                          </div>
                        </Show>
                        <Show
                          when={
                            filteredExt().modelSpecific.length === 0 &&
                            filteredExt().globalRelevant.length === 0
                          }
                        >
                          <p class="field-hint">
                            Using built-in agent defaults for{" "}
                            <strong>
                              {effectiveModelLabel() ?? "this model"}
                            </strong>{" "}
                            — no custom overrides saved in{" "}
                            <code>settings.json</code> (built-in values aren't
                            reported over ACP).
                          </p>
                        </Show>
                        <p class="field-hint">
                          <strong>How to change:</strong> {ed().how_to_change}
                        </p>
                      </div>
                    )}
                  </Show>

                  <div class="role-caps-box">
                    <div class="role-caps-hdr">
                      <strong>Workbench &amp; MCP Capabilities</strong>
                      <span class="muted">
                        Strictly gates tools exposed to @{role().name}
                      </span>
                    </div>
                    <div class="role-caps-grid">
                      <label class="checkbox-inline">
                        <input
                          type="checkbox"
                          checked={role().kernel_access}
                          onChange={(e) =>
                            updateRole(idx, {
                              kernel_access: e.currentTarget.checked,
                            })
                          }
                        />
                        <span>
                          Python COW Kernel
                          <Show when={props.kernelEnabled === false}>
                            <span class="muted"> (disabled in Workspace)</span>
                          </Show>
                        </span>
                      </label>
                      <label class="checkbox-inline">
                        <input
                          type="checkbox"
                          checked={Boolean(role().can_search_records)}
                          onChange={(e) =>
                            updateRole(idx, {
                              can_search_records: e.currentTarget.checked,
                            })
                          }
                        />
                        <span>Ledger Search (FTS5)</span>
                      </label>
                      <label class="checkbox-inline">
                        <input
                          type="checkbox"
                          checked={Boolean(role().can_record)}
                          onChange={(e) =>
                            updateRole(idx, {
                              can_record: e.currentTarget.checked,
                            })
                          }
                        />
                        <span>Ledger Write / Auto-Record</span>
                      </label>
                      <label class="checkbox-inline">
                        <input
                          type="checkbox"
                          checked={Boolean(role().can_delegate)}
                          onChange={(e) =>
                            updateRole(idx, {
                              can_delegate: e.currentTarget.checked,
                            })
                          }
                        />
                        <span>Role Delegation (@Role)</span>
                      </label>
                    </div>
                    <div class="mcp-tool-pills">
                      <span class="muted">MCP tools:</span>
                      <Show
                        when={
                          role().kernel_access && props.kernelEnabled !== false
                        }
                      >
                        <span class="pill ok-pill">kernel_*</span>
                      </Show>
                      <Show when={role().can_search_records}>
                        <span class="pill ok-pill">ledger_search/get</span>
                      </Show>
                      <Show when={role().can_record}>
                        <span class="pill ok-pill">ledger_record</span>
                      </Show>
                      <Show when={props.artifactsEnabled !== false}>
                        <span class="pill">artifact_list/verify/link</span>
                      </Show>
                      <span class="pill">ask_user</span>
                      <Show when={role().can_delegate}>
                        <span class="pill model-pill">delegate_to_role</span>
                      </Show>
                    </div>
                  </div>

                  <div class="binding-pool">
                    <div class="binding-pool-hdr">
                      <span class="muted">
                        Model Pool ({(role().models ?? []).length || "single-model"})
                      </span>
                      <Show
                        when={(role().models?.length ?? 0) > 0}
                        fallback={
                          <button
                            type="button"
                            class="secondary-btn"
                            onClick={() => {
                              updateRole(idx, {
                                models: seedModelPoolFromRole(role()),
                                routing: role().routing ?? defaultRoleRoutingPolicy(),
                                thinking_level: null,
                                agent_mode: null,
                              });
                              setExpandedBindings((prev) => ({
                                ...prev,
                                [bindingExpandKey(idx, 0)]: true,
                              }));
                            }}
                          >
                            + Multi-Model Pool
                          </button>
                        }
                      >
                        <button
                          type="button"
                          class="secondary-btn"
                          onClick={() => {
                            const cur = role().models ?? [];
                            const nextIdx = cur.length + 1;
                            const nextBinding: RoleModelBinding = {
                              id: `model-${nextIdx}`,
                              provider: role().provider,
                              model: null,
                              thinking_level: null,
                              agent_mode: null,
                              acp_config: {},
                              tier: "standard",
                              family: null,
                              quota_pool: null,
                              runner_node: null,
                              priority: cur.length,
                              enabled: true,
                              description: null,
                            };
                            updateRole(idx, {
                              models: [...cur, nextBinding],
                            });
                            setExpandedBindings((prev) => ({
                              ...prev,
                              [bindingExpandKey(idx, cur.length)]: true,
                            }));
                          }}
                        >
                          + Add Binding
                        </button>
                      </Show>
                    </div>

                    <Show when={(role().models?.length ?? 0) > 0}>
                      <div class="binding-list">
                        <For each={bindingDisplayOrder(role().models ?? [])}>
                          {(bIdx) => {
                            const binding = () => role().models![bIdx];
                            const updateBinding = (
                              patch: Partial<RoleModelBinding>
                            ) => {
                              const next = (role().models ?? []).map((item, i) =>
                                i === bIdx ? { ...item, ...patch } : item
                              );
                              updateRole(idx, { models: next });
                            };
                            const bindingProvKey = () =>
                              formatProvider(binding().provider);
                            const bBaseCat = () =>
                              catalogByProvider().get(bindingProvKey());
                            const bExactCat = () =>
                              exactModelCatalog(
                                bBaseCat(),
                                overrideCatalogs(),
                                bindingProvKey(),
                                binding().model
                              );
                            const bModeCat = () => bExactCat() ?? bBaseCat();
                            const bGrouped = () =>
                              groupModels(bBaseCat()?.models ?? []);
                            const hasBindingModelInList = () =>
                              Boolean(
                                binding().model &&
                                  (bBaseCat()?.models ?? []).some(
                                    (m) => m.model_id === binding().model
                                  )
                              );
                            const bThinkingLevels = () =>
                              bExactCat()?.thinking_levels ?? [];
                            const hasBindingThinkingInList = () =>
                              Boolean(
                                binding().thinking_level &&
                                  bThinkingLevels().some(
                                    (t) => t.value === binding().thinking_level
                                  )
                              );
                            const bModes = () => bModeCat()?.modes ?? [];
                            const hasBindingModeInList = () =>
                              Boolean(
                                binding().agent_mode &&
                                  bModes().some((m) => m.id === binding().agent_mode)
                              );
                            const bindingProviderList = () => {
                              const seen = new Set<string>();
                              const list: string[] = [];
                              for (const p of [
                                ...providerOptions(),
                                "agy",
                                "claude-code",
                                "codex",
                                bindingProvKey(),
                              ]) {
                                if (p && !seen.has(p)) {
                                  seen.add(p);
                                  list.push(p);
                                }
                              }
                              return list;
                            };
                            const isBindingOrchestrator = () =>
                              (
                                binding().model ||
                                bExactCat()?.current_model_id ||
                                bBaseCat()?.current_model_id ||
                                ""
                              )
                                .toLowerCase()
                                .includes("orchestrator");
                            const inheritedThinking = () =>
                              !binding().thinking_level &&
                              bindingProvKey() === formatProvider(role().provider)
                                ? (role().thinking_level ?? null)
                                : null;
                            const inheritedMode = () =>
                              !binding().agent_mode &&
                              bindingProvKey() === formatProvider(role().provider)
                                ? (role().agent_mode ?? null)
                                : null;
                            const bQuotaPools = () =>
                              quotaByProvider().get(bindingProvKey())?.pools ?? [];
                            const hasQuotaPoolInList = () =>
                              Boolean(
                                binding().quota_pool &&
                                  bQuotaPools().some(
                                    (p) => p.pool_id === binding().quota_pool
                                  )
                              );
                            const isExpanded = () =>
                              Boolean(
                                expandedBindings()[bindingExpandKey(idx, bIdx)]
                              );
                            const quotaSummary = () =>
                              summarizeBindingQuota(
                                binding(),
                                quotaByProvider().get(bindingProvKey())
                              );
                            const summaryModelName = () =>
                              friendlyModelName(bBaseCat(), binding().model) ||
                              (bBaseCat()?.current_model_id
                                ? `Default (${friendlyModelName(bBaseCat(), bBaseCat()?.current_model_id)})`
                                : "Agent Default");
                            const summaryThinking = () =>
                              binding().thinking_level || inheritedThinking();
                            const summaryMode = () =>
                              binding().agent_mode || inheritedMode();
                            return (
                              <div
                                class={`binding-card ${isExpanded() ? "is-expanded" : ""} ${!binding().enabled ? "is-disabled" : ""}`}
                              >
                                <div class="binding-summary">
                                  <div
                                    class="binding-summary-main"
                                    role="button"
                                    tabIndex={0}
                                    aria-expanded={isExpanded()}
                                    onClick={() =>
                                      toggleBindingExpanded(idx, bIdx)
                                    }
                                    onKeyDown={(e) => {
                                      if (e.key === "Enter" || e.key === " ") {
                                        e.preventDefault();
                                        toggleBindingExpanded(idx, bIdx);
                                      }
                                    }}
                                  >
                                    <span
                                      class={`tier-badge tier-${binding().tier}`}
                                    >
                                      {binding().tier}
                                    </span>
                                    <span class="binding-id mono-small">
                                      {binding().id || "(unnamed)"}
                                    </span>
                                    <span class="binding-model-name">
                                      {summaryModelName()}
                                    </span>
                                    <div class="binding-meta">
                                      <span class="binding-chip">
                                        {bindingProvKey()}
                                      </span>
                                      <Show when={summaryThinking()}>
                                        {(t) => (
                                          <span class="binding-chip chip-thinking">
                                            think:{" "}
                                            {friendlyThinkingName(
                                              bExactCat(),
                                              t()
                                            )}
                                          </span>
                                        )}
                                      </Show>
                                      <Show when={summaryMode()}>
                                        {(m) => (
                                          <span class="binding-chip">
                                            {friendlyModeName(bModeCat(), m())}
                                          </span>
                                        )}
                                      </Show>
                                      <Show when={quotaSummary()}>
                                        {(qs) => (
                                          <span
                                            class={`binding-chip chip-quota-${qs().severity}`}
                                          >
                                            {qs().label}
                                          </span>
                                        )}
                                      </Show>
                                    </div>
                                  </div>
                                  <div class="binding-actions">
                                    <span
                                      class="binding-prio"
                                      title="Priority (lower = preferred)"
                                    >
                                      p{binding().priority}
                                    </span>
                                    <label
                                      class="binding-toggle"
                                      title="Enable/disable binding"
                                      onClick={(e) => e.stopPropagation()}
                                    >
                                      <input
                                        type="checkbox"
                                        checked={binding().enabled}
                                        onChange={(e) =>
                                          updateBinding({
                                            enabled: e.currentTarget.checked,
                                          })
                                        }
                                      />
                                    </label>
                                    <button
                                      type="button"
                                      class="binding-chevron"
                                      aria-expanded={isExpanded()}
                                      title={
                                        isExpanded()
                                          ? "Collapse"
                                          : "Edit binding"
                                      }
                                      onClick={() =>
                                        toggleBindingExpanded(idx, bIdx)
                                      }
                                    >
                                      {isExpanded() ? "▴" : "▾"}
                                    </button>
                                    <button
                                      type="button"
                                      class="binding-remove-btn danger-text"
                                      title="Remove binding"
                                      onClick={(e) => {
                                        e.stopPropagation();
                                        clearRoleExpandedBindings(idx);
                                        const rest = (
                                          role().models ?? []
                                        ).filter((_, i) => i !== bIdx);
                                        updateRole(idx, {
                                          models:
                                            rest.length > 0 ? rest : undefined,
                                        });
                                      }}
                                    >
                                      ×
                                    </button>
                                  </div>
                                </div>

                                <Show when={isExpanded()}>
                                  <div class="binding-editor">
                                    <div class="binding-form-grid binding-form-primary">
                                      <label class="binding-field">
                                        <span>Binding ID</span>
                                        <input
                                          type="text"
                                          placeholder="id (e.g. hydrogen)"
                                          value={binding().id}
                                          onInput={(e) =>
                                            updateBinding({
                                              id: e.currentTarget.value,
                                            })
                                          }
                                        />
                                      </label>
                                      <label class="binding-field">
                                        <span>Tier</span>
                                        <select
                                          value={binding().tier}
                                          onChange={(e) =>
                                            updateBinding({
                                              tier: e.currentTarget
                                                .value as ModelTier,
                                            })
                                          }
                                        >
                                          <option value="light">light</option>
                                          <option value="standard">
                                            standard
                                          </option>
                                          <option value="heavy">heavy</option>
                                        </select>
                                      </label>
                                      <label class="binding-field">
                                        <span>Provider</span>
                                        <select
                                          value={bindingProvKey()}
                                          onChange={(e) => {
                                            const switched =
                                              resetBindingForProviderChange(
                                                binding(),
                                                toAcpProviderValue(
                                                  e.currentTarget.value
                                                )
                                              );
                                            const next = (
                                              role().models ?? []
                                            ).map((item, i) =>
                                              i === bIdx ? switched : item
                                            );
                                            updateRole(idx, { models: next });
                                          }}
                                        >
                                          <For each={bindingProviderList()}>
                                            {(p) => (
                                              <option value={p}>{p}</option>
                                            )}
                                          </For>
                                        </select>
                                      </label>
                                      <label class="binding-field">
                                        <span>Model</span>
                                        <Show
                                          when={
                                            (bBaseCat()?.models.length ?? 0) > 0
                                          }
                                          fallback={
                                            <input
                                              type="text"
                                              placeholder="model id"
                                              value={binding().model ?? ""}
                                              onInput={(e) =>
                                                updateBinding({
                                                  model:
                                                    e.currentTarget.value.trim() ||
                                                    null,
                                                })
                                              }
                                            />
                                          }
                                        >
                                          <select
                                            value={binding().model ?? ""}
                                            onChange={(e) =>
                                              void handleBindingModelChange(
                                                idx,
                                                bIdx,
                                                bindingProvKey(),
                                                e.currentTarget.value
                                              )
                                            }
                                          >
                                            <option value="">
                                              Agent Default
                                              {bBaseCat()?.current_model_id
                                                ? ` — ${friendlyModelName(bBaseCat(), bBaseCat()?.current_model_id)}`
                                                : ""}
                                            </option>
                                            <For each={bGrouped().ungrouped}>
                                              {(m) => (
                                                <option value={m.model_id}>
                                                  {m.name}
                                                </option>
                                              )}
                                            </For>
                                            <For each={bGrouped().groups}>
                                              {(g) => (
                                                <optgroup label={g.label}>
                                                  <For each={g.items}>
                                                    {(m) => (
                                                      <option
                                                        value={m.model_id}
                                                      >
                                                        {m.name}
                                                      </option>
                                                    )}
                                                  </For>
                                                </optgroup>
                                              )}
                                            </For>
                                            <Show
                                              when={
                                                binding().model &&
                                                !hasBindingModelInList()
                                              }
                                            >
                                              <option
                                                value={binding().model ?? ""}
                                              >
                                                {binding().model} (configured)
                                              </option>
                                            </Show>
                                          </select>
                                        </Show>
                                      </label>
                                    </div>
                                    <div class="binding-form-grid binding-form-secondary">
                                      <label class="binding-field">
                                        <span>Thinking Level</span>
                                        <Show
                                          when={bThinkingLevels().length > 0}
                                          fallback={
                                            <Show
                                              when={
                                                bExactCat()?.probed &&
                                                !bExactCat()?.error &&
                                                !binding().thinking_level
                                              }
                                              fallback={
                                                <input
                                                  type="text"
                                                  placeholder={
                                                    inheritedThinking()
                                                      ? `Role: ${inheritedThinking()}`
                                                      : bExactCat()
                                                            ?.current_thinking_level
                                                        ? `Default (${bExactCat()?.current_thinking_level})`
                                                        : "default (e.g. medium)"
                                                  }
                                                  value={
                                                    binding().thinking_level ??
                                                    ""
                                                  }
                                                  onInput={(e) =>
                                                    updateBinding({
                                                      thinking_level:
                                                        e.currentTarget.value.trim() ||
                                                        null,
                                                    })
                                                  }
                                                />
                                              }
                                            >
                                              <span class="binding-static muted">
                                                {isBindingOrchestrator()
                                                  ? "Managed in CLI"
                                                  : "Not configurable"}
                                              </span>
                                            </Show>
                                          }
                                        >
                                          <select
                                            value={
                                              binding().thinking_level ?? ""
                                            }
                                            onChange={(e) =>
                                              updateBinding({
                                                thinking_level:
                                                  e.currentTarget.value.trim() ||
                                                  null,
                                              })
                                            }
                                          >
                                            <option value="">
                                              {inheritedThinking()
                                                ? `Role Default (${friendlyThinkingName(bExactCat(), inheritedThinking())})`
                                                : bExactCat()
                                                      ?.current_thinking_level
                                                  ? `Default — ${friendlyThinkingName(bExactCat(), bExactCat()?.current_thinking_level)}`
                                                  : "Default"}
                                            </option>
                                            <For each={bThinkingLevels()}>
                                              {(t) => (
                                                <option value={t.value}>
                                                  {t.name}
                                                </option>
                                              )}
                                            </For>
                                            <Show
                                              when={
                                                binding().thinking_level &&
                                                !hasBindingThinkingInList()
                                              }
                                            >
                                              <option
                                                value={
                                                  binding().thinking_level ?? ""
                                                }
                                              >
                                                {binding().thinking_level}{" "}
                                                (configured)
                                              </option>
                                            </Show>
                                          </select>
                                        </Show>
                                      </label>
                                      <label class="binding-field">
                                        <span>Agent Mode</span>
                                        <Show
                                          when={bModes().length > 0}
                                          fallback={
                                            <input
                                              type="text"
                                              placeholder={
                                                inheritedMode()
                                                  ? `Role: ${inheritedMode()}`
                                                  : "default (e.g. auto)"
                                              }
                                              value={binding().agent_mode ?? ""}
                                              onInput={(e) =>
                                                updateBinding({
                                                  agent_mode:
                                                    e.currentTarget.value.trim() ||
                                                    null,
                                                })
                                              }
                                            />
                                          }
                                        >
                                          <select
                                            value={binding().agent_mode ?? ""}
                                            onChange={(e) =>
                                              updateBinding({
                                                agent_mode:
                                                  e.currentTarget.value.trim() ||
                                                  null,
                                              })
                                            }
                                          >
                                            <option value="">
                                              {inheritedMode()
                                                ? `Role Default (${friendlyModeName(bModeCat(), inheritedMode())})`
                                                : bModeCat()?.current_mode_id
                                                  ? `Default — ${friendlyModeName(bModeCat(), bModeCat()?.current_mode_id)}`
                                                  : "Default"}
                                            </option>
                                            <For each={bModes()}>
                                              {(m) => (
                                                <option value={m.id}>
                                                  {m.name}
                                                </option>
                                              )}
                                            </For>
                                            <Show
                                              when={
                                                binding().agent_mode &&
                                                !hasBindingModeInList()
                                              }
                                            >
                                              <option
                                                value={
                                                  binding().agent_mode ?? ""
                                                }
                                              >
                                                {binding().agent_mode}{" "}
                                                (configured)
                                              </option>
                                            </Show>
                                          </select>
                                        </Show>
                                      </label>
                                      <label class="binding-field">
                                        <span>Quota Pool</span>
                                        <Show
                                          when={bQuotaPools().length > 0}
                                          fallback={
                                            <input
                                              type="text"
                                              placeholder="auto"
                                              value={binding().quota_pool ?? ""}
                                              onInput={(e) =>
                                                updateBinding({
                                                  quota_pool:
                                                    e.currentTarget.value.trim() ||
                                                    null,
                                                })
                                              }
                                            />
                                          }
                                        >
                                          <select
                                            value={binding().quota_pool ?? ""}
                                            onChange={(e) =>
                                              updateBinding({
                                                quota_pool:
                                                  e.currentTarget.value.trim() ||
                                                  null,
                                              })
                                            }
                                          >
                                            <option value="">Auto</option>
                                            <For each={bQuotaPools()}>
                                              {(p) => (
                                                <option value={p.pool_id}>
                                                  {formatQuotaPoolOption(p)}
                                                </option>
                                              )}
                                            </For>
                                            <Show
                                              when={
                                                binding().quota_pool &&
                                                !hasQuotaPoolInList()
                                              }
                                            >
                                              <option
                                                value={
                                                  binding().quota_pool ?? ""
                                                }
                                              >
                                                {binding().quota_pool}{" "}
                                                (configured)
                                              </option>
                                            </Show>
                                          </select>
                                        </Show>
                                      </label>
                                      <label class="binding-field">
                                        <span>Family</span>
                                        <input
                                          type="text"
                                          placeholder="auto"
                                          value={binding().family ?? ""}
                                          onInput={(e) =>
                                            updateBinding({
                                              family:
                                                e.currentTarget.value.trim() ||
                                                null,
                                            })
                                          }
                                        />
                                      </label>
                                      <label class="binding-field">
                                        <span>Priority</span>
                                        <input
                                          type="number"
                                          title="Priority (lower = preferred)"
                                          value={binding().priority}
                                          onInput={(e) =>
                                            updateBinding({
                                              priority:
                                                Number(e.currentTarget.value) ||
                                                0,
                                            })
                                          }
                                        />
                                      </label>
                                    </div>
                                  </div>
                                </Show>
                              </div>
                            );
                          }}
                        </For>
                      </div>

                      <details class="routing-policy-box">
                        <summary class="muted">Routing Policy</summary>
                        <div class="routing-policy-grid">
                          <label class="field">
                            <span>Default Tier</span>
                            <select
                              value={
                                (role().routing ?? defaultRoleRoutingPolicy())
                                  .default_tier
                              }
                              onChange={(e) =>
                                updateRole(idx, {
                                  routing: {
                                    ...(role().routing ??
                                      defaultRoleRoutingPolicy()),
                                    default_tier: e.currentTarget
                                      .value as ModelTier,
                                  },
                                })
                              }
                            >
                              <option value="light">light</option>
                              <option value="standard">standard</option>
                              <option value="heavy">heavy</option>
                            </select>
                          </label>
                          <label class="field">
                            <span>Quota Mode</span>
                            <select
                              value={
                                (role().routing ?? defaultRoleRoutingPolicy())
                                  .quota_mode
                              }
                              onChange={(e) =>
                                updateRole(idx, {
                                  routing: {
                                    ...(role().routing ??
                                      defaultRoleRoutingPolicy()),
                                    quota_mode: e.currentTarget
                                      .value as QuotaRoutingMode,
                                  },
                                })
                              }
                            >
                              <option value="priority-then-headroom">
                                priority-then-headroom
                              </option>
                              <option value="pacing-aware">pacing-aware</option>
                              <option value="balanced-pacing">
                                balanced-pacing
                              </option>
                              <option value="prefer-headroom">
                                prefer-headroom
                              </option>
                              <option value="strict-priority">
                                strict-priority
                              </option>
                              <option value="ignore-quota">ignore-quota</option>
                            </select>
                          </label>
                          <Show when={role().role_class === "reviewer"}>
                            <label class="field">
                              <span>Cross-Family Review</span>
                              <select
                                value={
                                  (role().routing ?? defaultRoleRoutingPolicy())
                                    .cross_family_review
                                }
                                onChange={(e) =>
                                  updateRole(idx, {
                                    routing: {
                                      ...(role().routing ??
                                        defaultRoleRoutingPolicy()),
                                      cross_family_review: e.currentTarget
                                        .value as CrossFamilyReviewPolicy,
                                    },
                                  })
                                }
                              >
                                <option value="prefer-different-family">
                                  prefer-different-family
                                </option>
                                <option value="require-different-family">
                                  require-different-family
                                </option>
                                <option value="disabled">disabled</option>
                              </select>
                            </label>
                          </Show>
                        </div>
                      </details>
                    </Show>
                  </div>

                  <label class="field full-width">
                    <span>Standing Discipline</span>
                    <textarea
                      rows={2}
                      value={role().standing_discipline}
                      onInput={(e) =>
                        updateRole(idx, {
                          standing_discipline: e.currentTarget.value,
                        })
                      }
                    />
                  </label>
                </article>
              );
            }}
          </Index>
        </div>
      </div>

      <div class="studio-section">
        <div class="review-topbar studio-roles-hdr">
          <div>
            <h3>Workbench MCP &amp; Delegation Policy</h3>
            <p class="muted studio-sub">
              Controls per-role MCP tool injection and loop guardrails for
              delegated handoffs.
            </p>
          </div>
          <div class="studio-actions">
            <button
              type="button"
              class="primary"
              disabled={!policyDirty() || policySaving()}
              onClick={() => void handleSavePolicy()}
            >
              {policySaving()
                ? "Saving..."
                : policyDirty()
                  ? "Save Policy"
                  : "Saved"}
            </button>
          </div>
        </div>

        <Show when={policyErr()}>
          {(err) => <div class="banner-err">{err()}</div>}
        </Show>
        <Show when={policyOk()}>
          {(ok) => <div class="banner-ok">{ok()}</div>}
        </Show>

        <article class="card policy-card">
          <div class="field-grid">
            <label class="field checkbox-field">
              <span>Embedded MCP Bridge</span>
              <div class="checkbox-row">
                <input
                  type="checkbox"
                  checked={draftMcp().enabled}
                  onChange={(e) => {
                    setPolicyDirty(true);
                    setPolicyOk(null);
                    setDraftMcp((m) => ({
                      ...m,
                      enabled: e.currentTarget.checked,
                    }));
                  }}
                />
                <span class="muted">
                  Inject role-scoped MCP server into ACP sessions
                </span>
              </div>
            </label>

            <label class="field">
              <span>MCP Transport</span>
              <select
                value={draftMcp().transport}
                onChange={(e) => {
                  setPolicyDirty(true);
                  setPolicyOk(null);
                  setDraftMcp((m) => ({
                    ...m,
                    transport: e.currentTarget.value as McpTransport,
                  }));
                }}
              >
                <option value="stdio">stdio (args0 mcp-bridge)</option>
                <option value="http">http (with stdio fallback)</option>
              </select>
            </label>

            <label class="field">
              <span>Delegation Policy</span>
              <select
                value={draftDelegation().policy}
                onChange={(e) => {
                  setPolicyDirty(true);
                  setPolicyOk(null);
                  setDraftDelegation((d) => ({
                    ...d,
                    policy: e.currentTarget.value as DelegationPolicy,
                  }));
                }}
              >
                <option value="approval-gated">
                  approval-gated (confirm handoffs in UI)
                </option>
                <option value="auto">
                  auto (bounded autonomous handoffs)
                </option>
              </select>
            </label>

            <label class="field">
              <span>Max Delegation Depth</span>
              <input
                type="number"
                min="1"
                max="16"
                value={draftDelegation().max_depth}
                onInput={(e) => {
                  const val = Math.max(
                    1,
                    Math.min(16, Number(e.currentTarget.value) || 3)
                  );
                  setPolicyDirty(true);
                  setPolicyOk(null);
                  setDraftDelegation((d) => ({ ...d, max_depth: val }));
                }}
              />
            </label>

            <label class="field">
              <span>Max Runs Per Chain</span>
              <input
                type="number"
                min="1"
                max="100"
                value={draftDelegation().max_chain_runs}
                onInput={(e) => {
                  const val = Math.max(1, Number(e.currentTarget.value) || 8);
                  setPolicyDirty(true);
                  setPolicyOk(null);
                  setDraftDelegation((d) => ({ ...d, max_chain_runs: val }));
                }}
              />
            </label>

            <label class="field">
              <span>Max Chain Tokens (optional)</span>
              <input
                type="number"
                min="0"
                placeholder="Unlimited"
                value={draftDelegation().max_chain_tokens ?? ""}
                onInput={(e) => {
                  const raw = e.currentTarget.value.trim();
                  const val = raw ? Math.max(1, Number(raw) || 0) : null;
                  setPolicyDirty(true);
                  setPolicyOk(null);
                  setDraftDelegation((d) => ({
                    ...d,
                    max_chain_tokens: val,
                  }));
                }}
              />
            </label>

            <label class="field checkbox-field">
              <span>Cycle Detection</span>
              <div class="checkbox-row">
                <input
                  type="checkbox"
                  checked={draftDelegation().detect_cycles}
                  onChange={(e) => {
                    setPolicyDirty(true);
                    setPolicyOk(null);
                    setDraftDelegation((d) => ({
                      ...d,
                      detect_cycles: e.currentTarget.checked,
                    }));
                  }}
                />
                <span class="muted">Block cyclic role handoffs</span>
              </div>
            </label>

            <label class="field checkbox-field">
              <span>Peer Delegation</span>
              <div class="checkbox-row">
                <input
                  type="checkbox"
                  checked={draftDelegation().allow_peer_delegation ?? false}
                  onChange={(e) => {
                    setPolicyDirty(true);
                    setPolicyOk(null);
                    setDraftDelegation((d) => ({
                      ...d,
                      allow_peer_delegation: e.currentTarget.checked,
                    }));
                  }}
                />
                <span class="muted">Allow same-tier worker handoffs (e.g. standard Planner → standard Coder)</span>
              </div>
            </label>
          </div>
        </article>
      </div>
    </section>
  );
}
