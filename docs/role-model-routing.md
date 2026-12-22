# args0 — Unified Role Model Bindings, Tiered Routing & Quota-Aware Selection

**Status:** Draft Specification (Design Only — Not Yet Implemented)  
**Scope:** `args0-core`, `args0-store`, `args0-server`, `args0-acp`, `web`

---

## 1. Motivation & Problem Statement

Today in `args0`, `Role` (`crates/args0-core/src/models.rs`) fuses two distinct concerns into a single flat structure:

1. **Role identity, workflow discipline, and capabilities** — `name`, `role_class` (`worker` vs `reviewer`), `default_mode` (`continue` vs `fresh`), `git_policy`, `worktree_scope`, `kernel_access`, `want_verdict`, `verdict_schema`, `can_record`, `can_search_records`, `can_delegate`, `auto_approve_permissions`, `runner_node`, and `standing_discipline`.
2. **A single execution model binding** — `provider`, `model`, `thinking_level`, `agent_mode`, and `acp_config`.

Because these two concerns are coupled, users hit four overlapping limitations:

1. **Worker role sprawl:** Wanting a fast/cheap coder alongside a flagship coder or a second model family forces duplicating the entire role (`Coder`, `AltCoder`, `LightCoder`) with identical capabilities and standing discipline.
2. **Manual tier routing:** Users (and `@Planner` prompts) must hardcode ad-hoc role names instead of delegating to `@Coder` with a requested cost/capability tier (`light` vs `standard` vs `heavy`).
3. **No automatic cross-family review independence:** `@Reviewer` / `@Referee` is intended to be a different model family from the author (`DESIGN.md`), but a single static reviewer model breaks independence whenever `@Coder` switches families.
4. **Unused live quota telemetry:** `args0` already collects structured `ProviderQuota` → `QuotaPool` → `QuotaMeter` status (via ACP `quota/status`, streaming `quota/status_update`, and `agy usage --json`) in `HubServices::provider_quotas`, yet dispatch cannot use it to avoid exhausted pools, rank headroom, or fail over cleanly across model families.
5. **2nd-tier implementation fragility:** Models like Hydrogen and Sonnet underperform when given free-form prose specs, long accumulated `continue` contexts, no file-scope fencing, no automated rollback on failed attempts, and no structured bailout signal.
6. **Prompt-driven routing is not automatic:** Relying on `@Planner` prompt text to pick tiers, retry, escalate, and distinguish routine vs. critical reviews fails in practice and stalls on `approval-gated` escalations.

### Design Goal

Decouple **Role (capabilities + behavior)** from **Model Pool (`[[roles.models]]`)** and pair it with a **server-driven 3-tier orchestration loop** so that a single abstraction delivers:

- **Clear 3-tier model semantics:**
  - **`light` (Hydrogen / Sonnet):** fast, low-cost execution for well-specified mechanical slices backed by automated checks/tests.
  - **`standard` (Opus / Neon):** architecture/design planning, routine diff reviews, and first-line escalation.
  - **`heavy` (Carbon / Astra):** tricky/ambiguous problems, stubborn escalations, and critical cross-family reviews.
- **Zero role duplication** (`Coder`, `AltCoder`, `LightCoder` collapse into one `@Coder` with multiple model bindings).
- **Multi-family roles** (e.g., Claude + Gemini + OpenAI/Codex bindings under the same role).
- **Server-driven automatic orchestration:** `Planner (standard) → Slice Contract → pre-light checkpoint & slice-fresh Coder (light) → server-enforced Gate 0 checks → auto-rollback & escalation (standard → heavy) → routine Reviewer (standard) / critical cold Reviewer (heavy)`.
- **Quota-aware selection & failover** driven by existing `state.provider_quotas`, while preserving prompt-cache locality via warm-session affinity (with slice-fresh isolation for `light`).
- **Automatic cross-family `@Reviewer` selection** based on the model families that authored changes in the thread.
- **100% backward compatibility** with existing single-model `.args0/config.toml` files and remote runners.

### Explicit Non-Goals (v1)

- **Not replacing roles with opaque auto-routing:** Explicit roles remain first-class. Cold independent `@Reviewer` / `@Referee` isolation and `research` persona discipline (`@Proposer` / `@Runner` / `@Referee`) stay structurally enforced.
- **No blind pre-planning LLM classifier:** Tier selection happens *after* planning (when `@Planner` has read the codebase and produced a concrete `#ID` spec) and is corrected at runtime via deterministic checks and escalation caps.
- **No cross-provider KV cache migration:** ACP harnesses (`agy`, `claude-agent-acp`, `codex-acp`) own separate sessions and caches; cache efficiency is preserved by **warm-session affinity** rather than mid-turn provider hopping.
- **No per-binding capability escalation:** Permissions always live on `Role`, never on individual model bindings (`SEC-6`).

---

## 2. Core Data Model (`args0-core`)

### 2.1 `ModelTier` & `RoleModelBinding`

Add to `crates/args0-core/src/models.rs`:

```rust
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ModelTier {
    /// 2nd-tier implementation workhorses (e.g., Hydrogen, Sonnet) for well-specified slices backed by checks/tests.
    Light,
    /// Design/planning, routine slice review, and first-line escalation (e.g., Opus, Neon).
    #[default]
    Standard,
    /// Tricky/exploratory problems, stubborn escalations, and critical/adversarial reviews (e.g., Carbon, Astra).
    Heavy,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RoleModelBinding {
    /// Unique identifier within the parent role (ASCII alphanumeric, `-`, `_`, max 48 chars).
    pub id: String,
    pub provider: AcpProvider,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub thinking_level: Option<String>,
    #[serde(default)]
    pub agent_mode: Option<String>,
    #[serde(default)]
    pub acp_config: HashMap<String, serde_json::Value>,
    /// Cost/capability tier used by tiered delegation and routing.
    #[serde(default)]
    pub tier: ModelTier,
    /// Optional explicit model family tag (e.g., "claude", "gemini", "openai").
    /// When omitted, inferred deterministically from `model` and `provider`.
    #[serde(default)]
    pub family: Option<String>,
    /// Optional `QuotaPool.pool_id` (or normalized pool label) when a provider exposes multiple pools.
    #[serde(default)]
    pub quota_pool: Option<String>,
    /// Optional per-binding override of `Role.runner_node`.
    #[serde(default)]
    pub runner_node: Option<String>,
    /// Lower value = higher preference within the same tier; ties preserve config array order.
    #[serde(default)]
    pub priority: i32,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional short hint surfaced to users and delegating roles (e.g., Planner).
    #[serde(default)]
    pub description: Option<String>,
}
```

### 2.2 Family Inference (`infer_model_family`)

When `binding.family` is `None`, infer a canonical lowercase family string deterministically:

1. Inspect `binding.model` (lowercase) first so multi-family providers like `agy` classify accurately:
   - Contains `claude`, `opus`, `sonnet`, or `haiku` → `"claude"`
   - Contains `gemini`, `neon`, `hydrogen`, `carbon`, or `argon` → `"gemini"`
   - Contains `gpt`, `codex`, `astra`, or starts with `o1`/`o3`/`o4` → `"openai"`
   - Contains `deepseek` → `"deepseek"`
   - Contains `qwen` → `"qwen"`
   - Contains `llama` → `"llama"`
2. Fall back to `binding.provider`:
   - `AcpProvider::ClaudeCode` → `"claude"`
   - `AcpProvider::Codex` → `"openai"`
   - `AcpProvider::Agy` → `"gemini"`
   - `AcpProvider::Custom(name)` → `name.to_ascii_lowercase()`

Users can always override with an explicit `family = "..."` on any binding.

### 2.3 Routing Policy Types

Add per-role (optional, defaulting to project-level defaults) routing configuration:

