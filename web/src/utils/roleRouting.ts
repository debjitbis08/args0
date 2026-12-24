import {
  formatProvider,
  type AcpProvider,
  type ModelTier,
  type ProviderCatalog,
  type ProviderQuota,
  type QuotaPool,
  type Role,
  type RoleModelBinding,
  type RoleRoutingPolicy,
} from "../types";

export function defaultRoleRoutingPolicy(): RoleRoutingPolicy {
  return {
    default_tier: "standard",
    quota_mode: "priority-then-headroom",
    soft_warn_percent: 85,
    hard_block_percent: 98,
    quota_stale_secs: 900,
    allow_tier_fallback_on_exhaustion: true,
    allow_credit_overflow: true,
    allow_tier_downgrade_under_pressure: false,
    auto_failover_on_zero_progress_rate_limit: false,
    slice_fresh_for_light: true,
    cross_family_review: "prefer-different-family",
  };
}

export function effectiveRoleBindings(role: Role): RoleModelBinding[] {
  if (role.models && role.models.length > 0) {
    return role.models;
  }
  return [
    {
      id: "default",
      provider: role.provider,
      model: role.model ?? null,
      thinking_level: role.thinking_level ?? null,
      agent_mode: role.agent_mode ?? null,
      acp_config: role.acp_config ?? {},
      tier: "standard",
      family: null,
      quota_pool: null,
      runner_node: null,
      priority: 0,
      enabled: true,
      description: null,
    },
  ];
}

export function seedModelPoolFromRole(role: Role): RoleModelBinding[] {
  if (role.models && role.models.length > 0) {
    return role.models.map((b) => ({ ...b }));
  }
  return [
    {
      id: role.model ? slugifyBindingId(role.model) : "primary",
      provider: role.provider,
      model: role.model ?? null,
      thinking_level: role.thinking_level ?? null,
      agent_mode: role.agent_mode ?? null,
      acp_config: role.acp_config ?? {},
      tier: "standard",
      family: null,
      quota_pool: null,
      runner_node: null,
      priority: 0,
      enabled: true,
      description: null,
    },
  ];
}

export function slugifyBindingId(raw: string): string {
  const slug = raw
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9_-]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 48);
  return slug || "binding";
}

export function formatBindingBadge(
  bindingId?: string | null,
  tier?: string | null
): string | null {
  const cleanId = bindingId?.trim();
  if (!cleanId) return null;
  const cleanTier = tier?.trim();
  return cleanTier ? `${cleanId} · ${cleanTier}` : cleanId;
}

export function formatRoutingTooltip(
  reason?: string | null,
  warnings?: string[]
): string {
  const parts: string[] = [];
  if (reason?.trim()) {
    parts.push(`Selection: ${reason.trim()}`);
  }
  if (warnings && warnings.length > 0) {
    parts.push(...warnings);
  }
  return parts.join("\n");
}

export function parseComposerRouteValue(val: string): {
  tier?: ModelTier;
  binding_id?: string;
} {
  const clean = val.trim();
  if (!clean || clean === "auto") return {};
  if (clean.startsWith("tier:")) {
    const t = clean.slice(5);
    if (t === "light" || t === "standard" || t === "heavy") {
      return { tier: t };
    }
  }
  if (clean.startsWith("binding:")) {
    const bid = clean.slice(8).trim();
    if (bid) {
      return { binding_id: bid };
    }
  }
  return {};
}

export function resetBindingForProviderChange(
  binding: RoleModelBinding,
  nextProvider: AcpProvider
): RoleModelBinding {
  return {
    ...binding,
    provider: nextProvider,
    model: null,
    thinking_level: null,
    agent_mode: null,
    family: null,
    quota_pool: null,
    acp_config: {},
  };
}

export function formatQuotaPoolOption(pool: QuotaPool): string {
  const cleanLabel = pool.label?.trim() ?? "";
  let text = cleanLabel || pool.pool_id;
  if (cleanLabel && cleanLabel.toLowerCase() !== pool.pool_id.toLowerCase()) {
    text += ` (${pool.pool_id})`;
  }
  if (pool.state?.trim().toLowerCase() === "exhausted") {
    text += " · exhausted";
  } else {
    const usedValues = (pool.meters ?? [])
      .map((m) => m.used_percent)
      .filter((u): u is number => typeof u === "number" && Number.isFinite(u));
    if (usedValues.length > 0) {
      text += ` · ${Math.round(Math.max(...usedValues))}% used`;
    }
  }
  return text;
}

export function exactModelCatalog(
  baseCat: ProviderCatalog | undefined,
  overrideCatalogs: Record<string, ProviderCatalog>,
  providerKey: string,
  modelId: string | null | undefined
): ProviderCatalog | undefined {
  const cleanModel = modelId?.trim();
  if (!cleanModel || cleanModel === baseCat?.current_model_id) {
    return baseCat;
  }
  return overrideCatalogs[`${providerKey}:${cleanModel}`];
}

