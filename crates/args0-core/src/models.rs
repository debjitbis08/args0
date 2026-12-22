use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum AcpProvider {
    Agy,
    ClaudeCode,
    Codex,
    Custom(String),
}

impl AcpProvider {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Agy => "agy",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Custom(name) => name.as_str(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SessionMode {
    Fresh,
    Continue,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RoleClass {
    Worker,
    Reviewer,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum WorktreeScope {
    /// All worker roles in the same thread share one worktree (`thread-<conv_id>`).
    #[default]
    Thread,
    /// Each worker role gets its own isolated worktree (`<conv_id>-<role>`).
    Role,
}

/// Optional per-role default lease mode in a shared `WorktreeScope::Thread` worktree.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DefaultLeaseMode {
    /// Infer from turn context (`ReadOnly` for `/plan` or reviewers, `ScopedWrite` when
    /// `write_paths` is set, `ExclusiveWrite` otherwise).
    #[default]
    Auto,
    /// Runs under a shared `ReadOnly` lease unless `write_paths` is explicitly provided.
    ReadOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum GitPolicy {
    /// Agents edit in isolated worktrees; human approves & commits after review.
    ReviewGated,
    /// Agents may commit experiment code to isolated `args0/<thread>` branches.
    BranchAuto,
    /// Agents commit to a separate managed workspace repo (leaving target repo clean).
    WorkspaceRepo,
    /// Read-only repo view + ephemeral scratch dir (default for cold reviewers).
    Scratch,
}

impl Default for GitPolicy {
    fn default() -> Self {
        Self::ReviewGated
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DelegationPolicy {
    /// Human reviews/approves/edits proposed handoffs before dispatch.
    #[default]
    ApprovalGated,
    /// Automatically dispatches valid delegations within depth/cycle/token bounds.
    Auto,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum McpTransport {
    /// Injects an `args0 mcp-bridge` stdio command per ACP session.
    #[default]
    Stdio,
    /// Uses an authenticated loopback HTTP MCP endpoint when the agent supports it.
    Http,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum MessageKind {
    Note,
    Cell,
    Invocation,
    Result,
    Record,
    Citation,
    Knowledge,
    Artifact,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum WorkspaceProfile {
    Research,
    Dev,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum VerdictSchema {
    Research,
    CodeReview,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum VerdictKind {
    Confirmed,
    Artifact,
    NeedsThisNull,
    Inconclusive,
    Approve,
    RequestChanges,
    NeedsTests,
    Comment,
}

impl VerdictKind {
    pub fn is_passing(&self) -> bool {
        matches!(self, Self::Confirmed | Self::Approve)
    }

    pub fn is_code_review(&self) -> bool {
        matches!(
            self,
            Self::Approve | Self::RequestChanges | Self::NeedsTests | Self::Comment
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewFinding {
    #[serde(default = "default_finding_severity")]
    pub severity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub message: String,
}

fn default_finding_severity() -> String {
    "major".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewCheckResult {
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Verdict {
    pub verdict: VerdictKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<VerdictSchema>,
    #[serde(default)]
    pub null_test: String,
    #[serde(default)]
    pub null_result: String,
    #[serde(default)]
    pub evidence: String,
    #[serde(default)]
    pub reasoning: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks_run: Vec<ReviewCheckResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<ReviewFinding>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub risks: String,
}

impl Verdict {
    pub fn effective_schema(&self) -> VerdictSchema {
        if let Some(s) = self.schema {
            return s;
        }
        if self.verdict.is_code_review()
            || !self.summary.trim().is_empty()
            || !self.findings.is_empty()
            || !self.checks_run.is_empty()
            || !self.risks.trim().is_empty()
        {
            VerdictSchema::CodeReview
        } else {
            VerdictSchema::Research
        }
    }
}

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

impl ModelTier {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Standard => "standard",
            Self::Heavy => "heavy",
        }
    }
}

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

fn default_soft_warn_pct() -> f64 {
    85.0
}

fn default_hard_block_pct() -> f64 {
    98.0
}

fn default_quota_stale_secs() -> u64 {
    900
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
    /// Allow a binding whose primary plan pool is exhausted to continue using an available
    /// sibling credit/extra-usage pool on the same provider, ranked below non-overflow peers (default: true).
    #[serde(default = "default_true")]
    pub allow_credit_overflow: bool,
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

impl Default for RoleRoutingPolicy {
    fn default() -> Self {
        Self {
            default_tier: ModelTier::Standard,
            quota_mode: QuotaRoutingMode::PriorityThenHeadroom,
            soft_warn_percent: default_soft_warn_pct(),
            hard_block_percent: default_hard_block_pct(),
            quota_stale_secs: default_quota_stale_secs(),
            allow_tier_fallback_on_exhaustion: true,
            allow_credit_overflow: true,
            allow_tier_downgrade_under_pressure: false,
            auto_failover_on_zero_progress_rate_limit: false,
            slice_fresh_for_light: true,
            cross_family_review: CrossFamilyReviewPolicy::PreferDifferentFamily,
        }
    }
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

/// Infer a canonical lowercase model family string from `model` and `provider`.
pub fn infer_model_family(provider: &AcpProvider, model: Option<&str>) -> String {
    if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = m.to_ascii_lowercase();
        if lower.contains("claude")
            || lower.contains("opus")
            || lower.contains("sonnet")
            || lower.contains("haiku")
        {
            return "claude".to_string();
        }
        if lower.contains("gemini")
            || lower.contains("neon")
            || lower.contains("hydrogen")
            || lower.contains("carbon")
            || lower.contains("argon")
        {
            return "gemini".to_string();
        }
        if lower.contains("gpt")
            || lower.contains("codex")
            || lower.contains("astra")
            || lower.starts_with("o1")
            || lower.starts_with("o3")
            || lower.starts_with("o4")
        {
            return "openai".to_string();
        }
        if lower.contains("deepseek") {
            return "deepseek".to_string();
        }
        if lower.contains("qwen") {
            return "qwen".to_string();
        }
        if lower.contains("llama") {
            return "llama".to_string();
        }
        if lower.contains("nemotron") {
            return "nvidia".to_string();
        }
        if lower.contains("mistral")
            || lower.contains("devstral")
            || lower.contains("codestral")
            || lower.contains("mixtral")
        {
            return "mistral".to_string();
        }
        if lower.contains("kimi") || lower.contains("moonshot") {
            return "moonshot".to_string();
        }
        if lower.contains("glm") {
            return "glm".to_string();
        }
        if lower.contains("minimax") {
            return "minimax".to_string();
        }
    }
    match provider {
        AcpProvider::ClaudeCode => "claude".to_string(),
        AcpProvider::Codex => "openai".to_string(),
        AcpProvider::Agy => "gemini".to_string(),
        AcpProvider::Custom(name) => name.to_ascii_lowercase(),
    }
}

/// Validate a `RoleModelBinding::id`: trimmed, non-empty, max 48 chars, ASCII alphanumeric / `-` / `_`.
pub fn validate_binding_id(id: &str) -> Result<String, String> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return Err("binding id cannot be empty".to_string());
    }
    if trimmed.len() > 48 {
        return Err(format!(
            "binding id `{trimmed}` exceeds maximum length of 48 characters"
        ));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "binding id `{trimmed}` may only contain ASCII alphanumeric characters, `-`, or `_`"
        ));
    }
    Ok(trimmed.to_string())
}

fn canonicalize_json_value(v: &serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Object(map) => {
            let mut sorted = BTreeMap::new();
            for (k, val) in map {
                sorted.insert(k.clone(), canonicalize_json_value(val));
            }
            let out: serde_json::Map<String, serde_json::Value> = sorted.into_iter().collect();
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(canonicalize_json_value).collect())
        }
        other => other.clone(),
    }
}

/// Controls how spawned ACP workers inherit ambient user-level CLI plugins,
/// skills, and external MCP servers.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ToolIsolationMode {
    /// Inherit all user-level CLI plugins, skills, and MCP servers (legacy behavior).
    Inherit,
    /// Drop user-level plugins/skills/MCPs; keep project-local config (e.g. CLAUDE.md, .mcp.json) + args0 MCP.
    #[default]
    ProjectOnly,
    /// Only built-in agent tools + args0 MCP (no user or project-level plugins/MCPs).
    Strict,
}

impl ToolIsolationMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ToolIsolationMode::Inherit => "inherit",
            ToolIsolationMode::ProjectOnly => "project-only",
            ToolIsolationMode::Strict => "strict",
        }
    }
}

/// Per-project default or per-role override for ambient MCP/skill isolation.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolIsolationConfig {
    #[serde(default)]
    pub mode: ToolIsolationMode,
    /// External MCP server names to keep enabled even under `project-only` or `strict`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_mcp_servers: Vec<String>,
    /// Optional provider tool names to explicitly disallow.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disallowed_tools: Vec<String>,
}

impl ToolIsolationConfig {
    /// Canonical JSON representation (trimmed, sorted, deduplicated lists) for signature hashing.
    pub fn canonical_json(&self) -> serde_json::Value {
        let mut allow: Vec<String> = self
            .allow_mcp_servers
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        allow.sort();
        allow.dedup();
        let mut disallow: Vec<String> = self
            .disallowed_tools
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        disallow.sort();
        disallow.dedup();
        serde_json::json!({
            "mode": self.mode.as_str(),
            "allow_mcp_servers": allow,
            "disallowed_tools": disallow,
        })
    }
}

fn execution_config_signature(
    provider: &AcpProvider,
    model: Option<&str>,
    thinking_level: Option<&str>,
    agent_mode: Option<&str>,
    acp_config: &HashMap<String, serde_json::Value>,
    tool_isolation: Option<&ToolIsolationConfig>,
) -> String {
    let mut sorted_acp = BTreeMap::new();
    for (k, v) in acp_config {
        sorted_acp.insert(k.clone(), canonicalize_json_value(v));
    }
    let mut payload = serde_json::json!({
        "provider": provider.as_str(),
        "model": model,
        "thinking_level": thinking_level,
        "agent_mode": agent_mode,
        "acp_config": sorted_acp,
    });
    if let Some(iso) = tool_isolation {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("tool_isolation".to_string(), iso.canonical_json());
        }
    }
    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    hex::encode(digest)
}

impl RoleModelBinding {
    pub fn effective_family(&self) -> String {
        self.family
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| infer_model_family(&self.provider, self.model.as_deref()))
    }

    /// Deterministic SHA-256 hex digest over `(provider, model, thinking_level, agent_mode, canonical acp_config)`.
    pub fn config_signature(&self) -> String {
        execution_config_signature(
            &self.provider,
            self.model.as_deref(),
            self.thinking_level.as_deref(),
            self.agent_mode.as_deref(),
            &self.acp_config,
            None,
        )
    }
}

fn default_acp_provider() -> AcpProvider {
    AcpProvider::Agy
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Role {
    pub name: String,
    #[serde(default = "default_acp_provider")]
    pub provider: AcpProvider,
    /// Optional model ID passed to the ACP agent (`session/set_config_option` / `session/set_model`).
    #[serde(default)]
    pub model: Option<String>,
    /// Optional thinking/reasoning level value (e.g., from ACP `thought_level` config option).
    #[serde(default)]
    pub thinking_level: Option<String>,
    /// Optional ACP mode ID (e.g., from ACP `mode` config option or `session/set_mode`).
    #[serde(default)]
    pub agent_mode: Option<String>,
    /// Additional ACP `session/set_config_option` overrides keyed by `configId`.
    #[serde(default)]
    pub acp_config: HashMap<String, serde_json::Value>,
    #[serde(default = "default_role_class")]
    pub role_class: RoleClass,
    #[serde(default = "default_session_mode")]
    pub default_mode: SessionMode,
    #[serde(default)]
    pub git_policy: GitPolicy,
    /// Optional per-role override of project `worktree_scope` (`thread` vs `role`).
    #[serde(default)]
    pub worktree_scope: Option<WorktreeScope>,
    /// Optional per-role default lease mode when operating in a shared thread worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_lease: Option<DefaultLeaseMode>,
    #[serde(default = "default_true")]
    pub kernel_access: bool,
    #[serde(default)]
    pub want_verdict: bool,
    #[serde(default)]
    pub verdict_schema: Option<VerdictSchema>,
    #[serde(default)]
    pub can_record: bool,
    #[serde(default)]
    pub can_search_records: bool,
    #[serde(default)]
    pub can_delegate: bool,
    /// Optional per-role override of `AcpConfig::auto_approve_permissions`.
    #[serde(default)]
    pub auto_approve_permissions: Option<bool>,
    /// Optional target RunnerNode ID (`None` or `"local"` executes on the hub).
    #[serde(default)]
    pub runner_node: Option<String>,
    #[serde(default)]
    pub standing_discipline: String,
    /// Instruction packs (by name) appended after the discipline; see `crate::packs`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packs: Vec<String>,
    /// Optional per-role override of `AcpConfig::tool_isolation`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_isolation: Option<ToolIsolationConfig>,
    /// Multi-model binding pool; when empty, `effective_bindings()` synthesizes `"default"` from top-level fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<RoleModelBinding>,
    /// Per-role routing policy for multi-model selection and failover.
    #[serde(default)]
    pub routing: RoleRoutingPolicy,
    /// Optional explicit review strategy. Takes precedence over group allocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_strategy: Option<ReviewStrategy>,
}

/// How an isolated reviewer's optional hints are selected. Strategies only change
/// the hint card; the live diff, task constraints and checks are identical.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReviewStrategy {
    /// Existing diff-ranked entry points.
    #[default]
    Current,
    /// Changed contracts, error paths and deleted behaviour.
    Correctness,
    /// Unchanged consumers of changed identifiers, defaults, serialization, tests.
    Impact,
    /// No ranked locations, history or suggested investigation order.
    Independent,
}

/// A reviewer's position among the reviewers of one invocation, in declared order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSlot {
    pub index: usize,
    pub size: usize,
}

impl ReviewStrategy {
    const GROUP_ORDER: [Self; 3] = [Self::Correctness, Self::Impact, Self::Independent];