```rust
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum QuotaRoutingMode {
    /// Follow binding `priority` while healthy (< `soft_warn_percent`); once pressured,
    /// prefer the peer binding with the highest remaining quota headroom (or best pacing ratio).
    #[default]
    PriorityThenHeadroom,
    /// Rank by burn-rate pacing against `resets_at` (`remaining_fraction / remaining_window_fraction`),
    /// preferring abundant or about-to-reset pools over scarce long-window pools.
    PacingAware,
    /// Hybrid policy: spread usage across healthy pools in 10% headroom bands to preserve
    /// explicit model choice and absorb cross-project skew, hold back scarce pools
    /// (`pacing_ratio < 0.75`), and preferentially spend healthy expiring surplus near
    /// the end of a pool's longest window (stopping at `soft_warn_percent`).
    BalancedPacing,
    /// Always rank healthy bindings by remaining headroom (10% buckets to prevent oscillation).
    PreferHeadroom,
    /// Strictly follow `priority` until a pool is exhausted.
    StrictPriority,
    /// Ignore quota status completely when ranking bindings.
    IgnoreQuota,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CrossFamilyReviewPolicy {
    /// Prefer reviewer bindings whose family differs from thread author families;
    /// fall back to same family only if no healthy alternative exists.
    #[default]
    PreferDifferentFamily,
    /// Fail closed with an actionable error if no healthy cross-family binding is available.
    RequireDifferentFamily,
    /// Do not consider author families during reviewer selection.
    Disabled,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RoleRoutingPolicy {
    /// Default tier when a dispatch does not specify `tier` or `binding_id`.
    #[serde(default)]
    pub default_tier: ModelTier,
    #[serde(default)]
    pub quota_mode: QuotaRoutingMode,
    /// Used-percent threshold at which a pool is considered "pressured" (default: 85.0).
    #[serde(default = "default_soft_warn_pct")]
    pub soft_warn_percent: f64,
    /// Used-percent threshold at which a pool is treated as exhausted (default: 98.0).
    #[serde(default = "default_hard_block_pct")]
    pub hard_block_percent: f64,
    /// Age in seconds after which cached quota data is considered stale (default: 900).
    #[serde(default = "default_quota_stale_secs")]
    pub quota_stale_secs: u64,
    /// If every binding in the requested tier is exhausted/unavailable, fall back to an adjacent tier.
    #[serde(default = "default_true")]
    pub allow_tier_fallback_on_exhaustion: bool,
    /// Opt-in: downgrade `heavy` cold starts to `standard`/`light` when `heavy` is pressured (default: false).
    #[serde(default)]
    pub allow_tier_downgrade_under_pressure: bool,
    /// Auto-retry once on a fallback binding if an ACP turn fails with a quota/rate-limit error
    /// before producing any text, tool calls, or worktree diff (default: false).
    #[serde(default)]
    pub auto_failover_on_zero_progress_rate_limit: bool,
    /// Force `Light` bindings to start fresh for each new task slice and only `continue` for
    /// micro-fix retries within the same slice, preventing context drift (default: true).
    #[serde(default = "default_true")]
    pub slice_fresh_for_light: bool,
    /// Cross-family review policy (applied when `role_class == RoleClass::Reviewer`).
    #[serde(default)]
    pub cross_family_review: CrossFamilyReviewPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkflowConfig {
    /// Enable the server-driven 3-tier orchestration state machine (default: true when multi-tier roles exist).
    #[serde(default = "default_true")]
    pub auto_orchestrate: bool,
    /// Maximum automatic in-slice retries on `Light` before escalating (default: 1).
    #[serde(default = "default_one")]
    pub max_light_retries: usize,
    /// Automatically restore the pre-light worktree checkpoint when escalating after failed checks or scope violations (default: true).
    #[serde(default = "default_true")]
    pub auto_rollback_on_light_escalation: bool,
    /// Reject or auto-escalate `Light` edits that touch files outside the Slice Contract's `allowed_files` (default: true).
    #[serde(default = "default_true")]
    pub enforce_slice_file_fence: bool,
    /// Require at least one configured `[[checks]]` command before routing a slice to `Light` (default: true).
    #[serde(default = "default_true")]
    pub require_checks_for_light: bool,
    /// Diff-bloat multiplier over `SliceContract.expected_diff_lines` above which Gate 0 escalates `Light` to `Standard` (default: 2.5).
    #[serde(default = "default_max_light_bloat_ratio")]
    pub max_light_bloat_ratio: f64,
    /// Glob patterns that bypass `Light` directly to `Heavy` implementation and trigger critical `@Reviewer:heavy` review.
    #[serde(default)]
    pub critical_paths: Vec<String>,
    /// Diff line threshold above which a critical `@Reviewer:heavy` review is triggered automatically (default: 300).
    #[serde(default = "default_critical_diff_lines")]
    pub critical_diff_lines: usize,
    /// Diff file-count threshold above which a critical `@Reviewer:heavy` review is triggered automatically (default: 8).
    #[serde(default = "default_critical_diff_files")]
    pub critical_diff_files: usize,
}
```

### 2.4 Backward-Compatible Extensions to `Role`

On `Role` (`crates/args0-core/src/models.rs`):

- Keep existing top-level fields (`provider`, `model`, `thinking_level`, `agent_mode`, `acp_config`) intact for seamless deserialization of existing `.args0/config.toml` files.
- Add:
  - `#[serde(default, skip_serializing_if = "Vec::is_empty")] pub models: Vec<RoleModelBinding>`
  - `#[serde(default)] pub routing: RoleRoutingPolicy`
- Add two helper methods on `Role`:
  1. `Role::effective_bindings(&self) -> Vec<RoleModelBinding>`:
     - If `!self.models.is_empty()`, returns `self.models.clone()`.
     - Otherwise synthesizes a single binding `{ id: "default", provider: self.provider, model: self.model, thinking_level: self.thinking_level, agent_mode: self.agent_mode, acp_config: self.acp_config, tier: ModelTier::Standard, enabled: true, .. }`.
  2. `Role::materialize(&self, binding: &RoleModelBinding) -> Role`:
     - Clones `self` and populates top-level `provider`, `model`, `thinking_level`, `agent_mode`, `acp_config`, and `runner_node` (if `binding.runner_node.is_some()`) from `binding`.
     - Existing callers (`AcpSession::apply_role_config`, MCP capability checks, packet assembly, remote runner execution) continue operating on a materialized `Role` with minimal churn.
  3. `RoleModelBinding::config_signature(&self) -> String`:
     - Deterministic hash over `(provider, model, thinking_level, agent_mode, canonicalized acp_config)` used to detect when a live ACP session must be recycled after a binding edit.

### 2.5 Example `.args0/config.toml` (`dev` Profile)