function slugifyPoolLabel(s: string): string {
  return s
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

export function inferBindingFamily(
  providerKey: string,
  model?: string | null,
  explicitFamily?: string | null
): string {
  const cleanFamily = explicitFamily?.trim().toLowerCase();
  if (cleanFamily) return cleanFamily;
  const m = model?.trim().toLowerCase() ?? "";
  if (m) {
    if (
      m.includes("claude") ||
      m.includes("opus") ||
      m.includes("sonnet") ||
      m.includes("haiku")
    ) {
      return "claude";
    }
    if (
      m.includes("gemini") ||
      m.includes("neon") ||
      m.includes("hydrogen") ||
      m.includes("carbon") ||
      m.includes("argon")
    ) {
      return "gemini";
    }
    if (
      m.includes("gpt") ||
      m.includes("codex") ||
      m.includes("astra") ||
      m.startsWith("o1") ||
      m.startsWith("o3") ||
      m.startsWith("o4")
    ) {
      return "openai";
    }
    if (m.includes("deepseek")) return "deepseek";
    if (m.includes("qwen")) return "qwen";
    if (m.includes("llama")) return "llama";
    if (m.includes("nemotron")) return "nvidia";
    if (
      m.includes("mistral") ||
      m.includes("devstral") ||
      m.includes("codestral") ||
      m.includes("mixtral")
    ) {
      return "mistral";
    }
    if (m.includes("kimi") || m.includes("moonshot")) return "moonshot";
    if (m.includes("glm")) return "glm";
    if (m.includes("minimax")) return "minimax";
  }
  const prov = providerKey.toLowerCase();
  if (prov === "claude-code") return "claude";
  if (prov === "codex") return "openai";
  if (prov === "agy") return "gemini";
  return prov;
}

function matchBindingQuotaPool(
  binding: RoleModelBinding,
  pools: QuotaPool[]
): QuotaPool | undefined {
  const explicit = binding.quota_pool?.trim();
  if (explicit) {
    const needleLower = explicit.toLowerCase();
    const needleSlug = slugifyPoolLabel(explicit);
    return (
      pools.find((p) => p.pool_id.toLowerCase() === needleLower) ??
      pools.find((p) => p.label && slugifyPoolLabel(p.label) === needleSlug)
    );
  }
  if (pools.length === 1) return pools[0];

  const provKey = formatProvider(binding.provider);
  const family = inferBindingFamily(provKey, binding.model, binding.family);
  const tokens: string[] = [];
  if (binding.model) {
    for (const part of binding.model.split(/[^a-z0-9]+/i)) {
      if (part.length >= 3) tokens.push(part.toLowerCase());
    }
  }
  if (family) {
    tokens.push(family);
    if (family === "openai") tokens.push("gpt");
  }

  const exact = pools.filter((p) => {
    const words = [
      ...p.pool_id.split(/[^a-z0-9]+/i),
      ...(p.label ? p.label.split(/[^a-z0-9]+/i) : []),
    ]
      .filter(Boolean)
      .map((w) => w.toLowerCase());
    return tokens.some((t) => words.includes(t));
  });
  if (exact.length === 1) return exact[0];
  if (exact.length === 0) {
    const provLower = provKey.toLowerCase();
    if (provLower === "claude-code") {
      return pools.find(
        (p) =>
          p.pool_id.toLowerCase() === "plan" ||
          (p.label ? slugifyPoolLabel(p.label) === "plan-usage" : false)
      );
    }
    if (provLower === "codex") {
      return pools.find((p) => p.pool_id.toLowerCase() === "codex");
    }
    if (provLower && provLower !== "agy") {
      return pools.find((p) => p.pool_id.toLowerCase() === provLower);
    }
  }
  return undefined;
}

export function summarizeBindingQuota(
  binding: RoleModelBinding,
  providerQuota: ProviderQuota | undefined
): { label: string; severity: "ok" | "warn" | "danger" } | null {
  if (
    !providerQuota?.supported ||
    !providerQuota.fetched ||
    providerQuota.pools.length === 0
  ) {
    return null;
  }
  const pool = matchBindingQuotaPool(binding, providerQuota.pools);
  if (!pool) return null;

  const meters = pool.meters ?? [];
  const usedValues = meters
    .map((m) => m.used_percent)
    .filter((u): u is number => typeof u === "number" && Number.isFinite(u));
  const maxUsed = usedValues.length > 0 ? Math.max(...usedValues) : null;

  if (
    pool.state?.trim().toLowerCase() === "exhausted" ||
    meters.some((m) => m.status?.trim().toLowerCase() === "exceeded") ||
    (maxUsed !== null && maxUsed >= 98)
  ) {
    return { label: "exhausted", severity: "danger" };
  }
  if (
    meters.some((m) => m.status?.trim().toLowerCase() === "warning") ||
    (maxUsed !== null && maxUsed >= 85)
  ) {
    return { label: `${Math.round(maxUsed ?? 85)}%`, severity: "warn" };
  }
  if (maxUsed !== null) {
    return { label: `${Math.round(maxUsed)}%`, severity: "ok" };
  }
  return null;
}

const TIER_RANK: Record<string, number> = { light: 0, standard: 1, heavy: 2 };

/** Original indices of `models`, ordered by tier (light → heavy) then priority. */
export function bindingDisplayOrder(models: RoleModelBinding[]): number[] {
  return models
    .map((_, i) => i)
    .sort(
      (a, b) =>
        (TIER_RANK[models[a].tier] ?? 1) - (TIER_RANK[models[b].tier] ?? 1) ||
        (models[a].priority ?? 0) - (models[b].priority ?? 0) ||
        a - b
    );
}