    /// Explicit override first; then, when allocation is enabled, declared group
    /// order (never completion order); otherwise `Current`. A reviewer without
    /// a group of two or more gets `Correctness` under allocation.
    pub fn resolve(explicit: Option<Self>, allocation: bool, slot: Option<ReviewSlot>) -> Self {
        if let Some(strategy) = explicit {
            return strategy;
        }
        if !allocation {
            return Self::Current;
        }
        match slot {
            Some(slot) if slot.size >= 2 => Self::GROUP_ORDER[slot.index % Self::GROUP_ORDER.len()],
            _ => Self::Correctness,
        }
    }

    /// Whether a lone correctness reviewer should also get a bounded impact summary.
    pub fn wants_impact_summary(self, slot: Option<ReviewSlot>) -> bool {
        self == Self::Correctness && slot.is_none_or(|slot| slot.size < 2)
    }
}

impl Role {
    /// Whether the role may use the guarded MCP `git_commit` tool. Reviewers and
    /// scratch-policy roles never commit; the hub additionally checks the turn's
    /// effective policy and refuses protected branches.
    pub fn may_git_commit(&self) -> bool {
        self.role_class != RoleClass::Reviewer && self.git_policy != GitPolicy::Scratch
    }

    pub fn effective_worktree_scope(&self, project_default: WorktreeScope) -> WorktreeScope {
        self.worktree_scope.unwrap_or(project_default)
    }