```toml
project_name = "args0"
profile = "dev"
default_role = "Coder"
verify_role = "Reviewer"

[[checks]]
name = "cargo-test"
cmd = "cargo test --workspace"
required = true

[workflow]
auto_orchestrate = true
max_light_retries = 1
auto_rollback_on_light_escalation = true
enforce_slice_file_fence = true
require_checks_for_light = true
max_light_bloat_ratio = 2.5
critical_paths = ["crates/args0-server/src/auth.rs", "crates/args0-store/src/db.rs", "**/migrations/**"]
critical_diff_lines = 300
critical_diff_files = 8

[delegation]
policy = "approval-gated"
auto_approve_tiers = ["light"]
auto_approve_escalations = true
auto_approve_reviews = true
max_light_cycles = 2
max_role_pair_cycles = 3
max_depth = 3
max_chain_runs = 8
detect_cycles = true

[[roles]]
name = "Planner"
role_class = "worker"
default_mode = "continue"
git_policy = "review-gated"
can_record = true
can_search_records = true
can_delegate = true
standing_discipline = "Inspect the codebase carefully, clarify ambiguous tradeoffs with ask_user, and produce structured Slice Contracts (`args0-slice` JSON + #ID spec with exact files, symbols, invariants, 1-2 repo `exemplars` (`file:line`), `expected_diff_lines`, and test-first / `proptest` acceptance criteria)."

[roles.routing]
default_tier = "standard"
quota_mode = "priority-then-headroom"

[[roles.models]]
id = "neon"
tier = "standard"
family = "gemini"
provider = "agy"
model = "gemini-4-neon"
thinking_level = "medium"
agent_mode = "auto"
priority = 0

[[roles.models]]
id = "opus"
tier = "standard"
family = "claude"
provider = "claude-code"
model = "opus"
thinking_level = "medium"
agent_mode = "auto"
priority = 1

[[roles.models]]
id = "carbon"
tier = "heavy"
family = "gemini"
provider = "agy"
model = "gemini-4-carbon"
thinking_level = "high"
agent_mode = "auto"
priority = 0
description = "Optional heavy planning tier for tricky architecture"

[[roles]]
name = "Coder"
role_class = "worker"
default_mode = "continue"
git_policy = "review-gated"
can_record = true
can_search_records = true
can_delegate = true
standing_discipline = "Implement clean, idiomatic changes in the shared thread worktree within the Slice Contract's allowed files. Write or update tests, never relax tests or commit to main, and call `request_escalation` immediately if the spec contradicts code or invariants are unclear."

[roles.routing]
default_tier = "light"
quota_mode = "priority-then-headroom"
slice_fresh_for_light = true

[[roles.models]]
id = "hydrogen"
tier = "light"
family = "gemini"
provider = "agy"
model = "gemini-4-hydrogen"
thinking_level = "medium"
agent_mode = "auto"
priority = 0
description = "2nd-tier executor for well-specified slices with [[checks]]"

[[roles.models]]
id = "sonnet"
tier = "light"
family = "claude"
provider = "claude-code"
model = "sonnet"
thinking_level = "medium"
agent_mode = "auto"
priority = 1
description = "Cross-family 2nd-tier executor"

[[roles.models]]
id = "opus"
tier = "standard"
family = "claude"
provider = "claude-code"
model = "opus"
thinking_level = "medium"
agent_mode = "auto"
priority = 0
description = "First-line escalation & medium-complexity implementation"

[[roles.models]]
id = "neon"
tier = "standard"
family = "gemini"
provider = "agy"
model = "gemini-4-neon"
thinking_level = "medium"
agent_mode = "auto"
priority = 1
description = "Cross-family standard peer"

[[roles.models]]
id = "carbon"
tier = "heavy"
family = "gemini"
provider = "agy"
model = "gemini-4-carbon"
thinking_level = "high"
agent_mode = "auto"
priority = 0
description = "Tricky problems, subtle concurrency/security invariants, stubborn escalations"

[[roles.models]]
id = "astra"
tier = "heavy"
family = "openai"
provider = "codex"
model = "gpt-6.3-astra"
priority = 1
description = "Cross-family heavy fallback"

[[roles]]
name = "Reviewer"
role_class = "reviewer"
default_mode = "fresh"
git_policy = "scratch"
want_verdict = true
verdict_schema = "code-review"
can_record = true
can_search_records = false
can_delegate = false
standing_discipline = "Act as a cold, independent senior code reviewer in the isolated scratch snapshot. On routine (`standard`) reviews, check both correctness and taste/simplification (repo idioms, unnecessary abstractions, diff bloat); on critical (`heavy`) reviews, perform adversarial correctness, concurrency, and security verification."

[roles.routing]
default_tier = "standard"
cross_family_review = "prefer-different-family"

[[roles.models]]
id = "opus"
tier = "standard"
family = "claude"
provider = "claude-code"
model = "opus"
thinking_level = "medium"
priority = 0
description = "Routine slice review"

[[roles.models]]
id = "neon"
tier = "standard"
family = "gemini"
provider = "agy"
model = "gemini-4-neon"
thinking_level = "medium"
priority = 1
description = "Routine slice review (cross-family peer)"

[[roles.models]]
id = "astra"
tier = "heavy"
family = "openai"
provider = "codex"
model = "gpt-6.3-astra"
priority = 0
description = "Critical/adversarial pre-merge & high-risk review"

[[roles.models]]
id = "carbon"
tier = "heavy"
family = "gemini"
provider = "agy"
model = "gemini-4-carbon"
thinking_level = "high"
priority = 1
description = "Critical/adversarial cross-family fallback"
```

*(Note: `profile = "research"` uses the exact same schema for `@Proposer`, `@Runner`, and multi-family cold `@Referee`.)*

---

## 3. Deterministic Binding Selection Algorithm

Binding resolution lives in a pure, side-effect-free function (e.g., `args0_core::routing::resolve_role_binding` or `args0_server::routing::resolve_role_binding`) so every precedence rule is exhaustively unit-testable without spawning ACP subprocesses.

### 3.1 Inputs & Output

```rust
pub struct RouteRequest {
    pub explicit_binding_id: Option<String>,
    pub requested_tier: Option<ModelTier>,
    pub effective_mode: SessionMode,
    /// Optional slice identifier for slice-fresh `Light` session isolation.
    pub slice_id: Option<String>,
    /// True when dispatching a brand-new slice rather than an in-slice retry.
    pub is_new_slice: bool,
    /// Warm sessions currently available for `(conversation_id, role.name)`, ordered most-recently-used first.
    pub warm_bindings: Vec<WarmBindingInfo>,
    /// Families that authored recent worker turns/diffs in this thread (for Reviewer roles).
    pub author_families: Vec<String>,
    pub now_ms: i64,
}

pub enum SelectionReason {
    ExplicitBinding,
    WarmSessionAffinity,
    RequestedTier,
    DefaultPriority,
    QuotaHeadroom,
    QuotaFailover,
    CrossFamilyReview,
    TierFallback,
}

pub struct ResolvedBinding {
    pub binding: RoleModelBinding,
    pub effective_family: String,
    pub quota_health: BindingQuotaHealth,
    pub selection_reason: SelectionReason,
    pub warnings: Vec<String>,
    pub refresh_quota_providers: Vec<String>,
}
```

### 3.2 Quota Pool Matching & Health Evaluation

`args0` already stores `HashMap<String, ProviderQuota>` in `HubServices::provider_quotas` (`crates/args0-server/src/state.rs`), populated by ACP `quota/status`, `agy usage --json` (`crates/args0-acp/src/client.rs`), and live `AcpEvent::QuotaStatusUpdate` notifications (`crates/args0-server/src/dispatch.rs`).

For each enabled `binding`:

1. **Availability check:** Check whether `binding.provider` is available (configured binary exists / catalog available). Unavailable bindings are marked `Ineligible(ProviderUnavailable)`.
2. **Pool matching** against `provider_quotas.get(binding.provider.as_str())`:
   - If quota is unsupported or not yet fetched (`!q.supported || !q.fetched || q.pools.is_empty()`): health is `Unknown` (fail-open; never block dispatch solely because a provider lacks a quota API).
   - If `binding.quota_pool` is explicitly set: match `pool.pool_id` (case-insensitive), then slugified `pool.label`.
   - Else if `q.pools.len() == 1`: match that single account pool.
   - Else (`q.pools.len() > 1` without explicit `quota_pool`): attempt deterministic token match of `binding.model` / `effective_family` against `pool_id` and `label`; if ambiguous, treat health as `Unknown` (fail-open rather than accidentally blocking on an unrelated pool) and attach an advisory warning in Role Studio.
3. **Meter aggregation & staleness handling:**
   - Check `q.updated_at_ms`: if `now_ms - updated_at_ms > policy.quota_stale_secs * 1000`, add `binding.provider` to `refresh_quota_providers` (triggering a non-blocking background refresh).
   - **Reset-time guard:** If every exceeded meter in the pool has a parseable RFC-3339 `resets_at` timestamp strictly earlier than `now_ms`, do **not** treat the stale snapshot as `Exhausted`—downgrade it to `Unknown` and queue a background refresh so a provider is never permanently locked out after its window resets.
   - Otherwise:
     - `Exhausted` if `pool.state == Some("exhausted")` OR any non-expired meter has `status == Some("exceeded")` OR `used_percent >= policy.hard_block_percent`.
     - `Pressured` if any meter has `status == Some("warning")` OR `used_percent >= policy.soft_warn_percent`.
     - `Healthy` otherwise.
   - For headroom ranking, compute a primary pressure score prioritizing tighter rolling windows (`PT5H` > `P1D` > `P7D` > `P1M`, matching `quota_window_sort_rank` in `crates/args0-acp/src/client.rs`), bounded below by the maximum `used_percent` across all meters in the pool.
   - **Reset-time pacing ratio (when `window` and RFC-3339 `resets_at` are present):**
     - For each meter with a known window duration $W$ (`PT5H`, `P1D`, `P7D`, `P1M`) and future `resets_at`:
       - `remaining_fraction = ((100.0 - used_percent).clamp(0.0, 100.0)) / 100.0`
       - `remaining_window_fraction = ((resets_at_ms - now_ms) as f64 / W_ms as f64).clamp(0.01, 1.0)`
       - `pacing_ratio = remaining_fraction / remaining_window_fraction`
     - `pacing_ratio >= 1.0` indicates on-pace or abundant capacity (e.g., 15% left with 5% of the window remaining → `3.0`, "use it before reset"); `pacing_ratio < 1.0` indicates burning faster than replenishment (e.g., 45% left with 95% of a 7-day window remaining → `0.47`, scarce).
     - The pool's effective `pacing_ratio` is `min(pacing_ratio)` across its valid meters (the tightest bottleneck window governs scarcity). When `window` or `resets_at` is absent, pacing falls back cleanly to `used_percent`.

### 3.3 Resolution Precedence

