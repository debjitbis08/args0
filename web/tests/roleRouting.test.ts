import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  bindingDisplayOrder,
  effectiveRoleBindings,
  exactModelCatalog,
  formatBindingBadge,
  formatQuotaPoolOption,
  formatRoutingTooltip,
  inferBindingFamily,
  parseComposerRouteValue,
  resetBindingForProviderChange,
  seedModelPoolFromRole,
  summarizeBindingQuota,
} from "../src/utils/roleRouting";
import type {
  ProviderCatalog,
  ProviderQuota,
  Role,
  RoleModelBinding,
} from "../src/types";

const baseRole: Role = {
  name: "Coder",
  provider: "codex",
  model: "gpt-6.3-astra",
  role_class: "worker",
  default_mode: "continue",
  git_policy: "review-gated",
  kernel_access: false,
  want_verdict: false,
  standing_discipline: "",
};

describe("roleRouting helpers", () => {
  it("synthesizes default binding for legacy roles and seeds model pool", () => {
    const eff = effectiveRoleBindings(baseRole);
    assert.equal(eff.length, 1);
    assert.equal(eff[0].id, "default");
    assert.equal(eff[0].tier, "standard");

    const seeded = seedModelPoolFromRole(baseRole);
    assert.equal(seeded.length, 1);
    assert.equal(seeded[0].id, "gpt-6-3-astra");
    assert.equal(seeded[0].provider, "codex");
  });

  it("formats binding badges and routing tooltips", () => {
    assert.equal(formatBindingBadge("hydrogen", "light"), "hydrogen · light");
    assert.equal(formatBindingBadge("opus", null), "opus");
    assert.equal(formatBindingBadge(null, "heavy"), null);
    assert.equal(
      formatRoutingTooltip("cross-family-review", ["No claude peer; using gemini"]),
      "Selection: cross-family-review\nNo claude peer; using gemini"
    );
  });

  it("parses composer route selector values", () => {
    assert.deepEqual(parseComposerRouteValue("auto"), {});
    assert.deepEqual(parseComposerRouteValue("tier:light"), { tier: "light" });
    assert.deepEqual(parseComposerRouteValue("tier:heavy"), { tier: "heavy" });
    assert.deepEqual(parseComposerRouteValue("binding:hydrogen"), {
      binding_id: "hydrogen",
    });
  });

  it("resets stale provider-specific fields when switching binding provider", () => {
    const original: RoleModelBinding = {
      id: "opus-high",
      provider: "claude-code",
      model: "opus",
      thinking_level: "high",
      agent_mode: "auto",
      acp_config: { custom_key: "v" },
      tier: "heavy",
      family: "claude",
      quota_pool: "plan",
      runner_node: "gpu-1",
      priority: 1,
      enabled: true,
      description: "Heavy fallback",
    };

    const switched = resetBindingForProviderChange(original, "agy");
    assert.equal(switched.id, "opus-high");
    assert.equal(switched.tier, "heavy");
    assert.equal(switched.priority, 1);
    assert.equal(switched.enabled, true);
    assert.equal(switched.runner_node, "gpu-1");
    assert.equal(switched.description, "Heavy fallback");
    assert.equal(switched.provider, "agy");
    assert.equal(switched.model, null);
    assert.equal(switched.thinking_level, null);
    assert.equal(switched.agent_mode, null);
    assert.equal(switched.family, null);
    assert.equal(switched.quota_pool, null);
    assert.deepEqual(switched.acp_config, {});
  });

  it("formats quota pool options with label, id, usage, and exhausted state", () => {
    assert.equal(
      formatQuotaPoolOption({
        pool_id: "plan",
        label: "Plan usage",
        state: "exhausted",
        meters: [{ meter_id: "5h", used_percent: 100 }],
      }),
      "Plan usage (plan) · exhausted"
    );
    assert.equal(
      formatQuotaPoolOption({
        pool_id: "gemini_models",
        label: "Gemini Models",
        state: "available",
        meters: [
          { meter_id: "5h", used_percent: 23.6 },
          { meter_id: "7d", used_percent: 41.2 },
        ],
      }),
      "Gemini Models (gemini_models) · 41% used"
    );
    assert.equal(
      formatQuotaPoolOption({
        pool_id: "codex",
        label: "Codex",
        state: "available",
        meters: [],
      }),
      "Codex"
    );
  });

  it("returns exact model catalog without falling back to another model's catalog", () => {
    const makeCat = (model: string, levels: string[]): ProviderCatalog => ({
      provider: "agy",
      display_name: "Antigravity",
      available: true,
      probed: true,
      models: [],
      current_model_id: model,
      modes: [],
      thinking_levels: levels.map((v) => ({ value: v, name: v })),
    });
    const base = makeCat("gemini-pro-orchestrator-neon", []);
    const carbon = makeCat("gemini-4-carbon", ["low", "medium", "high"]);
    const overrides = { "agy:gemini-4-carbon": carbon };

    assert.equal(exactModelCatalog(base, overrides, "agy", null), base);
    assert.equal(
      exactModelCatalog(base, overrides, "agy", "gemini-pro-orchestrator-neon"),
      base
    );
    assert.equal(
      exactModelCatalog(base, overrides, "agy", "gemini-4-carbon"),
      carbon
    );
    assert.equal(
      exactModelCatalog(base, overrides, "agy", "gemini-4-hydrogen"),
      undefined
    );
  });

  it("summarizes live binding quota across claude-code, codex, agy, warn, and exhausted pools", () => {
    const claudeQuota: ProviderQuota = {
      provider: "claude-code",
      display_name: "Claude Code",
      available: true,
      supported: true,
      source: "acp",
      loading: false,
      fetched: true,
      pools: [
        {
          pool_id: "plan",
          label: "Plan usage",
          state: "available",
          meters: [{ meter_id: "5h", used_percent: 53 }],
        },
        {
          pool_id: "extra_usage",
          label: "Extra usage",
          state: "available",
          meters: [{ meter_id: "cap", used_percent: 12 }],
        },
      ],
    };
    const codexQuota: ProviderQuota = {
      provider: "codex",
      display_name: "Codex",
      available: true,
      supported: true,
      source: "acp",
      loading: false,
      fetched: true,
      pools: [
        {
          pool_id: "codex",
          label: "Codex",
          state: "available",
          meters: [{ meter_id: "5h", used_percent: 88, status: "warning" }],
        },
        {
          pool_id: "credits",
          label: "Credits",
          state: "available",
          meters: [{ meter_id: "bal", remaining: 500 }],
        },
      ],
    };
    const agyQuota: ProviderQuota = {
      provider: "agy",
      display_name: "Antigravity",
      available: true,
      supported: true,
      source: "cli",
      loading: false,
      fetched: true,
      pools: [
        {
          pool_id: "gemini_models",
          label: "Gemini Models",
          state: "available",
          meters: [{ meter_id: "5h", used_percent: 59 }],
        },
        {
          pool_id: "claude_and_gpt_models",
          label: "Claude and GPT models",
          state: "exhausted",
          meters: [{ meter_id: "5h", used_percent: 100, status: "exceeded" }],
        },
      ],
    };

    const mk = (
      id: string,
      provider: string,
      model: string,
      quota_pool: string | null = null
    ): RoleModelBinding => ({
      id,
      provider,
      model,
      tier: "standard",
      quota_pool,
      priority: 0,
      enabled: true,
    });

    assert.deepEqual(
      summarizeBindingQuota(mk("opus", "claude-code", "opus"), claudeQuota),
      { label: "53%", severity: "ok" }
    );
    assert.deepEqual(
      summarizeBindingQuota(
        mk("opus-extra", "claude-code", "opus", "extra_usage"),
        claudeQuota
      ),
      { label: "12%", severity: "ok" }
    );
    assert.deepEqual(
      summarizeBindingQuota(mk("astra", "codex", "gpt-6.3-astra"), codexQuota),
      { label: "88%", severity: "warn" }
    );
    assert.deepEqual(
      summarizeBindingQuota(
        mk("hydrogen", "agy", "gemini-4-hydrogen"),
        agyQuota
      ),
      { label: "59%", severity: "ok" }
    );
    assert.deepEqual(
      summarizeBindingQuota(mk("o3", "agy", "o3-mini"), agyQuota),
      { label: "exhausted", severity: "danger" }
    );
  });

  it("infers binding families for multi-provider models and respects explicit overrides", () => {
    assert.equal(
      inferBindingFamily("opencode", "nvidia/nemotron-3.5-super-vl"),
      "nvidia"
    );
    assert.equal(inferBindingFamily("opencode", "nvidia/devstral-2"), "mistral");
    assert.equal(
      inferBindingFamily("opencode", "mistralai/codestral-22b"),
      "mistral"
    );
    assert.equal(
      inferBindingFamily("opencode", "mistralai/mixtral-8x22b"),
      "mistral"
    );
    assert.equal(
      inferBindingFamily("opencode", "moonshotai/kimi-k2-instruct"),
      "moonshot"
    );
    assert.equal(inferBindingFamily("opencode", "z-ai/glm-4.7"), "glm");
    assert.equal(
      inferBindingFamily("opencode", "minimaxai/minimax-m2"),
      "minimax"
    );
    assert.equal(
      inferBindingFamily("opencode", "nvidia/llama-3.3-70b-instruct"),
      "llama"
    );
    assert.equal(
      inferBindingFamily("opencode", "nvidia/nemotron-3.5-super-vl", "CustomFam"),
      "customfam"
    );
  });
});

describe("bindingDisplayOrder", () => {
  it("groups by tier then sorts by priority, keeping original indices", () => {
    const b = (tier: string, priority: number) =>
      ({ tier, priority }) as unknown as RoleModelBinding;
    const models = [
      b("light", 0),
      b("light", 2),
      b("standard", 0),
      b("heavy", 0),
      b("standard", 2),
      b("standard", 1),
      b("light", 1),
    ];
    assert.deepEqual(bindingDisplayOrder(models), [0, 6, 1, 2, 5, 4, 3]);
  });
});