    pub fn effective_verdict_schema(&self, profile: Option<WorkspaceProfile>) -> VerdictSchema {
        if let Some(schema) = self.verdict_schema {
            return schema;
        }
        match profile {
            Some(WorkspaceProfile::Dev) => VerdictSchema::CodeReview,
            Some(WorkspaceProfile::Research) | None => VerdictSchema::Research,
        }
    }

    /// Return the configured model bindings, or synthesize a single `"default"` binding
    /// from the legacy top-level fields when `models` is empty.
    pub fn effective_bindings(&self) -> Vec<RoleModelBinding> {
        if !self.models.is_empty() {
            return self.models.clone();
        }
        vec![RoleModelBinding {
            id: "default".to_string(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            thinking_level: self.thinking_level.clone(),
            agent_mode: self.agent_mode.clone(),
            acp_config: self.acp_config.clone(),
            tier: ModelTier::Standard,
            family: None,
            quota_pool: None,
            runner_node: None,
            priority: 0,
            enabled: true,
            description: None,
        }]
    }

    /// Return the first enabled binding (or first binding overall) from `effective_bindings()`.
    pub fn default_binding(&self) -> RoleModelBinding {
        let bindings = self.effective_bindings();
        bindings
            .iter()
            .find(|b| b.enabled)
            .cloned()
            .unwrap_or_else(|| bindings.into_iter().next().expect("at least one binding"))
    }

    /// Materialize a `Role` with top-level execution fields populated from `binding`,
    /// preserving all capability and discipline fields (`SEC-6`).
    ///
    /// When `binding.thinking_level` or `binding.agent_mode` is unset and `binding.provider`
    /// matches `self.provider`, falls back to the role-level default.
    pub fn materialize(&self, binding: &RoleModelBinding) -> Role {
        let same_provider = binding.provider == self.provider;
        let mut out = self.clone();
        out.provider = binding.provider.clone();
        out.model = binding.model.clone();
        out.thinking_level = binding
            .thinking_level
            .clone()
            .or_else(|| same_provider.then(|| self.thinking_level.clone()).flatten());
        out.agent_mode = binding
            .agent_mode
            .clone()
            .or_else(|| same_provider.then(|| self.agent_mode.clone()).flatten());
        out.acp_config = binding.acp_config.clone();
        if let Some(ref node) = binding.runner_node {
            out.runner_node = Some(node.clone());
        }
        out
    }

    /// Effective tool isolation policy for this role, falling back to `project_default`.
    pub fn effective_tool_isolation(
        &self,
        project_default: &ToolIsolationConfig,
    ) -> ToolIsolationConfig {
        self.tool_isolation
            .clone()
            .unwrap_or_else(|| project_default.clone())
    }

    /// Deterministic SHA-256 signature of the effective execution config produced by `materialize(binding)`.
    pub fn materialized_config_signature(&self, binding: &RoleModelBinding) -> String {
        let mat = self.materialize(binding);
        execution_config_signature(
            &mat.provider,
            mat.model.as_deref(),
            mat.thinking_level.as_deref(),
            mat.agent_mode.as_deref(),
            &mat.acp_config,
            mat.tool_isolation.as_ref(),
        )
    }

    /// Deterministic SHA-256 signature including the resolved project/role `ToolIsolationConfig`.
    pub fn materialized_config_signature_with_isolation(
        &self,
        binding: &RoleModelBinding,
        project_default: &ToolIsolationConfig,
    ) -> String {
        let mat = self.materialize(binding);
        let iso = mat.effective_tool_isolation(project_default);
        execution_config_signature(
            &mat.provider,
            mat.model.as_deref(),
            mat.thinking_level.as_deref(),
            mat.agent_mode.as_deref(),
            &mat.acp_config,
            Some(&iso),
        )
    }

    /// Compare role-level identity, capability, and discipline fields (excluding `models` and `routing`,
    /// and excluding legacy top-level model fields when both roles use `models`).
    pub fn role_behavior_key_eq(&self, other: &Role) -> bool {
        let same_behavior = self.name.eq_ignore_ascii_case(&other.name)
            && self.role_class == other.role_class
            && self.default_mode == other.default_mode
            && self.git_policy == other.git_policy
            && self.worktree_scope == other.worktree_scope
            && self.default_lease == other.default_lease
            && self.kernel_access == other.kernel_access
            && self.want_verdict == other.want_verdict
            && self.verdict_schema == other.verdict_schema
            && self.can_record == other.can_record
            && self.can_search_records == other.can_search_records
            && self.can_delegate == other.can_delegate
            && self.auto_approve_permissions == other.auto_approve_permissions
            && self.runner_node == other.runner_node
            && self.standing_discipline == other.standing_discipline
            && self.packs == other.packs
            && self
                .tool_isolation
                .as_ref()
                .map(ToolIsolationConfig::canonical_json)
                == other
                    .tool_isolation
                    .as_ref()
                    .map(ToolIsolationConfig::canonical_json);
        if !same_behavior {
            return false;
        }
        // If either uses legacy single-model mode, also check if legacy mode switched to/from multi-model.
        if self.models.is_empty() != other.models.is_empty() {
            return false;
        }
        true
    }
}

fn default_role_class() -> RoleClass {
    RoleClass::Worker
}

fn default_session_mode() -> SessionMode {
    SessionMode::Continue
}

fn default_true() -> bool {
    true
}

/// Maximum allowed size for an image attachment (10 MiB).
pub const MAX_IMAGE_ATTACHMENT_BYTES: u64 = 10 * 1024 * 1024;
/// Maximum allowed size for a document attachment (20 MiB).
pub const MAX_DOCUMENT_ATTACHMENT_BYTES: u64 = 20 * 1024 * 1024;
/// Maximum number of attachments per message.
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Image,
    Document,
}

impl AttachmentKind {
    /// Classifies a MIME type as a raster `Image` (safe for inline display and native vision
    /// prompt blocks) or a `Document` (staged into the worktree and downloaded as attachment).
    pub fn from_media_type(media_type: &str) -> Self {
        let base = media_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match base.as_str() {
            "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif" => Self::Image,
            _ => Self::Document,
        }
    }