Evaluate strictly in this order:

1. **Step 1 — Explicit `binding_id` override:**
   - Look up `explicit_binding_id` (case-insensitive) in `role.effective_bindings()`.
   - Reject with a clear error if unknown, disabled, or provider unavailable.
   - If its quota health is `Exhausted`, do **not** silently swap models behind the user's back: return an error naming the exhausted pool and `resets_at` (with suggested alternative binding IDs), unless the caller explicitly passes `allow_failover = true`.
   - Otherwise select it (`SelectionReason::ExplicitBinding`).
2. **Step 2 — Warm-Session Affinity (KV Cache Protection vs. `Light` Slice Isolation):**
   - Applies only when `effective_mode == SessionMode::Continue` and `role.role_class != RoleClass::Reviewer`.
   - **Cache-TTL expiry guard:** Warm affinity applies only while the session is still within the provider's prompt-cache TTL (`now_ms - warm.last_turn_finished_at_ms <= cache_ttl_ms`; see [token-hygiene.md](token-hygiene.md)). Once expired, the session is treated as cold so routing can freely select a cheaper tier or healthier quota pool with zero cache penalty.
   - Search `warm_bindings` (most-recently-used first) for a matching enabled, available binding:
     - If `requested_tier` is `None`: accept the most recent warm binding for this role.
     - If `requested_tier` is `Some(tier)`: accept the most recent warm binding with `binding.tier == tier`.
   - **Slice-fresh rule for `Light`:** If `policy.slice_fresh_for_light` is `true` and the matched warm binding has `tier == ModelTier::Light`, warm affinity applies **only** when `!request.is_new_slice` and `request.slice_id.is_some()` matching `warm.last_slice_id`. A new slice forces a fresh `Light` session so accumulated thread context never degrades 2nd-tier coding accuracy.
   - If found and its quota health is **not** `Exhausted` (note: `Pressured` still keeps warm affinity because re-using a warm prompt cache costs far fewer tokens than cold-starting a new model):
     - Select it (`SelectionReason::WarmSessionAffinity`).
   - If the warm binding *is* `Exhausted`, record a failover warning and continue to Step 3.
3. **Step 3 — Candidate Tier Selection & Cross-Family Filtering:**
   - Target tier = `requested_tier.unwrap_or(policy.default_tier)`.
   - Collect all enabled, available, non-exhausted bindings in the target tier.
   - *(Optional pressure downgrade)* If `requested_tier.is_none()` and `policy.allow_tier_downgrade_under_pressure` is `true` and every candidate in `Heavy` is `Pressured`, include `Standard` / `Light` healthy candidates with a warning.
   - **Cross-family review filter** (when `role.role_class == RoleClass::Reviewer` and `policy.cross_family_review != Disabled` and `!author_families.is_empty()`):
     - Partition candidates into `cross_family` (`!author_families.contains(effective_family)`) and `same_family`.
     - If `!cross_family.is_empty()`: keep only `cross_family` (reason becomes `CrossFamilyReview` when it overrides a higher-priority same-family binding).
     - Else if `policy.cross_family_review == RequireDifferentFamily`: fail closed with an actionable error listing `author_families` and explaining why every alternative family binding was skipped.
     - Else (`PreferDifferentFamily`): keep `same_family` and append a clear warning.
4. **Step 4 — Quota-Aware Ranking within Candidates (via `RouteScorer`):**
   - Rank eligible candidates via the active `RouteScorer` (Section 7). The v1 `DeterministicScorer` sorts according to `policy.quota_mode`:
     - `PriorityThenHeadroom` *(default)*: `(is_pressured, if is_pressured { headroom_bucket_10pct } else { 0 }, priority, config_index)`. Keeps the user's preferred #1 binding completely stable while healthy, and smoothly shifts to the healthiest peer once #1 reaches `soft_warn_percent` (or when `pacing_ratio < 0.75` if pacing metadata is available).
     - `PacingAware`: `(is_pressured, -pacing_bucket, headroom_bucket_10pct, priority, config_index)` where `pacing_bucket` quantizes `pacing_ratio` (e.g., `0.25`-wide buckets, unknown treated as `1.0`), preferring abundant or soon-to-reset pools over scarce long-window pools without oscillating on tiny noise.
     - `BalancedPacing`: `(is_pressured, !has_expiring_surplus, -expiring_bucket, headroom_bucket_10pct, priority, config_index)` where `is_pressured` includes `pacing_ratio < 0.75` and `has_expiring_surplus` activates only when the pool is healthy and its longest known window is in its final 25% with `ratio >= 2.0`. Balances pools in 10% headroom bands mid-week while still spending expiring weekly surplus before reset (stopping at `soft_warn_percent`).
     - `PreferHeadroom`: `(is_pressured, headroom_bucket_10pct, priority, config_index)` where `headroom_bucket_10pct = (used_percent / 10.0).floor() as i32` (unknown treated as `5`). Bucketing avoids ping-ponging on tiny 1–2% differences.
     - `StrictPriority`: `(is_pressured, priority, config_index)`.
     - `IgnoreQuota`: `(priority, config_index)`.
5. **Step 5 — Adjacent-Tier Fallback (When Target Tier Is Empty):**
   - If no healthy candidate exists in the target tier and `policy.allow_tier_fallback_on_exhaustion` is `true`, repeat Steps 3–4 across adjacent tiers in deterministic order:
     - `Heavy` → `Standard` → `Light`
     - `Standard` → `Heavy` → `Light`
     - `Light` → `Standard` → `Heavy`
   - Mark `SelectionReason::TierFallback` (or `QuotaFailover` if an active pool was exhausted) and attach a warning describing the fallback.
   - If still empty, return a structured error listing each binding and why it was ineligible (disabled / unavailable / exhausted + `resets_at`).

### 3.4 Mid-Run Rate-Limit Failure Handling

- **Zero-progress failure** (ACP turn errors with quota/rate-limit before any assistant text, tool call, or worktree tree change):
  - Trigger background `probe_provider_quota` for that provider and record a short transient cooldown (e.g., 60s) on the binding in memory.
  - If `auto_failover_on_zero_progress_rate_limit == true`, re-run `resolve_role_binding` excluding the failed binding and retry once automatically.
- **Partial-progress failure** (worktree edits or tool calls already occurred):
  - Never silently retry on a different model. Surface the failure in the Stream with a one-click **"Continue with `@Coder · <fallback>`"** action pre-populated with `#ID` references.

---

## 4. Server-Driven 3-Tier Workflow, Slice Contracts & Execution Hygiene

### 4.1 Automatic Orchestration State Machine (`args0-server`)

Instead of relying on `@Planner` prompt text to manually route, retry, escalate, and choose review depth, `args0-server` drives the loop deterministically via a per-thread workflow state machine (`[workflow]` in `.args0/config.toml`):

```
User task
   │
   ▼
@Planner (standard: Opus / Neon)
   ├─ Inspects repo, clarifies tradeoffs via `ask_user`
   ├─ Emits structured Slice Contract(s) (`args0-slice` JSON + #ID spec)
   └─ Optional test-first: writes failing test skeleton before implementation
   │
   ▼
[Server Triage — deterministic, zero LLM guesswork]
   ├─ slice_kind == "tricky" OR touches `critical_paths` OR (!has_checks && require_checks_for_light)
   │     └─► Skip `light` → dispatch directly to @Coder:heavy (Carbon / Astra)
   ├─ slice_kind == "craft" (API/data-model design, UI/UX ergonomics, refactoring for clarity)
   │     └─► Skip `light` → dispatch directly to @Coder:standard (Opus / Neon)
   └─ slice_kind == "mechanical" (bounded files + [[checks]] oracle + repo exemplars)
         │
         ▼
   1. Server records pre-light git checkpoint (`git write-tree` on thread worktree)
   2. @Coder:light (Hydrogen / Sonnet, slice-fresh session) executes Slice Contract
         │
         ▼
   [Server-Enforced Gate 0 & Guardrails]
   ├─ Server runs required `[[checks]]` automatically (test-first `proptest` invariants,
   │  idiom/complexity lints like `clippy`, and optional `kani`/`loom` harnesses on `critical_paths`)
   ├─ Server checks sloppiness proxies: `allowed_files` fence, unplanned new files/abstractions,
   │  test-weakening heuristics, and diff bloat (`actual_diff_lines > expected_diff_lines * max_light_bloat_ratio`)
   └─ Checks if worker called `request_escalation`
         │
         ├─ Passed & in-scope ──────────────────────────────┐
         ├─ In-scope check fail & retries < max_light_retries (1)
         │     └─► Auto-retry once on same warm `light` slice session with stderr
         └─ Retry failed / out-of-scope / diff bloat / test-weakened / `request_escalation`
               │
               ▼
         [Auto-Rollback + Tier Escalation]
         ├─ If Gate 0 failed or scope violated (and `auto_rollback_on_light_escalation = true`):
         │     Restore worktree to pre-light checkpoint (no polluted diff)
         └─ Escalate: `light` → `standard` (Opus/Neon) → `heavy` (Carbon/Astra)
               │                                            │
               └────────────────────────────────────────────┘
                                 │
                                 ▼
   [Server Review Router — Routine + Taste vs. Critical]
   ├─ Routine slice (checks green, no escalation, below diff thresholds, not critical_paths):
   │     └─► @Reviewer:standard (Opus / Neon, cold cross-family: correctness + taste/simplification)
   │           └─ Taste/simplification rejection (checks already green):
   │                 └─► NEVER retry on `light` — escalate directly to @Coder:standard (Opus / Neon)
   │                     for a 1-turn polish/simplification pass keeping the passing diff (no rollback)
   └─ Critical / Pre-Merge (touches `critical_paths`, diff > `critical_diff_lines`/`files`,
      any slice escalated, or `risk == "high"`):
         └─► @Reviewer:heavy (Carbon / Astra, cold cross-family)
```

