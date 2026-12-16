import type {
  ModelTier,
  Role,
  RoleModelBinding,
  RoleRoutingPolicy,
} from "../types";

export function defaultRoleRoutingPolicy(): RoleRoutingPolicy {
  return {
    default_tier: "standard",
    quota_mode: "priority-then-headroom",
    soft_warn_percent: 85,
    hard_block_percent: 98,
    quota_stale_secs: 900,
    allow_tier_fallback_on_exhaustion: true,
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