    pub fn max_bytes(self) -> u64 {
        match self {
            Self::Image => MAX_IMAGE_ATTACHMENT_BYTES,
            Self::Document => MAX_DOCUMENT_ATTACHMENT_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageAttachment {
    pub id: String,
    pub blob_hash: String,
    pub filename: String,
    pub media_type: String,
    pub size_bytes: u64,
    pub kind: AttachmentKind,
}

impl MessageAttachment {
    pub fn validate(&self) -> Result<(), String> {
        if self.id.trim().is_empty() {
            return Err("attachment id cannot be empty".to_string());
        }
        if self.blob_hash.len() != 64 || !self.blob_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("invalid attachment blob_hash: {}", self.blob_hash));
        }
        if self.filename.trim().is_empty() {
            return Err("attachment filename cannot be empty".to_string());
        }
        let max = self.kind.max_bytes();
        if self.size_bytes > max {
            return Err(format!(
                "attachment '{}' ({} bytes) exceeds limit of {} bytes",
                self.filename, self.size_bytes, max
            ));
        }
        Ok(())
    }

    /// Staged filename inside `<worktree>/.args0/attachments/<conversation_id>/`.
    pub fn staged_filename(&self) -> String {
        let safe_name: String = self
            .filename
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let trimmed = safe_name.trim_matches('.');
        let leaf = if trimmed.is_empty() { "file" } else { trimmed };
        let short_id: String = self
            .id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .take(16)
            .collect();
        let prefix = if short_id.is_empty() { "att" } else { &short_id };
        format!("{prefix}-{leaf}")
    }
}

pub fn validate_attachments(items: &[MessageAttachment]) -> Result<(), String> {
    if items.len() > MAX_ATTACHMENTS_PER_MESSAGE {
        return Err(format!(
            "too many attachments ({}; max {})",
            items.len(),
            MAX_ATTACHMENTS_PER_MESSAGE
        ));
    }
    for item in items {
        item.validate()?;
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: i64,
    pub conversation_id: String,
    pub kind: MessageKind,
    pub role: Option<String>,
    pub content: String,
    #[serde(default)]
    pub refs: Vec<i64>,
    #[serde(default)]
    pub verdict: Option<Verdict>,
    /// Optional content-addressed blob hash of the git diff produced by this turn.
    #[serde(default)]
    pub diff_blob: Option<String>,
    /// Token / telemetry stats for this message (if produced by an agent).
    #[serde(default)]
    pub usage: Option<TokenUsage>,
    #[serde(default)]
    pub meta: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub parent_run_id: Option<String>,
    #[serde(default)]
    pub delegated_by_message_id: Option<i64>,
    #[serde(default)]
    pub delegation_depth: usize,
    pub created_at: i64,
}

impl Message {
    pub fn attachments(&self) -> Vec<MessageAttachment> {
        self.meta
            .get("attachments")
            .and_then(|v| serde_json::from_value::<Vec<MessageAttachment>>(v.clone()).ok())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_creation_tokens: u64,
    pub saved_tokens_estimate: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Conversation {
    #[serde(default)]
    pub incarnation: String,
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub group_name: Option<String>,
    pub created_at: i64,
    /// Newest message time (falls back to `created_at`); the sidebar sorts on it.
    #[serde(default)]
    pub last_activity_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Turn {
    pub role: String,
    pub content: String,
}

/// Stepped cache-stable windowing (ported from mcs_workbench):
/// Advance the start index in discrete jumps of `step` instead of sliding by 1
/// every turn, so prompt-cache prefixes remain byte-stable across `continue`s.
pub fn stable_thread_window<'a>(turns: &'a [Turn], max_turns: usize, step: usize) -> &'a [Turn] {
    if max_turns == 0 || turns.len() <= max_turns {
        return turns;
    }
    let step = step.max(1).min(max_turns);
    let overflow = turns.len() - max_turns;
    let jumps = (overflow + step - 1) / step;
    let start = (jumps * step).min(turns.len());
    &turns[start..]
}

/// Cryptographic manifest for a sealed Tier-2 experiment artifact block
/// (inspired by relweblearner's certified study blocks).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactManifest {
    pub name: String,
    pub sha256_root: String,
    pub git_commit: Option<String>,
    pub source_message_id: Option<i64>,
    pub command: Option<String>,
    pub total_bytes: u64,
    pub files: Vec<ArtifactFileEntry>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactFileEntry {
    pub rel_path: String,
    pub sha256: String,
    pub bytes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stepped_window_stays_prefix_stable() {
        let turns: Vec<Turn> = (0..10)
            .map(|i| Turn {
                role: if i % 2 == 0 { "user" } else { "assistant" }.into(),
                content: format!("t{i}"),
            })
            .collect();

        // Window 6, step 3:
        // len=7 -> overflow=1 -> jumps=1 -> start=3
        // len=8 -> overflow=2 -> jumps=1 -> start=3 (prefix byte-identical!)
        // len=9 -> overflow=3 -> jumps=1 -> start=3 (still byte-identical!)
        // len=10 -> overflow=4 -> jumps=2 -> start=6
        assert_eq!(stable_thread_window(&turns[..7], 6, 3)[0].content, "t3");
        assert_eq!(stable_thread_window(&turns[..8], 6, 3)[0].content, "t3");
        assert_eq!(stable_thread_window(&turns[..9], 6, 3)[0].content, "t3");
        assert_eq!(stable_thread_window(&turns[..10], 6, 3)[0].content, "t6");
    }

    #[test]
    fn infer_model_family_covers_multi_family_and_fallbacks() {
        assert_eq!(
            infer_model_family(&AcpProvider::Agy, Some("claude-sonnet-4-5")),
            "claude"
        );
        assert_eq!(
            infer_model_family(&AcpProvider::Agy, Some("opus-4")),
            "claude"
        );
        assert_eq!(
            infer_model_family(&AcpProvider::Agy, Some("gemini-4-hydrogen")),
            "gemini"
        );
        assert_eq!(
            infer_model_family(&AcpProvider::Agy, Some("gemini-4-neon")),
            "gemini"
        );
        assert_eq!(
            infer_model_family(&AcpProvider::Agy, Some("gemini-4-carbon")),
            "gemini"
        );
        assert_eq!(
            infer_model_family(&AcpProvider::Codex, Some("gpt-6.3-astra")),
            "openai"
        );
        assert_eq!(
            infer_model_family(&AcpProvider::Agy, Some("o3-mini")),
            "openai"
        );
        assert_eq!(
            infer_model_family(&AcpProvider::Agy, Some("deepseek-r1")),
            "deepseek"
        );
        assert_eq!(
            infer_model_family(&AcpProvider::Agy, Some("qwen3-coder")),
            "qwen"
        );
        assert_eq!(
            infer_model_family(&AcpProvider::Agy, Some("llama-4-maverick")),
            "llama"
        );
        let opencode = AcpProvider::Custom("opencode".into());
        assert_eq!(
            infer_model_family(&opencode, Some("nvidia/nemotron-3.5-super-vl")),
            "nvidia"
        );
        assert_eq!(
            infer_model_family(&opencode, Some("nvidia/devstral-2")),
            "mistral"
        );
        assert_eq!(
            infer_model_family(&opencode, Some("mistralai/codestral-22b")),
            "mistral"
        );
        assert_eq!(
            infer_model_family(&opencode, Some("moonshotai/kimi-k2-instruct")),
            "moonshot"
        );
        assert_eq!(infer_model_family(&opencode, Some("z-ai/glm-4.7")), "glm");
        assert_eq!(
            infer_model_family(&opencode, Some("minimaxai/minimax-m2")),
            "minimax"
        );
        assert_eq!(
            infer_model_family(&opencode, Some("nvidia/llama-3.3-70b-instruct")),
            "llama"
        );
        // Llama-based Nemotron fine-tunes resolve to their base family.
        assert_eq!(
            infer_model_family(&opencode, Some("nvidia/llama-3.1-nemotron-70b-instruct")),
            "llama"
        );
        assert_eq!(
            infer_model_family(&opencode, Some("mistralai/mixtral-8x22b")),
            "mistral"
        );
        assert_eq!(infer_model_family(&AcpProvider::ClaudeCode, None), "claude");
        assert_eq!(infer_model_family(&AcpProvider::Codex, None), "openai");
        assert_eq!(infer_model_family(&AcpProvider::Agy, None), "gemini");
        assert_eq!(
            infer_model_family(&AcpProvider::Custom("MyLocal".into()), None),
            "mylocal"
        );
    }

    #[test]
    fn config_signature_is_deterministic_across_json_key_order() {
        let mut acp_a = HashMap::new();
        acp_a.insert("z".into(), serde_json::json!({"b": 2, "a": 1}));
        acp_a.insert("a".into(), serde_json::json!("hello"));

        let mut acp_b = HashMap::new();
        acp_b.insert("a".into(), serde_json::json!("hello"));
        acp_b.insert("z".into(), serde_json::json!({"a": 1, "b": 2}));

        let binding_a = RoleModelBinding {
            id: "hydrogen".into(),
            provider: AcpProvider::Agy,
            model: Some("gemini-4-hydrogen".into()),
            thinking_level: Some("medium".into()),
            agent_mode: Some("auto".into()),
            acp_config: acp_a,
            tier: ModelTier::Light,
            family: None,
            quota_pool: None,
            runner_node: None,
            priority: 0,
            enabled: true,
            description: None,
        };
        let mut binding_b = binding_a.clone();
        binding_b.acp_config = acp_b;
        // Metadata like priority/description should not change config_signature.
        binding_b.priority = 99;
        binding_b.description = Some("changed".into());

        assert_eq!(binding_a.config_signature(), binding_b.config_signature());
    }

    #[test]
    fn legacy_role_synthesizes_default_binding_and_materializes_preserving_sec6() {
        let role = Role {
            name: "Reviewer".into(),
            provider: AcpProvider::ClaudeCode,
            model: Some("opus".into()),
            thinking_level: Some("medium".into()),
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: RoleClass::Reviewer,
            default_mode: SessionMode::Fresh,
            git_policy: GitPolicy::Scratch,
            worktree_scope: None,
            default_lease: None,
            kernel_access: false,
            want_verdict: true,
            verdict_schema: Some(VerdictSchema::CodeReview),
            can_record: false,
            can_search_records: false,
            can_delegate: false,
            auto_approve_permissions: None,
            runner_node: Some("hub".into()),
            standing_discipline: "Review cold.".into(),
            packs: Vec::new(),
            tool_isolation: None,
            models: Vec::new(),
            review_strategy: None,
            routing: RoleRoutingPolicy::default(),
        };
        let bindings = role.effective_bindings();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].id, "default");
        assert_eq!(bindings[0].tier, ModelTier::Standard);
        assert_eq!(bindings[0].effective_family(), "claude");

        let astra = RoleModelBinding {
            id: "astra".into(),
            provider: AcpProvider::Codex,
            model: Some("gpt-6.3-astra".into()),
            thinking_level: None,
            agent_mode: Some("read-only".into()),
            acp_config: HashMap::new(),
            tier: ModelTier::Heavy,
            family: None,
            quota_pool: None,
            runner_node: None,
            priority: 0,
            enabled: true,
            description: None,
        };
        let mat = role.materialize(&astra);
        assert_eq!(mat.provider, AcpProvider::Codex);
        assert_eq!(mat.model.as_deref(), Some("gpt-6.3-astra"));
        assert!(!mat.may_git_commit());
        assert!(!mat.can_delegate);
        assert_eq!(mat.default_mode, SessionMode::Fresh);
        assert_eq!(mat.git_policy, GitPolicy::Scratch);
        assert_eq!(mat.runner_node.as_deref(), Some("hub"));
    }

    #[test]
    fn materialize_inherits_thinking_and_mode_only_for_same_provider() {
        let mut role = Role {
            name: "Planner".into(),
            provider: AcpProvider::Agy,
            model: Some("gemini-4-neon".into()),
            thinking_level: Some("medium".into()),
            agent_mode: Some("auto".into()),
            acp_config: HashMap::new(),
            role_class: RoleClass::Worker,
            default_mode: SessionMode::Continue,
            git_policy: GitPolicy::ReviewGated,
            worktree_scope: None,
            default_lease: None,
            kernel_access: false,
            want_verdict: false,
            verdict_schema: None,
            can_record: true,
            can_search_records: true,
            can_delegate: true,
            auto_approve_permissions: None,
            runner_node: None,
            standing_discipline: String::new(),
            packs: Vec::new(),
            tool_isolation: None,
            models: Vec::new(),
            review_strategy: None,
            routing: RoleRoutingPolicy::default(),
        };

        let same_prov_unset = RoleModelBinding {
            id: "neon".into(),
            provider: AcpProvider::Agy,
            model: Some("gemini-4-neon".into()),
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            tier: ModelTier::Standard,
            family: None,
            quota_pool: None,
            runner_node: None,
            priority: 0,
            enabled: true,
            description: None,
        };
        let mat_same = role.materialize(&same_prov_unset);
        assert_eq!(mat_same.thinking_level.as_deref(), Some("medium"));
        assert_eq!(mat_same.agent_mode.as_deref(), Some("auto"));

        let same_prov_override = RoleModelBinding {
            thinking_level: Some("high".into()),
            agent_mode: Some("plan".into()),
            ..same_prov_unset.clone()
        };
        let mat_override = role.materialize(&same_prov_override);
        assert_eq!(mat_override.thinking_level.as_deref(), Some("high"));
        assert_eq!(mat_override.agent_mode.as_deref(), Some("plan"));

        let other_prov_unset = RoleModelBinding {
            id: "opus".into(),
            provider: AcpProvider::ClaudeCode,
            model: Some("opus".into()),
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            tier: ModelTier::Standard,
            family: None,
            quota_pool: None,
            runner_node: None,
            priority: 1,
            enabled: true,
            description: None,
        };
        let mat_other = role.materialize(&other_prov_unset);
        assert_eq!(mat_other.thinking_level, None);
        assert_eq!(mat_other.agent_mode, None);

        let sig_same_before = role.materialized_config_signature(&same_prov_unset);
        let sig_other_before = role.materialized_config_signature(&other_prov_unset);
        assert_ne!(sig_same_before, same_prov_unset.config_signature());
        assert_eq!(sig_other_before, other_prov_unset.config_signature());

        role.thinking_level = Some("high".into());
        assert_ne!(
            role.materialized_config_signature(&same_prov_unset),
            sig_same_before
        );
        assert_eq!(
            role.materialized_config_signature(&other_prov_unset),
            sig_other_before
        );
    }

    #[test]
    fn tool_isolation_changes_config_signature_and_is_order_independent() {
        let role = Role {
            name: "Coder".into(),
            provider: AcpProvider::ClaudeCode,
            model: Some("sonnet".into()),
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: RoleClass::Worker,
            default_mode: SessionMode::Continue,
            git_policy: GitPolicy::ReviewGated,
            worktree_scope: None,
            default_lease: None,
            kernel_access: false,
            want_verdict: false,
            verdict_schema: None,
            can_record: false,
            can_search_records: true,
            can_delegate: false,
            auto_approve_permissions: None,
            runner_node: None,
            standing_discipline: String::new(),
            packs: Vec::new(),
            tool_isolation: None,
            models: Vec::new(),
            review_strategy: None,
            routing: RoleRoutingPolicy::default(),
        };
        let binding = role.default_binding();
        let proj_default = ToolIsolationConfig::default();
        assert_eq!(proj_default.mode, ToolIsolationMode::ProjectOnly);

        let sig_project = role.materialized_config_signature_with_isolation(&binding, &proj_default);
        let sig_strict = role.materialized_config_signature_with_isolation(
            &binding,
            &ToolIsolationConfig {
                mode: ToolIsolationMode::Strict,
                ..Default::default()
            },
        );
        assert_ne!(sig_project, sig_strict);

        let iso_a = ToolIsolationConfig {
            mode: ToolIsolationMode::ProjectOnly,
            allow_mcp_servers: vec!["posthog".into(), "honeycomb".into()],
            disallowed_tools: vec!["WebFetch".into(), "NotebookEdit".into()],
        };
        let iso_b = ToolIsolationConfig {
            mode: ToolIsolationMode::ProjectOnly,
            allow_mcp_servers: vec![" honeycomb ".into(), "posthog".into(), "posthog".into()],
            disallowed_tools: vec!["NotebookEdit".into(), "WebFetch".into()],
        };
        assert_eq!(
            role.materialized_config_signature_with_isolation(&binding, &iso_a),
            role.materialized_config_signature_with_isolation(&binding, &iso_b)
        );

        // `role_behavior_key_eq` compares canonical isolation configs so reordered/duplicated
        // allow/disallow entries do not trigger role-wide session resets, while semantic changes do.
        let mut role_a = role.clone();
        role_a.tool_isolation = Some(iso_a);
        let mut role_b = role.clone();
        role_b.tool_isolation = Some(iso_b);
        assert!(role_a.role_behavior_key_eq(&role_b));

        let mut role_c = role.clone();
        role_c.tool_isolation = Some(ToolIsolationConfig {
            mode: ToolIsolationMode::Strict,
            ..Default::default()
        });
        assert!(!role_a.role_behavior_key_eq(&role_c));
    }
}