> **Taste Baseline via `.args0/memory.md` / `AGENTS.md`:** `args0` already injects `.args0/memory.md` and `AGENTS.md` into the cache-stable system prefix (`DESIGN.md`). Keeping a concise list of repo-wide taste rules, forbidden anti-patterns, and golden exemplars there raises `light`'s baseline across every slice at zero extra per-turn wiring cost.

### 4.2 Structured Slice Contract (`SliceContract`)

Free-form prose specs force 2nd-tier models to infer hidden invariants and conventions. `@Planner` emits a fenced `args0-slice` JSON block (stored alongside the `#ID` message) that `args0-server` parses and enforces:

```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SliceContract {
    pub slice_id: String,
    pub goal: String,
    /// "mechanical" (bounded plumbing -> Light) | "craft" (API/design/refactor -> Standard) | "tricky" (concurrency/security/ambiguous -> Heavy)
    pub slice_kind: SliceKind,
    /// "low" | "normal" | "high"
    pub risk: SliceRisk,
    /// Exact files (or narrow globs) @Coder:light is permitted to modify.
    pub allowed_files: Vec<String>,
    /// Exact types, signatures, helper functions, and invariants that must hold.
    pub symbols_and_invariants: Vec<String>,
    /// 1-2 concrete `file:line` repo exemplars whose style and structure `light` should mirror.
    #[serde(default)]
    pub exemplars: Vec<String>,
    /// Expected diff size in lines; Gate 0 flags bloat above `expected_diff_lines * max_light_bloat_ratio`.
    #[serde(default)]
    pub expected_diff_lines: Option<usize>,
    /// Required [[checks]] names or test commands that define done.
    pub acceptance_checks: Vec<String>,
    /// Optional property-based (`proptest`) or bounded model-checking (`kani`) invariants enforced by [[checks]].
    #[serde(default)]
    pub formal_invariants: Vec<String>,
    #[serde(default)]
    pub test_first_notes: Option<String>,
    #[serde(default)]
    pub max_light_retries: Option<usize>,
}
```

### 4.3 Structured Worker Bailout (`request_escalation` MCP Tool)

2nd-tier models guess and write plausible-looking broken code when they hit a spec contradiction without an explicit exit ramp. `args0-server` exposes `request_escalation` to `Light` and `Standard` workers (even when `can_delegate = false`):

```json
{
  "reason": "SessionPool keys are (String, String) in state.rs, contradicting the spec's 3-tuple assumption",
  "category": "spec_contradiction | missing_context | complex_invariant | blocked",
  "suggested_tier": "standard | heavy",
  "revert_worktree": true
}
```

Calling `request_escalation` cleanly terminates the `light` turn, optionally triggers the pre-light checkpoint rollback, and hands the exact `reason` + `SliceContract` to the next tier (`Standard` or `Heavy`) without waiting for human approval when `auto_approve_escalations = true`.

### 4.4 `DelegationProposal` & MCP `delegate_to_role` Extensions

- **`crates/args0-core/src/interaction.rs` (`DelegationProposal`):**
  - Add `#[serde(default)] pub tier: Option<ModelTier>`
  - Add `#[serde(default)] pub binding_id: Option<String>`
- **`crates/args0-server/src/delegation.rs` (`DelegationProposalPatch`):**
  - Add `tier` and `binding_id` so humans approving an approval-gated delegation in `DelegationCard` can override the tier or exact model before approving.
- **`crates/args0-server/src/mcp.rs` (`delegate_to_role` tool schema):**
  - Add optional properties:
    - `"tier": { "type": "string", "enum": ["light", "standard", "heavy"] }`
    - `"binding_id": { "type": "string", "description": "Optional explicit model binding ID within target_role" }`
  - Dynamically annotate the tool description (or system context roster summary) with each delegatable role's available tiers and short descriptions (e.g., `@Coder (tiers: light [hydrogen], standard [neon-orch], heavy [opus])`) so delegating agents know what tiers exist without hardcoded prompts.

### 4.5 Compact Check & Cycle Telemetry in `await_result`

Extend the `await_result: true` return object in `crates/args0-server/src/delegation.rs` (around lines 594–608):

```json
{
  "status": "completed",
  "target_role": "Coder",
  "invocation_id": 42,
  "child_message_id": 43,
  "content": "...",
  "verdict": null,
  "diff_summary": { "files": ["..."], "additions": 48, "deletions": 12 },
  "checks_summary": {
    "configured": true,
    "ready": true,
    "fresh_passed": ["cargo-test", "web-build"],
    "failed": [],
    "stale": [],
    "missing": []
  },
  "resolved_binding": {
    "binding_id": "hydrogen",
    "provider": "agy",
    "model": "gemini-4-hydrogen",
    "tier": "light",
    "family": "gemini",
    "selection_reason": "requested-tier"
  },
  "cycle_count": 1,
  "max_light_cycles": 2,
  "delegation_depth": 1,
  "cold_reviewer_enforced": false
}
```

Including `checks_summary` (computed from `CheckManager` against the post-child `tree_sha` when checks are configured on local worktrees) lets `@Planner` verify Gate 0 immediately with zero extra tool calls, and `cycle_count` lets it see when it should escalate instead of looping.

### 4.6 Scoped Auto-Delegation & Escalation Guardrails

Extend `DelegationConfig` (`crates/args0-core/src/config.rs`):

```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DelegationConfig {
    #[serde(default)]
    pub policy: DelegationPolicy,
    /// Tiers that may auto-dispatch without human approval even when `policy = "approval-gated"`.
    /// Default empty (preserves existing approval-gated behavior unless opted in).
    /// Note: never bypasses cold-reviewer enforcement, depth/chain caps, or cycle detection.
    #[serde(default)]
    pub auto_approve_tiers: Vec<ModelTier>,
    /// Allow server-driven tier escalations (`light` -> `standard` -> `heavy`) to dispatch without stalling for approval.
    #[serde(default)]
    pub auto_approve_escalations: bool,
    /// Allow routine and critical `@Reviewer` dispatches from the workflow state machine without manual approval.
    #[serde(default)]
    pub auto_approve_reviews: bool,
    /// Maximum `ModelTier::Light` delegations to the same role within one delegation chain (default: 2).
    /// 0 disables the cap.
    #[serde(default = "default_max_light_cycles")]
    pub max_light_cycles: usize,
    #[serde(default = "default_max_delegation_depth")]
    pub max_depth: usize,
    #[serde(default = "default_max_chain_runs")]
    pub max_chain_runs: usize,
    #[serde(default)]
    pub max_chain_tokens: Option<u64>,
    #[serde(default = "default_true")]
    pub detect_cycles: bool,
}
```

- When `workflow.auto_orchestrate` is enabled and a `ModelTier::Light` slice exceeds `workflow.max_light_retries` (or `max_light_cycles`), the server automatically transitions to `ModelTier::Standard` (or `ModelTier::Heavy`) rather than only returning a rejection error. When manual delegation hits `max_light_cycles` outside an orchestrated slice, `validate_delegation` returns a structured error advising escalation.
- Delegated results that nobody awaited are delivered back to the requesting role as an `[args0 delegation result]` follow-up message, so loops such as Coder -> Reviewer -> Coder run without a human relaying results. `max_role_pair_cycles` (default 3, 0 disables) bounds them: once two roles have delegated to each other that many times (either direction, any models) since the last human message in the thread, further agent-initiated delegations between them are rejected with an error telling the agent to summarize and ask the user. It is counted per conversation, not per chain, because each delivered result starts a new chain; a new human message resets it. Human-approved pending delegations are not re-checked.
- `auto_approve_tiers`, `auto_approve_escalations`, and `auto_approve_reviews` never bypass cold-reviewer enforcement, `max_depth`, `max_chain_runs`, `max_chain_tokens`, or `detect_cycles`.

---

## 5. Session Pooling, Storage, Queue & Remote Runner Semantics

### 5.1 Session Pool Keying (`crates/args0-server/src/state.rs` & `dispatch.rs`)

Currently `SessionPool` keys slots by `(conversation_id, role_lower)`, and `acquire_or_spawn_session` checks only `is_alive()`, `worktree_path == wt_path`, and `mcp_matches`.

With multi-model roles, **different bindings of the same role MUST NOT share or clobber one another's ACP subprocess**:

- Change `SessionPool::slots` key to `(String, String, String)` = `(conversation_id, role_lower, binding_id_lower)`.
- Add `binding_id: String`, `config_signature: String`, and `last_used_at_ms: i64` to `LiveSessionEntry`.
- In `acquire_or_spawn_session` (`crates/args0-server/src/dispatch.rs`), require `live.config_signature == resolved.binding.config_signature()` in addition to existing checks; otherwise close and respawn cleanly.
- Add `SessionPool::warm_bindings_for_role(conversation_id, role) -> Vec<WarmBindingInfo>` returning live bindings sorted by `last_used_at_ms DESC` (without locking individual sessions).
- Update session reset helpers:
  - `reset_session(conversation_id, role, binding_id: Option<&str>)`: resets either the specific binding or all bindings for `(conversation_id, role)`.
  - `update_roles` (`crates/args0-server/src/api.rs`): diff bindings by `(role_name, binding_id, config_signature)` so editing `@Coder[light]` does **not** reset a warm `@Coder[heavy]` session.

### 5.2 SQLite Schema Migrations (`crates/args0-store/src/db.rs`)

1. **`agent_sessions` table migration (idempotent):**
   - Current primary key: `PRIMARY KEY (conversation_id, role)`.
   - Migrate to `PRIMARY KEY (conversation_id, role, binding_id)` with columns:
     `(conversation_id, role, binding_id, provider, model, acp_session_id, worktree_path, updated_at)`.
   - Existing rows migrate cleanly with `binding_id = 'default'` and `model = NULL`.
   - Add `Store::list_agent_sessions(conversation_id, role) -> Vec<SavedAgentSession>` ordered by `updated_at DESC` so warm-session affinity also survives hub restarts when ACP `session/load` is supported.
2. **`token_ledger` table additive columns:**
   - Add nullable columns via `ALTER TABLE` (idempotent):
     - `binding_id TEXT`
     - `tier TEXT`
     - `family TEXT`
     - `selection_reason TEXT`
   - Extend `TokenMetricsDashboard` with `by_binding: Vec<BindingTokenStats>` (grouped by `(role, binding_id, tier, provider, model)`) so users can empirically compare `light` vs `standard` vs `heavy` cache hit rates and cost-equivalent USD.
3. **Author-family lookup for cross-family `@Reviewer`:**
   - Add `Store::recent_thread_author_families(conversation_id, limit) -> Vec<String>` reading `meta_json.family` (or inferring from `meta_json.provider`/`model`) on recent non-reviewer `Result` messages that produced a `diff_blob` (since the latest passing reviewer verdict or conversation start).
4. **Message metadata & `ActiveRunView`:**
   - Add `binding_id`, `tier`, `family`, `selection_reason`, and `routing_warnings` to `ActiveRunView` (`crates/args0-server/src/state.rs`) and result message `meta_json` (`crates/args0-server/src/dispatch.rs`).

### 5.3 Per-Thread Queue & Mid-Turn Injection (`thread_queue.rs` & `dispatch.rs`)

- Add `#[serde(skip_serializing_if = "Option::is_none")] pub tier: Option<ModelTier>` and `#[serde(skip_serializing_if = "Option::is_none")] pub binding_id: Option<String>` to `QueuedMessage` (`crates/args0-server/src/thread_queue.rs`).
- Update `classify_injection` (`crates/args0-server/src/dispatch.rs`):
  - If a queued message specifies an explicit `binding_id` or `tier` that does **not** match the running turn's resolved `binding_id` / `tier`, return `Injection::Block` so the message waits and executes on the requested model as its own turn instead of being injected mid-turn into the wrong model.

### 5.4 Remote `RunnerNode` Compatibility (`runner/protocol.rs` & `runner/daemon.rs`)

- Binding resolution always happens on the **hub** (which owns `provider_quotas`, `Store`, and thread provenance).
- The hub materializes `req.role` from the selected `RoleModelBinding` and attaches `#[serde(default)] pub binding_id: Option<String>` to `RunnerDispatchRequest` (`crates/args0-server/src/runner/protocol.rs`).
- `runner/daemon.rs` uses `(req.conversation_id, req.role.name, req.binding_id.as_deref().unwrap_or("default"))` as its `SessionPool` slot key. Older runner daemons ignore the optional field safely.

---

## 6. Syntax, API & UI/UX Surface

### 6.1 Optional Inline Mention Syntax (`crates/args0-core/src/parser.rs`)

Plain `@Coder` continues to work identically (invoking the resolver with warm-session affinity and default tier). Add optional inline selectors on leading role tokens only:

- **Tier selector:** `@Coder:light fix unit tests` or `@Coder:heavy: debug race condition`
  - Unambiguous rule: only `:light`, `:standard`, or `:heavy` immediately attached to `@Role` (before any trailing punctuation `:`) parses as a tier override. Trailing `@Coder: fix tests` continues to parse as role `Coder` with `tier = None` (preserving existing colon-terminator behavior).
- **Binding selector:** `@Coder[opus] debug race` or `@Coder[hydrogen]: update docs`
  - Bracketed `[binding_id]` immediately attached to `@Role` parses as `explicit_binding_id = Some(binding_id)`.

Extend `ParsedInput` with structured role targets (`Vec<ParsedRoleTarget { role, tier, binding_id }>`) while keeping `roles: Vec<String>` (or helper projection) backward-compatible.

### 6.2 HTTP & WebSocket Contracts (`crates/args0-server/src/api.rs`)

- **WebSocket `ClientEvent::Dispatch`:** add optional `tier: Option<ModelTier>` and `binding_id: Option<String>`.
- **WebSocket `ClientEvent::ResetSession`:** add optional `binding_id: Option<String>` (omit to reset all bindings for that role).
- **`PUT /api/roles` validation:**
  - Validate every `binding.id` (non-empty, safe slug, unique case-insensitively within the role).
  - When `role.models` is non-empty, require at least one `enabled == true` binding.
  - Validate `binding.runner_node` (if set) via `validate_runner_id`.
  - Validate `soft_warn_percent` / `hard_block_percent` bounds (`0.0 <= soft <= hard <= 100.0`).
- **Optional read-only preview endpoint (`POST /api/roles/preview-route`):**
  - Auth-gated under the same middleware as `/api/roles` (`SEC-1` / `SEC-2`).
  - Given `{ conversation_id, role, tier?, binding_id?, mode? }`, runs `resolve_role_binding` read-only and returns `{ binding_id, provider, model, tier, family, selection_reason, quota_health, warnings }` so the composer can display an accurate live preview pill (`@Coder · Auto → hydrogen`) before dispatch.

### 6.3 Web UI Updates (`web/src/`)

1. **Role Studio (`web/src/components/RoleStudio.tsx`):**
   - Replace single provider/model fields with an ordered **Model Pool** section per role card (with a single-row compact layout when a role only has 1 model so simple setups stay clean).
   - Each binding row provides: Binding ID, Provider, Model (from `ProviderCatalog`), Tier (`light` / `standard` / `heavy`), Family (auto-inferred placeholder with manual override), Quota Pool selector (populated from `provider_quotas[provider].pools` with a live mini quota meter), Thinking/Mode overrides, Priority reorder, and Enable toggle.
   - Collapsible **Routing Policy** box per role (`default_tier`, `quota_mode`, `soft_warn_percent` / `hard_block_percent`, `allow_tier_fallback_on_exhaustion`, and `cross_family_review` for `Reviewer` roles).
2. **Composer (`web/src/App.tsx`):**
   - Next to the `@Role` chip, show a compact **Model/Tier selector** defaulting to `Auto` (displaying the previewed binding + warm dot + quota health dot, e.g., `Auto · hydrogen`). Clicking lets the user pin a tier (`Light` / `Standard` / `Heavy`) or exact binding for that turn.
3. **Stream, RunCard & DelegationCard (`RunCard.tsx`, `DelegationCard.tsx`):**
   - Render a subtle binding pill on each run/message header (e.g., `@Coder · hydrogen · light`) with a hover tooltip showing `selection_reason` and any failover/cross-family warnings.
   - In `DelegationCard`, display the proposed `tier` / `binding_id` and allow editing them before clicking **Approve**.
4. **Optimizer / Telemetry Panel (`OptimizerPanel.tsx`):**
   - Add a **By Role & Tier / Binding** breakdown table showing runs, cache-hit %, input/output/cached tokens, and cost-equivalent USD to validate the actual savings of `light` vs `heavy` bindings.

---

## 7. Pluggable `RouteScorer` Seam & Future User-Level Learned Routing

Formally, routing across models, tiers, warm caches, and rolling quota buckets is a **Contextual Bandit with Knapsacks (CBwK)** problem with switching costs. While v1 ships with a transparent, deterministic heuristic (zero cold-start regret, zero ML dependencies), baking **two lightweight seams** into v1 makes it straightforward to evolve toward a learned, **unified user-level** router later without changing config schemas or breaking invariants.

### 7.1 Hard Invariants vs. Pluggable `RouteScorer`

The resolver cleanly separates **hard constraints** (always enforced deterministically by `args0-server`) from **candidate ranking**:

- **Always deterministic (never overridden by a scorer):**
  - Provider availability and enabled flags.
  - Exhausted-pool exclusion (and `resets_at` staleness guard).
  - Explicit `binding_id` overrides.
  - `SEC-6` capability boundaries, cold-reviewer `Fresh` + `Scratch` isolation, and `RequireDifferentFamily` enforcement.
  - `max_light_cycles`, `max_depth`, `max_chain_runs`, and `max_chain_tokens`.
- **Pluggable ranking (`RouteScorer` trait):**
  - Receives the already-filtered eligible candidate list plus compact numeric/enum context features and returns a ranked ordering + scalar scores / selection propensities.
  - **v1 default:** `DeterministicScorer` (`PriorityThenHeadroom`, `PacingAware`, `PreferHeadroom`, `StrictPriority`, `IgnoreQuota`).
  - **Future v2 / plugin:** `LearnedUserScorer` (built-in lightweight pure-Rust Bayesian bandit, or external plugin mirroring `ExternalOptimizer` in `DESIGN.md`).

### 7.2 Factorized Learning & Unified User-Level Hierarchical Model

To stay sample-efficient and avoid overfitting small single-repo histories, a future learned scorer **factorizes** what is known analytically from what must be learned:

1. **Computed analytically (not learned from scratch):**
   - **Quota shadow prices ($\lambda_k$):** derived directly from `used_percent`, `window`, and `pacing_ratio` (`resets_at`) across the user's shared account pools.
   - **Cache switching cost ($d$):** derived from warm-session context size and cached-token discount.
   - **Relative unit cost ($C_a$):** tracked directly from `token_ledger` moving averages.
2. **Learned online from real outcomes:**
   - $p_\theta(\text{success} \mid x, a)$ — probability that binding/tier $a$ clears `[[checks]]` and `@Reviewer` within $\le 1$ cycle on task context $x$ (plus expected turn count $\hat{T}(x, a)$).

#### Why User-Level Multi-Project Pooling Is the Right Scope

- **Shared subscriptions:** `agy`, `claude-code`, and `codex` quota pools belong to the **user**, not a single repo—heavy burn in Project A directly constrains Project B.
- **Solves small-$N$ locally:** Pooling across all of a user's projects hosted on their machine (`~/.local/share/args0/`) multiplies sample count 5–10× while keeping all data 100% local (`SEC-8`).
- **3-level hierarchical partial pooling:**

$$\theta_{\text{user}} \;\longrightarrow\; \theta_{\text{stack / profile}} \;\longrightarrow\; \delta_{\text{project}}$$

  - **$\theta_{\text{user}}$ (user-wide base):** captures model-tier reliability, current provider quality, and the user's own spec/review discipline across all repos.
  - **$\theta_{\text{stack / profile}}$ (stack & persona offset):** captures structural oracle differences (e.g., strongly typed Rust/TS repos with `[[checks]]` vs. untyped scripts or `research` experiments).
  - **$\delta_{\text{project}}$ (per-project residual):** initializes to `0` on brand-new repos (**zero cold start**) and adapts smoothly once local observations accumulate.
  - **Exponential forgetting ($\gamma \approx 0.95$):** downweights older runs so model upgrades automatically propagate across every project of that user.
  - **Model class:** discounted Bayesian logistic regression / Thompson Sampling (~100 lines of pure Rust, zero ML runtime dependencies).

#### Project-Invariant, `SEC-8`-Safe Feature Vector ($x$)

Features fed to a unified user model MUST be **strictly structural, numeric, or enum**—never raw prompts, code, or file paths:

- Stack/language flags (`rust`, `ts`, `python`, `go`, ...) and `profile` (`dev` | `research`).
- Verification oracle strength (`has_required_checks`, `check_count`).
- Task geometry (`ref_count`, `spec_chars_bucket`, `is_followup`, `warm_cache_tokens_bucket`, `delegation_depth`).
- User-wide quota state (`used_percent`, `pacing_ratio`, active concurrent runs across projects on the daemon).

### 7.3 Counterfactual-Ready Decision Logging (v1 Telemetry Hook)

To enable **offline counterfactual replay and null-testing** against the deterministic baseline before ever activating a learned policy live, v1 logs a compact `routing_decision` object in message `meta_json` (and optionally mirrors its numeric/enum rollup to a local user-level store at `~/.local/share/args0/router_telemetry.db`):

```json
{
  "decision_id": "uuid",
  "project_id": "opaque-project-hash",
  "role": "Coder",
  "chosen_binding_id": "hydrogen",
  "selection_reason": "requested-tier",
  "propensity": 1.0,
  "features": {
    "profile": "dev",
    "stacks": ["rust", "node"],
    "has_required_checks": true,
    "ref_count": 2,
    "spec_chars_bucket": "medium",
    "is_followup": false,
    "warm_cache_tokens_bucket": "none"
  },
  "candidates": [
    { "binding_id": "hydrogen", "tier": "light", "family": "gemini", "used_percent": 18.0, "pacing_ratio": 1.6, "warm": false, "eligible": true },
    { "binding_id": "opus", "tier": "heavy", "family": "claude", "used_percent": 62.0, "pacing_ratio": 0.72, "warm": false, "eligible": true }
  ]
}
```

When the turn (and any subsequent `[[checks]]` / `@Reviewer` verdict in the same chain) settles, its outcome (`checks_ready`, `reviewer_verdict`, `retry_cycles`, `total_tokens`, `cached_tokens`, `cost_equivalent_usd`) joins onto `decision_id`.

---

## 8. Security & Invariant Alignment (`SECURITY.md`)

| Invariant | How This Spec Preserves It |
| :--- | :--- |
| **`SEC-1` / `SEC-2`** | `PUT /api/roles`, `POST /api/roles/preview-route`, and updated WS `dispatch` remain inside the existing default-deny auth and `Host`/`Origin` allowlist middleware. |
| **`SEC-5`** | Warm-session lookups (`SessionPool`, `agent_sessions`) and recent author-family queries are strictly scoped to the target project's `AppState`/`Store` and `conversation_id`. Any user-level `router_telemetry.db` stores strictly opaque `project_id` hashes and numeric/enum routing telemetry—never exposing one project's files, messages, or conversations through another project's API. |
| **`SEC-6`** | Capabilities (`can_delegate`, `can_record`, `kernel_access`, `may_git_commit()`) and cold-reviewer invariants (`SessionMode::Fresh`, `GitPolicy::Scratch`, zero parent history) live strictly on `Role`, never on `RoleModelBinding`, and cannot be bypassed by any `RouteScorer`. Pre-light worktree checkpoints/rollbacks operate strictly inside the thread worktree (never `main`, never `git push`); `request_escalation` cannot elevate role permissions; and `auto_approve_escalations` / `auto_approve_reviews` remain bounded by `max_depth`, `max_chain_runs`, `max_chain_tokens`, and `detect_cycles`. |
| **`SEC-8`** | Only numeric/enum analytics (`tier`, `family`, `pacing_ratio`, token counts, cache hit rates, verdict enums) are stored in user-level rollups or eligible for hosted telemetry; prompts, file paths, binding env/config secrets, and diffs stay local/E2EE. |

---

## 9. Phased Implementation Plan & Verification

Implementation should proceed in four core v1 phases, plus an optional post-v1 learned-routing phase:

### Phase 1 — Core Schema, Backward Compat & Session Keying
- Add `ModelTier`, `RoleModelBinding`, `RoleRoutingPolicy`, `infer_model_family`, `Role::effective_bindings`, `Role::materialize`, and `config_signature` in `args0-core`.
- Migrate `agent_sessions` to `(conversation_id, role, binding_id)` and add nullable `binding_id`/`tier`/`family`/`selection_reason` columns to `token_ledger` in `args0-store`.
- Update `SessionPool` keying in `args0-server` (`state.rs`, `dispatch.rs`, `runner/protocol.rs`, `runner/daemon.rs`, `api.rs`).
- **Verification:** Legacy `.args0/config.toml` round-trip tests; SQLite upgrade migration test from existing `agent_sessions`/`token_ledger` schema; live session isolation test proving two bindings of `@Coder` keep independent ACP sessions without clobbering.

### Phase 2 — Quota-Aware, Pacing-Aware & Cross-Family Resolver
- Implement pure `resolve_role_binding` with the `RouteScorer` trait seam (`DeterministicScorer`), warm-session affinity, quota-pool matching, `resets_at` staleness guard & `pacing_ratio`, `QuotaRoutingMode` ranking, tier fallback, and cross-family `@Reviewer` filtering.
- Wire resolver into `dispatch.rs`, `ActiveRunView`, message `meta_json` (including compact `routing_decision` candidate telemetry), and `ThreadQueue` injection classification.
- **Verification:** Deterministic unit test matrix covering explicit override, warm-session affinity over pressured pools, failover on exhausted pool, stale `resets_at` recovery, `pacing_ratio` comparison (short about-to-reset vs. scarce 7-day window), unknown-quota fail-open, cross-family `PreferDifferentFamily` vs `RequireDifferentFamily`, and mid-turn injection blocking when tier/binding overrides differ.

### Phase 3 — Server-Driven 3-Tier Workflow, Slice Contracts & Execution Hygiene
- **3a (Contracts, Guardrails & Inline Syntax):**
  - Add `WorkflowConfig` (`[workflow]`), `SliceContract` (`args0-slice` JSON parser/validator), and `request_escalation` MCP tool (available to `Light`/`Standard` workers even when `can_delegate = false`).
  - Add `tier` and `binding_id` to `DelegationProposal`, `DelegationProposalPatch`, and `delegate_to_role` MCP tool schema; dynamically list role tiers/descriptions.
  - Add `auto_approve_tiers`, `auto_approve_escalations`, `auto_approve_reviews`, and `max_light_cycles` guardrails in `DelegationConfig` and `validate_delegation`.
  - Enforce `slice_fresh_for_light` in `resolve_role_binding`, and add `@Role:tier` and `@Role[binding]` parsing in `args0-core/src/parser.rs`.
- **3b (Orchestration State Machine, Checkpoints & 2-Level Review):**
  - Implement the server-side workflow state machine: deterministic triage (`critical_paths` / `tricky` / missing-checks bypass to `Standard`/`Heavy`), pre-light git tree checkpoint & auto-rollback on failed `Light` escalation, server-enforced Gate 0 (`[[checks]]` + `allowed_files` fence + test-weakening check), automatic `Light → Standard → Heavy` escalation, and automatic `@Reviewer:standard` (routine) vs. `@Reviewer:heavy` (critical/pre-merge) dispatch.
  - Include `checks_summary`, `resolved_binding`, and `cycle_count` in `await_result` responses.
- **Verification:**
  - `SliceContract` validation (`slice_kind`, `exemplars`, `expected_diff_lines`, `formal_invariants`), `allowed_files` fence violation, and Gate 0 diff-bloat escalation (`expected_diff_lines * max_light_bloat_ratio`) tests; `craft` slice routing tests verifying direct dispatch to `Standard` without touching `Light`; pre-light checkpoint & rollback tests verifying clean worktree restoration on `Light` check failure; taste-rejection routing tests verifying `@Reviewer:standard` taste failures escalate directly to `@Coder:standard` without rolling back a passing diff or retrying on `Light`; `request_escalation` bailout tests; slice-fresh `Light` session isolation tests (new `slice_id` forces fresh, retry reuses warm); deterministic triage & critical-review trigger tests (`critical_paths`, diff thresholds, escalated slice); `SEC-6` capability/cold-reviewer preservation; and parser regression tests (`@Coder: msg` vs `@Coder:light msg` vs `@Coder[opus]: msg`).

### Phase 4 — Role Studio, Composer & Telemetry UI
- Add TypeScript types (`web/src/types.ts`) and optional `POST /api/roles/preview-route` endpoint.
- Build Model Pool editor + Quota Pool linking in `RoleStudio.tsx`, Composer tier/binding selector in `App.tsx`, binding/reason badges in `RunCard.tsx` and `DelegationCard.tsx`, and per-tier metrics in `OptimizerPanel.tsx`.
- Provide an optional one-click migration helper (or preset update) to fold duplicate worker roles like `AltCoder`/`LightCoder` into `@Coder`'s model pool cleanly.
- **Verification:** Frontend unit tests (`pnpm --dir web test` + `pnpm --dir web build`) and end-to-end server + UI verification on an isolated preview fixture repository.

### Phase 5 (Post-v1 / Experimental) — User-Level Multi-Project Telemetry & Learned `RouteScorer`
- Mirror numeric/enum `routing_decision` + settled outcome tuples from all local projects into `~/.local/share/args0/router_telemetry.db` (strictly `SEC-5`/`SEC-8` compliant).
- Add an offline replay/null-test CLI (`args0 router eval`) comparing candidate scoring policies against the logged deterministic baseline across the user's multi-project history.
- Implement an opt-in hierarchical Bayesian `LearnedUserScorer` ($\theta_{\text{user}} \to \theta_{\text{stack/profile}} \to \delta_{\text{project}}$ with forgetting factor $\gamma$ and Thompson Sampling) behind the existing `RouteScorer` trait.
- **Verification:** Synthetic bandit/non-stationarity simulations, offline replay regression tests proving zero leakage of prompts/paths (`SEC-8`), and live A/B/shadow mode comparison before opt-in activation.

---

## 10. Open Decisions to Confirm Before Phase 1

1. **Default `quota_mode`:** Recommended default is `priority-then-headroom` (stay on binding #1 while `< 85%` and on-pace, then prefer highest headroom) vs. `pacing-aware` (always rank by burn-rate vs. `resets_at`) vs. `prefer-headroom`.
2. **Scoped auto-delegation granularity:** Should auto-approval in `approval-gated` mode be configured by tier (`auto_approve_tiers = ["light"]`) or by explicit `(from_role -> target_role, tier)` rules?
3. **Inline dispatch syntax:** Confirm whether `@Coder:light` and `@Coder[opus]` should both be supported in prompt text, or whether tier/binding selection should live purely in the UI composer pill and `delegate_to_role`.
4. **Zero-progress rate-limit auto-failover:** Recommended default is `false` (opt-in per role) so quota switches are never surprising unless enabled. Should it default to `true` for multi-binding worker roles?
5. **User-level telemetry mirror in v1:** Should mirroring numeric/enum `routing_decision` rollups to local `~/.local/share/args0/router_telemetry.db` be enabled by default (local-only, zero network) so Phase 5 data starts accumulating early, or opt-in?
6. **Rollback policy on `light` escalation:** Recommended default is `true` (`auto_rollback_on_light_escalation = true` restores the pre-light checkpoint when Gate 0 checks fail or `allowed_files` is violated, keeping the diff only if checks passed) vs. always keeping the partial diff.
7. **Critical review thresholds:** Confirm defaults (`critical_diff_lines = 300`, `critical_diff_files = 8`, and auto-triggering `@Reviewer:heavy` whenever any slice escalated during execution).
