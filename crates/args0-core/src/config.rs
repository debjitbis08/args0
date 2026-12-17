use crate::checks::{validate_checks, CheckSpec};
use crate::services::{validate_services, ServiceSpec};
use crate::models::{
    AcpProvider, DelegationPolicy, GitPolicy, McpTransport, ModelTier, Role, RoleClass,
    RoleRoutingPolicy, SessionMode, TokenUsage, ToolIsolationConfig, VerdictSchema,
    WorkspaceProfile, WorktreeScope,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectConfig {
    pub project_name: String,
    #[serde(default)]
    pub profile: Option<WorkspaceProfile>,
    #[serde(default = "default_role_name")]
    pub default_role: String,
    #[serde(default)]
    pub verify_role: Option<String>,
    #[serde(default)]
    pub git_policy: GitPolicy,
    #[serde(default)]
    pub worktree_scope: WorktreeScope,
    /// Optional additional repo-relative context files loaded alongside `.args0/memory.md`, `AGENTS.md`, and `CLAUDE.md`.
    #[serde(default)]
    pub context_files: Vec<String>,
    /// Paths agents are allowed to track/commit when git_policy permits.
    #[serde(default = "default_allowed_paths")]
    pub allowed_paths: Vec<String>,
    /// Paths never tracked in Git (large artifacts, checkpoints, local state).
    #[serde(default = "default_ignore_paths")]
    pub ignore_paths: Vec<String>,
    #[serde(default)]
    pub worktree: WorktreeHydrationConfig,
    #[serde(default)]
    pub acp: AcpConfig,
    #[serde(default)]
    pub kernel: KernelConfig,
    #[serde(default)]
    pub optimizer: OptimizerConfig,
    #[serde(default)]
    pub artifacts: ArtifactConfig,
    #[serde(default)]
    pub backup: BackupConfig,
    #[serde(default)]
    pub delegation: DelegationConfig,
    #[serde(default)]
    pub workflow: WorkflowConfig,
    #[serde(default)]
    pub mcp: McpBridgeConfig,
    /// Deterministic verification commands (`[[checks]]`) runnable per worktree.
    #[serde(default)]
    pub checks: Vec<CheckSpec>,
    /// Long-running preview services (`[[services]]`) supervised per worktree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<ServiceSpec>,
    /// Optional per-role override of `AcpConfig::auto_approve_permissions`.
    #[serde(default)]
    pub runners: Vec<RunnerNodeConfig>,
    #[serde(default = "default_roles")]
    pub roles: Vec<Role>,
}

fn default_role_name() -> String {
    "Proposer".into()
}

fn default_allowed_paths() -> Vec<String> {
    vec![
        "src/**".into(),
        "tests/**".into(),
        "experiments/**".into(),
        "docs/**".into(),
        "reports/**".into(),
    ]
}

fn default_ignore_paths() -> Vec<String> {
    vec![
        ".args0/state.db*".into(),
        "*.pt".into(),
        "*.ckpt".into(),
        "*.safetensors".into(),
    ]
}

fn default_dev_ignore_paths() -> Vec<String> {
    vec![
        ".args0/state.db*".into(),
        ".env".into(),
        ".env.*".into(),
        "*.log".into(),
    ]
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeHydrationConfig {
    /// Environment variables injected into ACP runs inside worktrees (`${REPO_ROOT}`, `${DATA_DIR}`, `${WORKTREE_PATH}`, `${WORKTREE_SLUG}`).
    /// Remaining `${VAR}` references (here and in `[acp.*].env`) expand from the spawning host's environment.
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Gitignored paths symlinked from main repo into created/scratch worktrees (e.g. `web/node_modules`, `.venv`).
    #[serde(default)]
    pub symlink_paths: Vec<String>,
    /// Gitignored paths copied from main repo into created/scratch worktrees (e.g. `.env.local`).
    #[serde(default)]
    pub copy_paths: Vec<String>,
    /// Optional idempotent setup shell command executed once when a non-scratch worktree is created.
    #[serde(default)]
    pub setup_cmd: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoDevDetection {
    pub stacks: Vec<String>,
    pub worktree: WorktreeHydrationConfig,
    #[serde(default)]
    pub checks: Vec<CheckSpec>,
}

/// Returns the package-manager-specific command for an npm script, honoring lockfiles.
fn node_script_cmd(pkg_dir: &Path, script: &str) -> String {
    if pkg_dir.join("pnpm-lock.yaml").is_file() {
        format!("pnpm run {script}")
    } else if pkg_dir.join("yarn.lock").is_file() {
        format!("yarn run {script}")
    } else if pkg_dir.join("bun.lockb").is_file() || pkg_dir.join("bun.lock").is_file() {
        format!("bun run {script}")
    } else {
        format!("npm run {script}")
    }
}

fn package_json_scripts(pkg: &Path) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(pkg) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    val.get("scripts")
        .and_then(|s| s.as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

pub fn detect_repo_dev_defaults(project_root: &Path) -> RepoDevDetection {
    let mut stacks = Vec::new();
    let mut worktree = WorktreeHydrationConfig::default();
    let mut checks: Vec<CheckSpec> = Vec::new();

    if project_root.join("Cargo.toml").is_file() {
        stacks.push("Rust (Cargo)".into());
        worktree.env.insert(
            "CARGO_TARGET_DIR".into(),
            "${DATA_DIR}/cache/cargo-target".into(),
        );
        let mut spec = CheckSpec::new("cargo-test", "cargo test --workspace");
        spec.timeout_secs = Some(1800);
        checks.push(spec);
    }

    for prefix in ["", "web", "frontend", "client", "app", "ui"] {
        let pkg = if prefix.is_empty() {
            project_root.join("package.json")
        } else {
            project_root.join(prefix).join("package.json")
        };
        if pkg.is_file() {
            let label = if prefix.is_empty() {
                "Node/JS".to_string()
            } else {
                format!("Node/JS ({prefix}/)")
            };
            if !stacks.contains(&label) {
                stacks.push(label);
            }
            let nm_rel = if prefix.is_empty() {
                "node_modules".to_string()
            } else {
                format!("{prefix}/node_modules")
            };
            if !worktree.symlink_paths.contains(&nm_rel) {
                worktree.symlink_paths.push(nm_rel);
            }
            let pkg_dir = pkg.parent().unwrap_or(project_root);
            let scripts = package_json_scripts(&pkg);
            let check_prefix = if prefix.is_empty() { "node" } else { prefix };
            for script in ["build", "test"] {
                if !scripts.iter().any(|s| s == script) {
                    continue;
                }
                let name = format!("{check_prefix}-{script}");
                if checks.iter().any(|c| c.name == name) {
                    continue;
                }
                let mut spec = CheckSpec::new(name, node_script_cmd(pkg_dir, script));
                if !prefix.is_empty() {
                    spec.cwd = Some(prefix.to_string());
                }
                checks.push(spec);
            }
        }
    }

    if project_root.join("go.mod").is_file() {
        stacks.push("Go".into());
        checks.push(CheckSpec::new("go-test", "go test ./..."));
    }

    if project_root.join("pyproject.toml").is_file()
        || project_root.join("requirements.txt").is_file()
    {
        stacks.push("Python".into());
        if project_root.join(".venv").exists()
            && !worktree.symlink_paths.contains(&".venv".to_string())
        {
            worktree.symlink_paths.push(".venv".to_string());
        }
    }

    RepoDevDetection {
        stacks,
        worktree,
        checks,
    }
}

pub fn expand_worktree_env(
    env_map: &HashMap<String, String>,
    repo_root: &Path,
    data_dir: &Path,
    worktree_path: &Path,
    worktree_slug: &str,
) -> HashMap<String, String> {
    let repo_str = repo_root.to_string_lossy();
    let data_str = data_dir.to_string_lossy();
    let wt_str = worktree_path.to_string_lossy();

    let mut out = HashMap::with_capacity(env_map.len());
    for (k, v) in env_map {
        let replaced = v
            .replace("${REPO_ROOT}", repo_str.as_ref())
            .replace("${DATA_DIR}", data_str.as_ref())
            .replace("${WORKTREE_PATH}", wt_str.as_ref())
            .replace("${WORKTREE_SLUG}", worktree_slug);
        let expanded = expand_tilde(Path::new(&replaced))
            .to_string_lossy()
            .into_owned();
        out.insert(k.clone(), expanded);
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpCommandSpec {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpConfig {
    #[serde(default = "default_agy_cmd")]
    pub agy: AcpCommandSpec,
    #[serde(default = "default_claude_cmd")]
    pub claude_code: AcpCommandSpec,
    #[serde(default = "default_codex_cmd")]
    pub codex: AcpCommandSpec,
    #[serde(default)]
    pub custom: HashMap<String, AcpCommandSpec>,
    /// Global default for whether `session/request_permission` auto-selects an allow option.
    #[serde(default)]
    pub auto_approve_permissions: bool,
    /// Seconds a permission prompt may wait for the user before args0 answers `cancelled`
    /// itself (0 = wait indefinitely; the default). Applies to agent CLI requests and to
    /// args0's own approvals such as `job_run`.
    #[serde(default)]
    pub permission_timeout_secs: u64,
    /// Project-wide default ambient MCP/skill isolation policy for spawned ACP workers
    /// (defaults to `project-only`; may be overridden per role).
    #[serde(default)]
    pub tool_isolation: ToolIsolationConfig,
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            agy: default_agy_cmd(),
            claude_code: default_claude_cmd(),
            codex: default_codex_cmd(),
            custom: HashMap::new(),
            auto_approve_permissions: false,
            permission_timeout_secs: 0,
            tool_isolation: ToolIsolationConfig::default(),
        }
    }
}

fn default_agy_cmd() -> AcpCommandSpec {
    AcpCommandSpec {
        program: "agy".into(),
        args: vec!["acp".into()],
        env: HashMap::new(),
    }
}

fn default_claude_cmd() -> AcpCommandSpec {
    AcpCommandSpec {
        program: "claude-agent-acp".into(),
        args: vec![],
        env: HashMap::new(),
    }
}

fn default_codex_cmd() -> AcpCommandSpec {
    AcpCommandSpec {
        program: "codex-acp".into(),
        args: vec![],
        env: HashMap::new(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KernelConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_kernel_kind")]
    pub kind: String,
    /// Optional path to Python binary (auto-detects `.venv/bin/python` if unset).
    #[serde(default)]
    pub python_bin: Option<String>,
    #[serde(default = "default_kernel_timeout")]
    pub timeout_secs: u64,
}

impl Default for KernelConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            kind: default_kernel_kind(),
            python_bin: None,
            timeout_secs: default_kernel_timeout(),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_kernel_kind() -> String {
    "python-cow".into()
}

fn default_kernel_timeout() -> u64 {
    60
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TokenPricing {
    pub input_per_million_usd: f64,
    pub output_per_million_usd: f64,
    pub cached_per_million_usd: f64,
}

pub fn default_token_pricing(provider: &str, model: Option<&str>) -> TokenPricing {
    let model_lower = model.unwrap_or("").to_ascii_lowercase();
    let prov_lower = provider.to_ascii_lowercase();
    if model_lower.contains("opus") {
        TokenPricing {
            input_per_million_usd: 15.0,
            output_per_million_usd: 75.0,
            cached_per_million_usd: 1.50,
        }
    } else if model_lower.contains("haiku") || model_lower.contains("flash") {
        TokenPricing {
            input_per_million_usd: 0.80,
            output_per_million_usd: 4.0,
            cached_per_million_usd: 0.08,
        }
    } else if prov_lower.contains("claude") || model_lower.contains("sonnet") {
        TokenPricing {
            input_per_million_usd: 3.0,
            output_per_million_usd: 15.0,
            cached_per_million_usd: 0.30,
        }
    } else if prov_lower.contains("agy") || model_lower.contains("gemini") || model_lower.contains("orchestrator") {
        TokenPricing {
            input_per_million_usd: 1.25,
            output_per_million_usd: 10.0,
            cached_per_million_usd: 0.31,
        }
    } else if prov_lower.contains("codex") || model_lower.contains("gpt") || model_lower.contains("o3") {
        TokenPricing {
            input_per_million_usd: 2.50,
            output_per_million_usd: 10.0,
            cached_per_million_usd: 0.625,
        }
    } else {
        TokenPricing {
            input_per_million_usd: 3.0,
            output_per_million_usd: 15.0,
            cached_per_million_usd: 0.30,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OptimizerConfig {
    /// Maximum turns replayed on `continue` (0 = unlimited).
    #[serde(default = "default_thread_window")]
    pub max_thread_turns: usize,
    /// Stepped jump size for prompt-cache stability.
    #[serde(default = "default_thread_step")]
    pub thread_step: usize,
    /// Max characters of stdout/tool output included per referenced message.
    #[serde(default = "default_max_tool_chars")]
    pub max_tool_output_chars: usize,
    /// Max overall packet characters (0 = auto: 6x `max_tool_output_chars`).
    #[serde(default)]
    pub max_packet_chars: usize,
    /// Deduplicate repeated `#ID` references in the same packet.
    #[serde(default = "default_true")]
    pub enable_ref_dedup: bool,
    /// Replace unchanged `#ID` references already sent in the live `Continue` session.
    #[serde(default = "default_true")]
    pub enable_session_ref_dedup: bool,
    /// Compact unified diffs (strip index lines, trim unchanged context lines, deduplicate full-file dumps).
    #[serde(default = "default_true")]
    pub enable_diff_compaction: bool,
    /// Strip ANSI escape codes and compact oversized tool/code blocks.
    #[serde(default = "default_true")]
    pub enable_tool_compaction: bool,
    /// Unchanged context lines kept around diff hunks during compaction.
    #[serde(default = "default_diff_context_lines")]
    pub diff_context_lines: usize,
    /// Optional external/proprietary optimizer command speaking JSON-RPC over stdio.
    #[serde(default, alias = "optimizer_cmd")]
    pub external_plugin_cmd: Option<Vec<String>>,
    /// Timeout in milliseconds for external plugin execution (`probe` / `optimize`).
    #[serde(default = "default_plugin_timeout_ms")]
    pub external_plugin_timeout_ms: u64,
    /// Whether dispatch continues with the built-in optimized packet if the external plugin fails.
    #[serde(default = "default_true")]
    pub external_plugin_fail_open: bool,
    /// Extra environment variables passed to the external optimizer subprocess.
    #[serde(default)]
    pub external_plugin_env: HashMap<String, String>,
    /// Optional daily token budget across all roles (input + output tokens).
    #[serde(default)]
    pub daily_token_budget: Option<u64>,
    /// Percentage threshold (0-100) at which daily budget enters warning state.
    #[serde(default = "default_budget_warn_pct")]
    pub budget_warn_pct: u8,
    /// Custom pricing table keyed by model name, provider name, or `"default"`.
    #[serde(default)]
    pub pricing: HashMap<String, TokenPricing>,
    /// Cache-TTL and live-session context ceiling hygiene settings.
    #[serde(default)]
    pub session: SessionOptimizerConfig,
    /// Optional project-level override for the dynamic thinking decision ladder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingLadderConfig>,
}

/// What to do after a tool call inside a turn outlived the provider prompt-cache TTL (the
/// agent CLI already paid one uncached resume of its whole context mid-turn).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum LongToolCallAction {
    /// Record it (`cold_resumes` telemetry + run pill) only.
    #[default]
    Warn,
    /// Also start the role's next turn from a compact handoff in a fresh session when the
    /// context is at least `cold_cache_prefill_threshold_tokens`, instead of carrying the
    /// bloated session forward.
    Rotate,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ColdCacheAction {
    /// Surface a cold-cache warning in UI/telemetry, but still dispatch on `Continue`.
    Warn,
    /// Automatically rotate to a fresh session seeded with a compact handoff packet
    /// when `idle > ttl` and `last_input_tokens >= cold_cache_prefill_threshold_tokens`.
    #[default]
    AutoRotate,
    /// Pause automated/background dispatches when the cache expired above threshold.
    BlockAutoDispatch,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionOptimizerConfig {
    /// Action when a `Continue` session exceeds provider cache TTL and `last_input_tokens` threshold.
    #[serde(default)]
    pub cold_cache_action: ColdCacheAction,
    /// Minimum `last_input_tokens` before cold-cache rotation/blocking triggers (default: 30_000).
    #[serde(default = "default_cold_cache_prefill_threshold")]
    pub cold_cache_prefill_threshold_tokens: u64,
    /// Per-provider prompt-cache TTL in seconds (defaults: claude-code=300, codex=300, agy=240).
    #[serde(default = "default_provider_cache_ttl_secs")]
    pub provider_cache_ttl_secs: HashMap<String, u64>,
    /// Skip `session/load` on saved sessions older than provider cache TTL (default: true).
    #[serde(default = "default_true")]
    pub disable_session_load_past_ttl: bool,
    /// Soft ceiling on `last_input_tokens` in a live `Continue` session before rotating to a
    /// compact handoff packet at the next turn boundary (default: 100_000; 0 disables).
    #[serde(default = "default_max_session_context_tokens")]
    pub max_session_context_tokens: u64,
    /// Optional hard per-turn token ceiling (input + output) enforced via streaming `AcpEvent::Usage`.
    #[serde(default)]
    pub max_turn_tokens: Option<u64>,
    /// Optional hard per-turn tool-call ceiling before canceling.
    #[serde(default)]
    pub max_turn_tool_calls: Option<u32>,
    /// Coalesce consecutive queued user messages targeting the same role into one turn (default: false).
    #[serde(default)]
    pub coalesce_queued_messages: bool,
    /// Distill failing `[[checks]]` logs to deduplicated error blocks (default: true).
    #[serde(default = "default_true")]
    pub distill_check_failures: bool,
    /// Pre-attach compacted worktree diff + check summary to cold `@Reviewer` packets (default: true).
    #[serde(default = "default_true")]
    pub prepack_reviewer_diff: bool,
    /// Pre-attach worktree state to worker-role packets (default: true): cold turns get the
    /// diff stat, check summary and a bounded diff; continue turns get the stat and checks only
    /// (the session already holds its own edits).
    #[serde(default = "default_true")]
    pub prepack_worker_diff: bool,
    /// Optional opt-in line threshold below which docs/comment-only diffs with green checks
    /// may skip `@Reviewer` dispatch.
    #[serde(default)]
    pub skip_review_trivial_max_lines: Option<usize>,
    /// Seconds a waiting `check_run` MCP call blocks before detaching: the call returns
    /// `detached: true`, the checks keep running, and their results arrive as a follow-up
    /// message in a new turn (default: 240, under the shortest provider cache TTL; 0 disables).
    #[serde(default = "default_check_detach_after_secs")]
    pub check_detach_after_secs: u64,
    /// Action after a mid-turn tool call outlived the provider cache TTL (default: warn).
    #[serde(default)]
    pub long_tool_call_action: LongToolCallAction,
}

fn default_check_detach_after_secs() -> u64 {
    240
}

fn default_cold_cache_prefill_threshold() -> u64 {
    30_000
}

fn default_max_session_context_tokens() -> u64 {
    100_000
}

fn default_provider_cache_ttl_secs() -> HashMap<String, u64> {
    let mut map = HashMap::new();
    map.insert("claude-code".into(), 300);
    map.insert("codex".into(), 300);
    map.insert("agy".into(), 240);
    map
}

impl Default for SessionOptimizerConfig {
    fn default() -> Self {
        Self {
            cold_cache_action: ColdCacheAction::default(),
            cold_cache_prefill_threshold_tokens: default_cold_cache_prefill_threshold(),
            provider_cache_ttl_secs: default_provider_cache_ttl_secs(),
            disable_session_load_past_ttl: true,
            max_session_context_tokens: default_max_session_context_tokens(),
            max_turn_tokens: None,
            max_turn_tool_calls: None,
            coalesce_queued_messages: false,
            distill_check_failures: true,
            prepack_reviewer_diff: true,
            prepack_worker_diff: true,
            skip_review_trivial_max_lines: None,
            check_detach_after_secs: default_check_detach_after_secs(),
            long_tool_call_action: LongToolCallAction::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThinkingLadderConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub default_level: Option<String>,
    #[serde(default)]
    pub max_level: Option<String>,
    #[serde(default = "default_min_warm_thinking_level")]
    pub min_warm_level: String,
    #[serde(default = "default_low_level")]
    pub check_retry_level: Option<String>,
    #[serde(default = "default_low_level")]
    pub warm_short_followup_level: Option<String>,
    #[serde(default = "default_low_level")]
    pub mechanical_prompt_level: Option<String>,
    #[serde(default)]
    pub planner_initial_level: Option<String>,
    #[serde(default)]
    pub reviewer_level: Option<String>,
    #[serde(default)]
    pub escalation_level: Option<String>,
    #[serde(default)]
    pub complex_prompt_level: Option<String>,
    #[serde(default = "default_short_prompt_max_chars")]
    pub short_prompt_max_chars: usize,
    #[serde(default = "default_complex_ref_count")]
    pub complex_ref_count: usize,
    #[serde(default = "default_mechanical_keywords")]
    pub mechanical_keywords: Vec<String>,
    #[serde(default = "default_complex_keywords")]
    pub complex_keywords: Vec<String>,
    #[serde(default = "default_true")]
    pub auto_restore_on_retry_failure: bool,
}

fn default_min_warm_thinking_level() -> String {
    "low".into()
}

fn default_low_level() -> Option<String> {
    Some("low".into())
}

fn default_short_prompt_max_chars() -> usize {
    200
}

fn default_complex_ref_count() -> usize {
    3
}

fn default_mechanical_keywords() -> Vec<String> {
    [
        "typo", "format", "fmt", "lint", "clippy", "rename", "docs", "comment", "changelog",
        "commit",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

fn default_complex_keywords() -> Vec<String> {
    [
        "design",
        "architecture",
        "race",
        "deadlock",
        "security",
        "refactor",
        "debug",
        "investigate",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

impl Default for ThinkingLadderConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            default_level: None,
            max_level: None,
            min_warm_level: default_min_warm_thinking_level(),
            check_retry_level: default_low_level(),
            warm_short_followup_level: default_low_level(),
            mechanical_prompt_level: default_low_level(),
            planner_initial_level: None,
            reviewer_level: None,
            escalation_level: None,
            complex_prompt_level: None,
            short_prompt_max_chars: default_short_prompt_max_chars(),
            complex_ref_count: default_complex_ref_count(),
            mechanical_keywords: default_mechanical_keywords(),
            complex_keywords: default_complex_keywords(),
            auto_restore_on_retry_failure: true,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UserOptimizerConfig {
    #[serde(default)]
    pub thinking: Option<ThinkingLadderConfig>,
}

/// User-level configuration loaded from `$XDG_CONFIG_HOME/args0/config.toml`
/// (or `~/.config/args0/config.toml`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UserConfig {
    #[serde(default)]
    pub optimizer: UserOptimizerConfig,
}

pub fn args0_user_config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".args0-config"));
    base.join("args0").join("config.toml")
}

impl UserConfig {
    pub fn load_or_default() -> Self {
        Self::load_from_path(&args0_user_config_path())
    }

    pub fn load_from_path(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(raw) => toml::from_str(&raw).unwrap_or_else(|err| {
                eprintln!(
                    "args0: failed parsing user config {}: {err}; using defaults",
                    path.display()
                );
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ThinkingResolutionInput<'a> {
    pub role_name: &'a str,
    pub role_class: RoleClass,
    pub role_thinking_level: Option<&'a str>,
    pub explicit_override: Option<&'a str>,
    pub is_warm: bool,
    pub prev_turn_count: u32,
    pub is_check_retry: bool,
    pub is_escalation: bool,
    pub prompt: &'a str,
    pub ref_count: usize,
    pub available_levels: &'a [String],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedThinkingLevel {
    pub level: Option<String>,
    pub reason: &'static str,
}

fn thinking_rank(level: &str) -> Option<u8> {
    match level.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => Some(0),
        "minimal" | "min" => Some(1),
        "low" => Some(2),
        "medium" | "med" => Some(3),
        "high" => Some(4),
        "max" | "xhigh" => Some(5),
        _ => None,
    }
}

fn clamp_level_to_available(target: &str, available: &[String]) -> String {
    if available.is_empty() {
        return target.to_string();
    }
    if let Some(exact) = available.iter().find(|a| a.eq_ignore_ascii_case(target)) {
        return exact.clone();
    }
    let Some(target_rank) = thinking_rank(target) else {
        return available[0].clone();
    };
    available
        .iter()
        .min_by_key(|cand| {
            let r = thinking_rank(cand).unwrap_or(3);
            (r.abs_diff(target_rank), r)
        })
        .cloned()
        .unwrap_or_else(|| target.to_string())
}

fn contains_any_keyword(prompt_lower: &str, keywords: &[String]) -> bool {
    keywords
        .iter()
        .filter(|k| !k.trim().is_empty())
        .any(|k| prompt_lower.contains(&k.trim().to_ascii_lowercase()))
}

/// Resolves the effective `thinking_level` for a turn using the configurable decision ladder:
/// `explicit_override > project .args0/config.toml > user ~/.config/args0/config.toml > defaults`.
pub fn resolve_thinking_level(
    cfg: &ThinkingLadderConfig,
    input: &ThinkingResolutionInput<'_>,
) -> ResolvedThinkingLevel {
    let clean = |opt: Option<&str>| {
        opt.map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    };

    if let Some(ov) = clean(input.explicit_override) {
        return ResolvedThinkingLevel {
            level: Some(clamp_level_to_available(&ov, input.available_levels)),
            reason: "explicit-override",
        };
    }

    let role_or_default =
        clean(input.role_thinking_level).or_else(|| clean(cfg.default_level.as_deref()));

    if !cfg.enabled {
        return ResolvedThinkingLevel {
            level: role_or_default
                .map(|l| clamp_level_to_available(&l, input.available_levels)),
            reason: "ladder-disabled",
        };
    }

    let prompt_lower = input.prompt.to_ascii_lowercase();
    let is_planner = input.role_name.eq_ignore_ascii_case("planner");
    let is_complex = input.ref_count >= cfg.complex_ref_count
        || contains_any_keyword(&prompt_lower, &cfg.complex_keywords);
    let is_short = input.prompt.trim().len() <= cfg.short_prompt_max_chars;
    let is_mechanical = is_short
        && input.ref_count <= 1
        && contains_any_keyword(&prompt_lower, &cfg.mechanical_keywords);

    let (mut chosen, reason) = if input.role_class == RoleClass::Reviewer {
        (
            clean(cfg.reviewer_level.as_deref()).or(role_or_default),
            "reviewer",
        )
    } else if input.is_escalation {
        (
            clean(cfg.escalation_level.as_deref()).or(role_or_default),
            "escalation",
        )
    } else if is_planner && input.prev_turn_count == 0 {
        (
            clean(cfg.planner_initial_level.as_deref()).or(role_or_default),
            "planner-initial",
        )
    } else if input.is_check_retry {
        (
            clean(cfg.check_retry_level.as_deref()).or(role_or_default),
            "check-retry",
        )
    } else if is_complex {
        (
            clean(cfg.complex_prompt_level.as_deref()).or(role_or_default),
            "complex-prompt",
        )
    } else if input.is_warm
        && input.prev_turn_count >= 1
        && is_short
        && input.ref_count == 0
    {
        (
            clean(cfg.warm_short_followup_level.as_deref()).or(role_or_default),
            "warm-short-followup",
        )
    } else if is_mechanical {
        (
            clean(cfg.mechanical_prompt_level.as_deref()).or(role_or_default),
            "mechanical-prompt",
        )
    } else {
        (role_or_default, "role-default")
    };

    if let (Some(ref curr), Some(max_l)) = (&chosen, clean(cfg.max_level.as_deref())) {
        if let (Some(cr), Some(mr)) = (thinking_rank(curr), thinking_rank(&max_l)) {
            if cr > mr {
                chosen = Some(max_l);
            }
        }
    }

    if input.is_warm {
        let floor = cfg.min_warm_level.trim();
        if !floor.is_empty() {
            if let (Some(ref curr), Some(fr)) = (&chosen, thinking_rank(floor)) {
                if let Some(cr) = thinking_rank(curr) {
                    if cr < fr {
                        chosen = Some(floor.to_string());
                    }
                }
            }
        }
    }

    ResolvedThinkingLevel {
        level: chosen.map(|l| clamp_level_to_available(&l, input.available_levels)),
        reason,
    }
}

impl SessionOptimizerConfig {
    /// Returns the configured prompt-cache TTL in milliseconds for `provider`,
    /// falling back to 300s (5 minutes) when the provider is not explicitly listed.
    pub fn cache_ttl_ms(&self, provider: &str) -> i64 {
        let secs = self
            .provider_cache_ttl_secs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(provider))
            .map(|(_, v)| *v)
            .unwrap_or(300);
        (secs.min((i64::MAX as u64) / 1000) as i64) * 1000
    }
}

impl Default for OptimizerConfig {
    fn default() -> Self {
        Self {
            max_thread_turns: default_thread_window(),
            thread_step: default_thread_step(),
            max_tool_output_chars: default_max_tool_chars(),
            max_packet_chars: 0,
            enable_ref_dedup: true,
            enable_session_ref_dedup: true,
            enable_diff_compaction: true,
            enable_tool_compaction: true,
            diff_context_lines: default_diff_context_lines(),
            external_plugin_cmd: None,
            external_plugin_timeout_ms: default_plugin_timeout_ms(),
            external_plugin_fail_open: true,
            external_plugin_env: HashMap::new(),
            daily_token_budget: None,
            budget_warn_pct: default_budget_warn_pct(),
            pricing: HashMap::new(),
            session: SessionOptimizerConfig::default(),
            thinking: None,
        }
    }
}

impl OptimizerConfig {
    pub fn effective_thinking_config(&self, user: &UserConfig) -> ThinkingLadderConfig {
        self.thinking
            .clone()
            .or_else(|| user.optimizer.thinking.clone())
            .unwrap_or_default()
    }
    pub fn effective_max_packet_chars(&self) -> usize {
        if self.max_packet_chars > 0 {
            self.max_packet_chars
        } else {
            self.max_tool_output_chars.saturating_mul(6)
        }
    }

    pub fn resolve_pricing(&self, provider: &str, model: Option<&str>) -> TokenPricing {
        if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(p) = self.pricing.get(m) {
                return p.clone();
            }
        }
        if let Some(p) = self.pricing.get(provider) {
            return p.clone();
        }
        if let Some(p) = self.pricing.get("default") {
            return p.clone();
        }
        default_token_pricing(provider, model)
    }

    /// Returns `(cost_equivalent_usd, saved_cost_equivalent_usd)`.
    pub fn estimate_cost_usd(
        &self,
        provider: &str,
        model: Option<&str>,
        usage: &TokenUsage,
    ) -> (f64, f64) {
        let p = self.resolve_pricing(provider, model);
        let uncached_in = usage.input_tokens.saturating_sub(usage.cached_tokens) as f64;
        let cached = usage.cached_tokens as f64;
        let output = usage.output_tokens as f64;
        let saved = usage.saved_tokens_estimate as f64;

        let cost = (uncached_in * p.input_per_million_usd
            + cached * p.cached_per_million_usd
            + output * p.output_per_million_usd)
            / 1_000_000.0;

        let cache_savings_rate = (p.input_per_million_usd - p.cached_per_million_usd).max(0.0);
        let saved_cost = (saved * p.input_per_million_usd + cached * cache_savings_rate)
            / 1_000_000.0;

        (cost, saved_cost)
    }
}

fn default_thread_window() -> usize {
    24
}

fn default_thread_step() -> usize {
    12
}

fn default_max_tool_chars() -> usize {
    4000
}

fn default_diff_context_lines() -> usize {
    3
}

fn default_plugin_timeout_ms() -> u64 {
    5000
}

fn default_budget_warn_pct() -> u8 {
    80
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum RunnerTransport {
    Tcp {
        address: String,
    },
    Ssh {
        destination: String,
        #[serde(default)]
        port: Option<u16>,
        project_path: String,
        #[serde(default)]
        binary: Option<String>,
    },
    Stdio {
        program: String,
        #[serde(default)]
        args: Vec<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunnerNodeConfig {
    pub id: String,
    pub name: String,
    pub transport: RunnerTransport,
    #[serde(default)]
    pub auth_token_env: Option<String>,
    #[serde(default)]
    pub auth_token: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_runner_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_runner_timeout_secs() -> u64 {
    30
}

impl RunnerNodeConfig {
    pub fn resolve_auth_token(&self) -> Option<String> {
        if let Some(env_name) = self
            .auth_token_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Ok(val) = std::env::var(env_name) {
                if !val.trim().is_empty() {
                    return Some(val);
                }
            }
        }
        self.auth_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    }
}

pub fn validate_runner_id(id: &str) -> Result<String> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        bail!("runner id cannot be empty");
    }
    if trimmed.len() > 64 {
        bail!("runner id `{trimmed}` exceeds 64 characters");
    }
    if trimmed.eq_ignore_ascii_case("local") {
        bail!("runner id `local` is reserved for the local hub");
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("runner id `{trimmed}` may only contain ASCII letters, digits, '-' or '_'");
    }
    Ok(trimmed.to_string())
}

fn ct_token_eq(expected: &str, provided: &str) -> bool {
    let exp_hash = Sha256::digest(expected.as_bytes());
    let prov_hash = Sha256::digest(provided.as_bytes());
    let mut diff = 0u8;
    for (a, b) in exp_hash.iter().zip(prov_hash.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

pub fn verify_runner_token(expected: Option<&str>, provided: Option<&str>) -> bool {
    let Some(exp) = expected.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let prov = provided.map(str::trim).unwrap_or("");
    ct_token_eq(exp, prov)
}

/// Constant-time token verification that always fails closed when either the
/// expected server token or the caller-provided token is empty.
pub fn verify_api_token(expected: &str, provided: Option<&str>) -> bool {
    let exp = expected.trim();
    let Some(prov) = provided.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if exp.is_empty() {
        return false;
    }
    ct_token_eq(exp, prov)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactConfig {
    /// Whether Sealed Artifacts CAS tools & Vault tab are enabled for this project.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// External CAS directory for sealed Tier-2 multi-GB artifact blocks.
    #[serde(default)]
    pub cas_dir: Option<PathBuf>,
    /// Optional remote URI (e.g., `s3://bucket/prefix` or `ssh://host/path`).
    #[serde(default)]
    pub remote: Option<String>,
}

impl Default for ArtifactConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cas_dir: None,
            remote: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupConfig {
    #[serde(default)]
    pub target_dir: Option<PathBuf>,
    #[serde(default = "default_backup_interval_hours")]
    pub interval_hours: u64,
    #[serde(default = "default_keep_snapshots")]
    pub keep_snapshots: usize,
    #[serde(default)]
    pub remote: Option<String>,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            target_dir: None,
            interval_hours: default_backup_interval_hours(),
            keep_snapshots: default_keep_snapshots(),
            remote: None,
        }
    }
}

fn default_backup_interval_hours() -> u64 {
    24
}

fn default_keep_snapshots() -> usize {
    14
}

fn default_one() -> usize {
    1
}

fn default_max_light_bloat_ratio() -> f64 {
    2.5
}

fn default_critical_diff_lines() -> usize {
    300
}

fn default_critical_diff_files() -> usize {
    8
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkflowConfig {
    /// Enable the server-driven 3-tier orchestration state machine (default: true).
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

impl Default for WorkflowConfig {
    fn default() -> Self {
        Self {
            auto_orchestrate: true,
            max_light_retries: default_one(),
            auto_rollback_on_light_escalation: true,
            enforce_slice_file_fence: true,
            require_checks_for_light: true,
            max_light_bloat_ratio: default_max_light_bloat_ratio(),
            critical_paths: Vec::new(),
            critical_diff_lines: default_critical_diff_lines(),
            critical_diff_files: default_critical_diff_files(),
        }
    }
}

fn default_max_light_cycles() -> usize {
    2
}

fn default_max_role_pair_cycles() -> usize {
    3
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DelegationConfig {
    #[serde(default)]
    pub policy: DelegationPolicy,
    /// Tiers that may auto-dispatch without human approval even when `policy = "approval-gated"`.
    #[serde(default)]
    pub auto_approve_tiers: Vec<ModelTier>,
    /// Allow server-driven tier escalations (`light` -> `standard` -> `heavy`) to dispatch without stalling for approval.
    #[serde(default)]
    pub auto_approve_escalations: bool,
    /// Allow routine and critical `@Reviewer` dispatches without manual approval.
    #[serde(default)]
    pub auto_approve_reviews: bool,
    /// Maximum `ModelTier::Light` delegations to the same role within one delegation chain (default: 2; 0 disables).
    #[serde(default = "default_max_light_cycles")]
    pub max_light_cycles: usize,
    /// Maximum agent-initiated delegations between the same two roles (either direction,
    /// whatever models they resolve to) since the last human message in the thread
    /// (default: 3; 0 disables). Bounds automatic back-and-forth such as Coder <-> Reviewer
    /// fix/review loops; a new human message resets the budget.
    #[serde(default = "default_max_role_pair_cycles")]
    pub max_role_pair_cycles: usize,
    #[serde(default = "default_max_delegation_depth")]
    pub max_depth: usize,
    #[serde(default = "default_max_chain_runs")]
    pub max_chain_runs: usize,
    #[serde(default)]
    pub max_chain_tokens: Option<u64>,
    #[serde(default = "default_true")]
    pub detect_cycles: bool,
    /// Allow a worker role to delegate to another worker role resolving to the same tier as
    /// the caller's current binding (e.g. standard Planner -> standard Coder). Off by default:
    /// such handoffs gain neither a cheaper nor a stronger model and force the target to
    /// re-read context the caller already holds. Reviewer/fresh targets and explicit
    /// `binding_id` pins are always allowed.
    #[serde(default)]
    pub allow_peer_delegation: bool,
}

impl Default for DelegationConfig {
    fn default() -> Self {
        Self {
            policy: DelegationPolicy::ApprovalGated,
            auto_approve_tiers: Vec::new(),
            auto_approve_escalations: false,
            auto_approve_reviews: false,
            max_light_cycles: default_max_light_cycles(),
            max_role_pair_cycles: default_max_role_pair_cycles(),
            max_depth: default_max_delegation_depth(),
            max_chain_runs: default_max_chain_runs(),
            max_chain_tokens: None,
            detect_cycles: true,
            allow_peer_delegation: false,
        }
    }
}

fn default_max_delegation_depth() -> usize {
    3
}

fn default_max_chain_runs() -> usize {
    8
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpBridgeConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub transport: McpTransport,
}

impl Default for McpBridgeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            transport: McpTransport::Stdio,
        }
    }
}

pub fn default_roles() -> Vec<Role> {
    vec![
        Role {
            name: "Proposer".into(),
            provider: AcpProvider::Agy,
            model: None,
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: RoleClass::Worker,
            default_mode: SessionMode::Continue,
            git_policy: GitPolicy::ReviewGated,
            worktree_scope: None,
            kernel_access: true,
            want_verdict: false,
            verdict_schema: None,
            can_record: true,
            can_search_records: true,
            can_delegate: true,
            auto_approve_permissions: None,
            runner_node: None,
            standing_discipline: "Design principled, domain-general mechanisms. Propose minimal falsifiable experiments and respect the repository's AGENTS.md workflow.".into(),
            tool_isolation: None,
            models: Vec::new(),
            routing: RoleRoutingPolicy::default(),
        },
        Role {
            name: "Runner".into(),
            provider: AcpProvider::Codex,
            model: None,
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: RoleClass::Worker,
            default_mode: SessionMode::Continue,
            git_policy: GitPolicy::ReviewGated,
            worktree_scope: None,
            kernel_access: true,
            want_verdict: false,
            verdict_schema: None,
            can_record: true,
            can_search_records: true,
            can_delegate: false,
            auto_approve_permissions: None,
            runner_node: None,
            standing_discipline: "Implement changes cleanly, run unit tests and startup gates first, record compute costs, and never relax tests or gates.".into(),
            tool_isolation: None,
            models: Vec::new(),
            routing: RoleRoutingPolicy::default(),
        },
        Role {
            name: "Referee".into(),
            provider: AcpProvider::ClaudeCode,
            model: None,
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: RoleClass::Reviewer,
            default_mode: SessionMode::Fresh,
            git_policy: GitPolicy::Scratch,
            worktree_scope: None,
            kernel_access: true,
            want_verdict: true,
            verdict_schema: None,
            can_record: false,
            can_search_records: false,
            can_delegate: false,
            auto_approve_permissions: None,
            runner_node: None,
            standing_discipline: "Act as a cold, independent reviewer. Check for shortcuts, seed leakage, or artifacts; recompute discriminating nulls on a kernel fork and end with a structured verdict.".into(),
            tool_isolation: None,
            models: Vec::new(),
            routing: RoleRoutingPolicy::default(),
        },
    ]
}

pub fn default_dev_roles() -> Vec<Role> {
    vec![
        Role {
            name: "Coder".into(),
            provider: AcpProvider::Codex,
            model: None,
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: RoleClass::Worker,
            default_mode: SessionMode::Continue,
            git_policy: GitPolicy::ReviewGated,
            worktree_scope: None,
            kernel_access: false,
            want_verdict: false,
            verdict_schema: None,
            can_record: false,
            can_search_records: true,
            can_delegate: true,
            auto_approve_permissions: None,
            runner_node: None,
            standing_discipline: "Implement clean, idiomatic changes in the shared thread worktree. Write or update tests, run build/test checks before finishing (use the `check_run` tool when [[checks]] are configured), never relax tests or assertions, and never commit or push directly to main. Never run commands likely to take more than a few minutes in your own shell: use `check_run` for configured [[checks]] and `job_run` for anything else, then end your turn and wait for the follow-up result message.".into(),
            tool_isolation: None,
            models: Vec::new(),
            routing: RoleRoutingPolicy::default(),
        },
        Role {
            name: "Planner".into(),
            provider: AcpProvider::Agy,
            model: None,
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: RoleClass::Worker,
            default_mode: SessionMode::Continue,
            git_policy: GitPolicy::ReviewGated,
            worktree_scope: None,
            kernel_access: false,
            want_verdict: false,
            verdict_schema: None,
            can_record: true,
            can_search_records: true,
            can_delegate: true,
            auto_approve_permissions: None,
            runner_node: None,
            standing_discipline: "Inspect the codebase carefully, clarify ambiguous tradeoffs with ask_user, produce concrete implementation specs and architecture decisions (#IDs). When you already hold the context, implement the change yourself; delegate to @Coder only for a cheaper tier (tier=\"light\" for well-specified mechanical slices backed by checks) or a stronger one (tier=\"heavy\" for tricky or high-risk changes), never to a peer at your own tier.".into(),
            tool_isolation: None,
            models: Vec::new(),
            routing: RoleRoutingPolicy::default(),
        },
        Role {
            name: "Reviewer".into(),
            provider: AcpProvider::ClaudeCode,
            model: None,
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: RoleClass::Reviewer,
            default_mode: SessionMode::Fresh,
            git_policy: GitPolicy::Scratch,
            worktree_scope: None,
            kernel_access: false,
            want_verdict: true,
            verdict_schema: Some(VerdictSchema::CodeReview),
            can_record: false,
            can_search_records: false,
            can_delegate: false,
            auto_approve_permissions: None,
            runner_node: None,
            standing_discipline: "Act as a cold, independent senior code reviewer in the isolated scratch snapshot. Inspect referenced specs and diffs, run tests and configured checks (`check_list` / `check_run`) when possible, check correctness, security, edge cases, and test coverage, and end with a structured code-review verdict.".into(),
            tool_isolation: None,
            models: Vec::new(),
            routing: RoleRoutingPolicy::default(),
        },
    ]
}

impl ProjectConfig {
    pub fn default_for_project(project_root: &Path) -> Self {
        let project_name = project_root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("project")
            .to_string();
        Self {
            project_name,
            profile: None,
            default_role: default_role_name(),
            verify_role: None,
            git_policy: GitPolicy::ReviewGated,
            worktree_scope: WorktreeScope::Thread,
            context_files: Vec::new(),
            allowed_paths: default_allowed_paths(),
            ignore_paths: default_ignore_paths(),
            worktree: WorktreeHydrationConfig::default(),
            acp: AcpConfig::default(),
            kernel: KernelConfig::default(),
            optimizer: OptimizerConfig::default(),
            artifacts: ArtifactConfig::default(),
            backup: BackupConfig::default(),
            delegation: DelegationConfig::default(),
            workflow: WorkflowConfig::default(),
            mcp: McpBridgeConfig::default(),
            checks: Vec::new(),
            services: Vec::new(),
            runners: Vec::new(),
            roles: default_roles(),
        }
    }

    pub fn default_for_profile(project_root: &Path, profile: WorkspaceProfile) -> Self {
        let mut cfg = Self::default_for_project(project_root);
        cfg.apply_profile(project_root, profile, true);
        cfg
    }

    pub fn apply_profile(
        &mut self,
        project_root: &Path,
        profile: WorkspaceProfile,
        apply_defaults: bool,
    ) {
        self.profile = Some(profile);
        if !apply_defaults {
            return;
        }
        match profile {
            WorkspaceProfile::Research => {
                self.default_role = "Proposer".into();
                self.verify_role = Some("Referee".into());
                self.allowed_paths = default_allowed_paths();
                self.ignore_paths = default_ignore_paths();
                self.worktree = WorktreeHydrationConfig::default();
                self.kernel.enabled = true;
                self.artifacts.enabled = true;
                self.roles = default_roles();
            }
            WorkspaceProfile::Dev => {
                let detected = detect_repo_dev_defaults(project_root);
                self.default_role = "Coder".into();
                self.verify_role = Some("Reviewer".into());
                self.allowed_paths = Vec::new();
                self.ignore_paths = default_dev_ignore_paths();
                self.worktree = detected.worktree;
                if self.checks.is_empty() {
                    self.checks = detected.checks;
                }
                self.kernel.enabled = false;
                self.artifacts.enabled = false;
                self.roles = default_dev_roles();
            }
        }
    }

    pub fn load_or_default(project_root: &Path) -> Result<Self> {
        let cfg_path = project_root.join(".args0").join("config.toml");
        if !cfg_path.exists() {
            return Ok(Self::default_for_project(project_root));
        }
        let raw = std::fs::read_to_string(&cfg_path)
            .with_context(|| format!("failed reading {}", cfg_path.display()))?;
        let parsed: Self = toml::from_str(&raw)
            .with_context(|| format!("failed parsing {}", cfg_path.display()))?;
        validate_checks(&parsed.checks)
            .with_context(|| format!("invalid [[checks]] in {}", cfg_path.display()))?;
        validate_services(&parsed.services)
            .with_context(|| format!("invalid [[services]] in {}", cfg_path.display()))?;
        Ok(parsed)
    }

    pub fn save(&self, project_root: &Path) -> Result<PathBuf> {
        let dir = project_root.join(".args0");
        std::fs::create_dir_all(&dir)?;
        let cfg_path = dir.join("config.toml");
        let serialized = toml::to_string_pretty(self)?;
        std::fs::write(&cfg_path, serialized)?;
        Ok(cfg_path)
    }

    pub fn find_check(&self, name: &str) -> Option<&CheckSpec> {
        let wanted = name.trim();
        self.checks
            .iter()
            .find(|c| c.name == wanted)
            .or_else(|| self.checks.iter().find(|c| c.name.eq_ignore_ascii_case(wanted)))
    }

    pub fn find_service(&self, name: &str) -> Option<&ServiceSpec> {
        let wanted = name.trim();
        self.services
            .iter()
            .find(|s| s.name == wanted)
            .or_else(|| self.services.iter().find(|s| s.name.eq_ignore_ascii_case(wanted)))
    }

    pub fn effective_verify_role(&self) -> String {
        if let Some(ref wanted) = self.verify_role {
            let clean = wanted.trim();
            if !clean.is_empty() {
                if let Some(found) = self
                    .roles
                    .iter()
                    .find(|r| r.name.eq_ignore_ascii_case(clean))
                {
                    return found.name.clone();
                }
            }
        }
        if let Some(reviewer) = self
            .roles
            .iter()
            .find(|r| r.role_class == RoleClass::Reviewer)
        {
            return reviewer.name.clone();
        }
        if let Some(verdict_role) = self.roles.iter().find(|r| r.want_verdict) {
            return verdict_role.name.clone();
        }
        if let Some(def) = self
            .roles
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case(&self.default_role))
        {
            return def.name.clone();
        }
        self.roles
            .first()
            .map(|r| r.name.clone())
            .unwrap_or_else(|| "Referee".to_string())
    }
}

/// Machine-wide args0 data directory (`$XDG_DATA_HOME/args0` or `~/.local/share/args0`), home of
/// daemon-level files (`api.token`, `devices.toml`, `projects.toml`, `daemon.addr`).
pub fn args0_data_base() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from(".args0-data"));
    base.join("args0")
}

/// Returns the external data directory for a project:
/// `~/.local/share/args0/projects/<name>-<short_sha256>/`
/// Keeps multi-year SQLite state and blobs completely outside the Git repo.
pub fn external_data_dir(project_root: &Path) -> PathBuf {
    let (name, short_hash) = project_key_parts(project_root);
    args0_data_base()
        .join("projects")
        .join(format!("{name}-{short_hash}"))
}

/// `(directory name, 12-hex sha256 of the canonical path)` identifying a project.
fn project_key_parts(project_root: &Path) -> (String, String) {
    let canonical = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    let digest = hex::encode(hasher.finalize());
    let name = canonical
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("project")
        .to_string();
    (name, digest[..12].to_string())
}

/// Maximum length of the human-readable prefix of a [`project_id`].
const PROJECT_ID_NAME_MAX: usize = 48;

/// Deterministic, URL-safe project identifier: `<sanitized_name>-<12-hex-sha256>`.
///
/// Uses the same name + canonical-path hash as [`external_data_dir`], so for any project whose
/// directory name is already URL-safe (`[A-Za-z0-9._-]`) the id equals the data-directory key.
/// Other characters are replaced with `-`, keeping the id safe as a single URL path segment
/// (e.g. `/preview/{project_id}/...`) for a future multi-project daemon.
pub fn project_id(project_root: &Path) -> String {
    let (name, short_hash) = project_key_parts(project_root);
    let mut clean: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .take(PROJECT_ID_NAME_MAX)
        .collect();
    // A leading dot would make `.`/`..`-like or hidden-looking segments; trim them.
    while clean.starts_with('.') {
        clean.remove(0);
    }
    if clean.is_empty() {
        clean.push_str("project");
    }
    format!("{clean}-{short_hash}")
}

/// True when `raw` is shaped like a [`project_id`] (a single URL-safe path segment).
pub fn is_valid_project_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= PROJECT_ID_NAME_MAX + 13
        && !raw.starts_with('.')
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Returns the shared global directory for installed ACP Registry agents:
/// `~/.local/share/args0/agents/`
pub fn global_agents_dir() -> PathBuf {
    args0_data_base().join("agents")
}

/// Expands leading `~` or `~/` using `HOME` env var, leaving other paths unchanged.
pub fn expand_tilde(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if raw == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_role_with_model_thinking_mode_and_acp_config() {
        let mut cfg = ProjectConfig::default_for_project(Path::new("/tmp/demo"));
        cfg.roles[0].model = Some("orchestrator-neon".into());
        cfg.roles[0].thinking_level = Some("high".into());
        cfg.roles[0].agent_mode = Some("code".into());
        cfg.roles[0]
            .acp_config
            .insert("speed".into(), serde_json::json!("fast"));

        let toml_str = toml::to_string_pretty(&cfg).unwrap();
        let parsed: ProjectConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.roles[0].model.as_deref(), Some("orchestrator-neon"));
        assert_eq!(parsed.roles[0].thinking_level.as_deref(), Some("high"));
        assert_eq!(parsed.roles[0].agent_mode.as_deref(), Some("code"));
        assert_eq!(
            parsed.roles[0].acp_config.get("speed"),
            Some(&serde_json::json!("fast"))
        );
    }

    #[test]
    fn loads_legacy_toml_role_without_new_fields() {
        let legacy = r#"
project_name = "sri"

[[roles]]
name = "Proposer"
provider = "agy"
model = "gemini-2.5-pro"
"#;
        let parsed: ProjectConfig = toml::from_str(legacy).unwrap();
        assert_eq!(parsed.roles.len(), 1);
        assert_eq!(parsed.roles[0].model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(parsed.roles[0].thinking_level, None);
        assert_eq!(parsed.roles[0].agent_mode, None);
        assert!(parsed.roles[0].acp_config.is_empty());
    }

    #[test]
    fn backup_config_and_expand_tilde() {
        let minimal: ProjectConfig = toml::from_str(r#"project_name = "demo""#).unwrap();
        assert_eq!(minimal.backup.remote, None);
        assert_eq!(minimal.backup.interval_hours, 24);
        assert_eq!(minimal.backup.keep_snapshots, 14);

        let with_remote: ProjectConfig = toml::from_str(
            r#"
project_name = "demo"
[backup]
target_dir = "~/backups"
interval_hours = 6
keep_snapshots = 7
remote = "s3://my-bucket/args0"
"#,
        )
        .unwrap();
        assert_eq!(
            with_remote.backup.remote.as_deref(),
            Some("s3://my-bucket/args0")
        );
        assert_eq!(with_remote.backup.interval_hours, 6);
        assert_eq!(with_remote.backup.keep_snapshots, 7);

        let home = std::env::var_os("HOME");
        if let Some(h) = home {
            assert_eq!(expand_tilde(Path::new("~/foo/bar")), PathBuf::from(&h).join("foo/bar"));
            assert_eq!(expand_tilde(Path::new("~")), PathBuf::from(&h));
        }
        assert_eq!(
            expand_tilde(Path::new("/abs/path")),
            PathBuf::from("/abs/path")
        );
        assert_eq!(
            expand_tilde(Path::new("rel/path")),
            PathBuf::from("rel/path")
        );
    }

    #[test]
    fn optimizer_config_alias_pricing_and_runners_roundtrip() {
        let toml_raw = r#"
project_name = "sri"

[optimizer]
optimizer_cmd = ["python3", "opt.py"]
daily_token_budget = 250000
budget_warn_pct = 75

[optimizer.pricing.claude-code]
input_per_million_usd = 3.0
output_per_million_usd = 15.0
cached_per_million_usd = 0.30

[[runners]]
id = "gpu-a100"
name = "Lab GPU Box"
tags = ["gpu", "sri"]
auth_token_env = "ARGS0_RUNNER_TOKEN"

[runners.transport]
kind = "tcp"
address = "100.64.0.12:7421"

[[runners]]
id = "ssh-box"
name = "SSH Box"

[runners.transport]
kind = "ssh"
destination = "debjit@popos"
port = 2222
project_path = "~/code/sri"
"#;
        let parsed: ProjectConfig = toml::from_str(toml_raw).unwrap();
        assert_eq!(
            parsed.optimizer.external_plugin_cmd,
            Some(vec!["python3".into(), "opt.py".into()])
        );
        assert_eq!(parsed.optimizer.daily_token_budget, Some(250_000));
        assert_eq!(parsed.optimizer.budget_warn_pct, 75);
        assert!(parsed.optimizer.enable_ref_dedup);
        assert!(parsed.optimizer.external_plugin_fail_open);

        let usage = TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            cached_tokens: 400_000,
            saved_tokens_estimate: 200_000,
            ..Default::default()
        };
        let (cost, saved) = parsed
            .optimizer
            .estimate_cost_usd("claude-code", None, &usage);
        // uncached = 600k * $3/M = $1.80; cached = 400k * $0.30/M = $0.12; output = 100k * $15/M = $1.50 => $3.42
        assert!((cost - 3.42).abs() < 1e-6);
        // saved = 200k * $3/M ($0.60) + 400k * ($3 - $0.30)/M ($1.08) = $1.68
        assert!((saved - 1.68).abs() < 1e-6);

        assert_eq!(parsed.runners.len(), 2);
        assert_eq!(parsed.runners[0].id, "gpu-a100");
        assert!(matches!(
            parsed.runners[0].transport,
            RunnerTransport::Tcp { .. }
        ));
        assert!(matches!(
            parsed.runners[1].transport,
            RunnerTransport::Ssh { port: Some(2222), .. }
        ));

        let roundtrip: ProjectConfig =
            toml::from_str(&toml::to_string_pretty(&parsed).unwrap()).unwrap();
        assert_eq!(roundtrip.runners, parsed.runners);
        assert_eq!(roundtrip.optimizer, parsed.optimizer);

        assert!(validate_runner_id("gpu-a100_1").is_ok());
        assert!(validate_runner_id("local").is_err());
        assert!(validate_runner_id("LOCAL").is_err());
        assert!(validate_runner_id("").is_err());
        assert!(validate_runner_id("bad/id").is_err());
    }

    #[test]
    fn delegation_and_mcp_config_defaults_and_roundtrip() {
        let legacy: ProjectConfig = toml::from_str(r#"project_name = "sri""#).unwrap();
        assert_eq!(legacy.delegation.policy, DelegationPolicy::ApprovalGated);
        assert_eq!(legacy.delegation.max_depth, 3);
        assert_eq!(legacy.delegation.max_chain_runs, 8);
        assert_eq!(legacy.delegation.max_chain_tokens, None);
        assert!(legacy.delegation.detect_cycles);
        assert!(legacy.mcp.enabled);
        assert_eq!(legacy.mcp.transport, McpTransport::Stdio);

        let raw = r#"
project_name = "sri"

[delegation]
policy = "auto"
max_depth = 5
max_chain_runs = 12
max_chain_tokens = 250000
detect_cycles = false

[mcp]
enabled = true
transport = "http"
"#;
        let parsed: ProjectConfig = toml::from_str(raw).unwrap();
        assert_eq!(parsed.delegation.policy, DelegationPolicy::Auto);
        assert_eq!(parsed.delegation.max_depth, 5);
        assert_eq!(parsed.delegation.max_chain_runs, 12);
        assert_eq!(parsed.delegation.max_chain_tokens, Some(250_000));
        assert!(!parsed.delegation.detect_cycles);
        assert_eq!(parsed.mcp.transport, McpTransport::Http);

        let roundtrip: ProjectConfig =
            toml::from_str(&toml::to_string_pretty(&parsed).unwrap()).unwrap();
        assert_eq!(roundtrip.delegation, parsed.delegation);
        assert_eq!(roundtrip.mcp, parsed.mcp);
    }

    #[test]
    fn worktree_scope_defaults_and_roundtrips() {
        let legacy: ProjectConfig = toml::from_str(r#"project_name = "sri""#).unwrap();
        assert_eq!(legacy.worktree_scope, WorktreeScope::Thread);
        assert_eq!(legacy.roles[0].worktree_scope, None);
        assert_eq!(
            legacy.roles[0].effective_worktree_scope(legacy.worktree_scope),
            WorktreeScope::Thread
        );

        let raw = r#"
project_name = "sri"
worktree_scope = "role"

[[roles]]
name = "Proposer"
provider = "agy"

[[roles]]
name = "Runner"
provider = "codex"
worktree_scope = "thread"
"#;
        let parsed: ProjectConfig = toml::from_str(raw).unwrap();
        assert_eq!(parsed.worktree_scope, WorktreeScope::Role);
        assert_eq!(parsed.roles[0].worktree_scope, None);
        assert_eq!(
            parsed.roles[0].effective_worktree_scope(parsed.worktree_scope),
            WorktreeScope::Role
        );
        assert_eq!(parsed.roles[1].worktree_scope, Some(WorktreeScope::Thread));
        assert_eq!(
            parsed.roles[1].effective_worktree_scope(parsed.worktree_scope),
            WorktreeScope::Thread
        );

        let roundtrip: ProjectConfig =
            toml::from_str(&toml::to_string_pretty(&parsed).unwrap()).unwrap();
        assert_eq!(roundtrip.worktree_scope, WorktreeScope::Role);
        assert_eq!(roundtrip.roles[0].worktree_scope, None);
        assert_eq!(roundtrip.roles[1].worktree_scope, Some(WorktreeScope::Thread));
    }

    #[test]
    fn verify_role_resolution_and_roundtrip() {
        let mut cfg = ProjectConfig::default_for_project(Path::new("/tmp/demo"));
        assert_eq!(cfg.verify_role, None);
        assert_eq!(cfg.effective_verify_role(), "Referee");

        cfg.verify_role = Some("runner".into());
        assert_eq!(cfg.effective_verify_role(), "Runner");

        // Unknown verify_role falls back to Reviewer -> want_verdict -> default_role.
        cfg.verify_role = Some("DeletedRole".into());
        assert_eq!(cfg.effective_verify_role(), "Referee");

        cfg.roles.retain(|r| r.name != "Referee");
        assert_eq!(cfg.effective_verify_role(), "Proposer");

        cfg.roles[1].want_verdict = true;
        assert_eq!(cfg.effective_verify_role(), "Runner");

        let toml_str = toml::to_string_pretty(&cfg).unwrap();
        let parsed: ProjectConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.verify_role.as_deref(), Some("DeletedRole"));
    }

    #[test]
    fn dev_profile_detection_apply_profile_and_env_expansion() {
        let root = std::env::temp_dir().join(format!("args0-cfg-dev-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("web")).unwrap();
        std::fs::create_dir_all(root.join(".venv")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        std::fs::write(root.join("web/package.json"), "{}").unwrap();
        std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"app\"\n").unwrap();

        let detected = detect_repo_dev_defaults(&root);
        assert!(detected.stacks.iter().any(|s| s.contains("Rust")));
        assert!(detected.stacks.iter().any(|s| s.contains("Node/JS (web/)")));
        assert!(detected.stacks.iter().any(|s| s.contains("Python")));
        assert_eq!(
            detected.worktree.env.get("CARGO_TARGET_DIR").map(String::as_str),
            Some("${DATA_DIR}/cache/cargo-target")
        );
        assert!(detected
            .worktree
            .symlink_paths
            .contains(&"web/node_modules".to_string()));
        assert!(detected.worktree.symlink_paths.contains(&".venv".to_string()));

        let dev_cfg = ProjectConfig::default_for_profile(&root, WorkspaceProfile::Dev);
        assert_eq!(dev_cfg.profile, Some(WorkspaceProfile::Dev));
        assert_eq!(dev_cfg.default_role, "Coder");
        assert_eq!(dev_cfg.verify_role.as_deref(), Some("Reviewer"));
        assert!(dev_cfg.allowed_paths.is_empty());
        assert!(!dev_cfg.kernel.enabled);
        assert!(!dev_cfg.artifacts.enabled);
        assert_eq!(dev_cfg.roles.len(), 3);
        assert_eq!(
            dev_cfg.roles[2].verdict_schema,
            Some(VerdictSchema::CodeReview)
        );

        let expanded = expand_worktree_env(
            &dev_cfg.worktree.env,
            &root,
            Path::new("/var/data/args0"),
            Path::new("/var/data/args0/worktrees/thread-main"),
            "thread-main",
        );
        assert_eq!(
            expanded.get("CARGO_TARGET_DIR").map(String::as_str),
            Some("/var/data/args0/cache/cargo-target")
        );

        // apply_profile with apply_defaults=false preserves custom roles/paths.
        let mut legacy = ProjectConfig::default_for_project(&root);
        assert_eq!(legacy.profile, None);
        legacy.roles.truncate(1);
        legacy.apply_profile(&root, WorkspaceProfile::Dev, false);
        assert_eq!(legacy.profile, Some(WorkspaceProfile::Dev));
        assert_eq!(legacy.roles.len(), 1);
        assert_eq!(legacy.roles[0].name, "Proposer");

        // Roundtrip TOML
        let raw = toml::to_string_pretty(&dev_cfg).unwrap();
        let parsed: ProjectConfig = toml::from_str(&raw).unwrap();
        assert_eq!(parsed.profile, Some(WorkspaceProfile::Dev));
        assert_eq!(parsed.worktree, dev_cfg.worktree);
        assert!(!parsed.artifacts.enabled);
        // `web/package.json` without scripts yields no node checks; Cargo yields cargo-test.
        assert_eq!(
            dev_cfg.checks.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["cargo-test"]
        );
        assert_eq!(parsed.checks, dev_cfg.checks);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_node_script_checks_and_roundtrips_checks_table() {
        let root = std::env::temp_dir().join(format!("args0-cfg-chk-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("web")).unwrap();
        std::fs::write(
            root.join("web/package.json"),
            r#"{"scripts":{"build":"vite build","test":"vitest","dev":"vite"}}"#,
        )
        .unwrap();
        std::fs::write(root.join("web/pnpm-lock.yaml"), "").unwrap();
        std::fs::write(root.join("go.mod"), "module x\n").unwrap();

        let detected = detect_repo_dev_defaults(&root);
        let names: Vec<&str> = detected.checks.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["web-build", "web-test", "go-test"]);
        assert_eq!(detected.checks[0].cmd, "pnpm run build");
        assert_eq!(detected.checks[0].cwd.as_deref(), Some("web"));
        assert!(validate_checks(&detected.checks).is_ok());

        // Existing custom checks survive a profile re-apply.
        let mut cfg = ProjectConfig::default_for_project(&root);
        cfg.checks = vec![CheckSpec::new("custom", "make check")];
        cfg.apply_profile(&root, WorkspaceProfile::Dev, true);
        assert_eq!(cfg.checks.len(), 1);
        assert_eq!(cfg.find_check("CUSTOM").map(|c| c.cmd.as_str()), Some("make check"));
        assert!(cfg.find_check("missing").is_none());

        // `[[checks]]` tables serialize after scalar fields and reload through load_or_default.
        cfg.save(&root).unwrap();
        let raw = std::fs::read_to_string(root.join(".args0/config.toml")).unwrap();
        assert!(raw.contains("[[checks]]"));
        let loaded = ProjectConfig::load_or_default(&root).unwrap();
        assert_eq!(loaded.checks, cfg.checks);

        // Invalid checks are rejected at load time with a clear error.
        std::fs::write(
            root.join(".args0/config.toml"),
            format!("{raw}\n[[checks]]\nname = \"custom\"\ncmd = \"dup\"\n"),
        )
        .unwrap();
        let err = ProjectConfig::load_or_default(&root).unwrap_err();
        assert!(format!("{err:#}").contains("duplicate check name"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn verify_api_token_fails_closed() {
        assert!(verify_api_token("secret-token", Some("secret-token")));
        assert!(verify_api_token("  secret-token  ", Some(" secret-token\n")));
        assert!(!verify_api_token("secret-token", Some("wrong-token")));
        assert!(!verify_api_token("secret-token", Some("")));
        assert!(!verify_api_token("secret-token", Some("   ")));
        assert!(!verify_api_token("secret-token", None));
        assert!(!verify_api_token("", Some("")));
        assert!(!verify_api_token("   ", Some("anything")));
    }

    #[test]
    fn project_id_is_deterministic_url_safe_and_matches_data_dir_key() {
        let base = std::env::temp_dir().join(format!("args0-pid-{}", uuid::Uuid::new_v4()));
        let plain = base.join("my-repo_1.x");
        let weird = base.join("My Repo (copy)");
        let dotted = base.join(".hidden");
        for p in [&plain, &weird, &dotted] {
            std::fs::create_dir_all(p).unwrap();
        }
        let id = project_id(&plain);
        assert_eq!(id, project_id(&plain));
        assert!(is_valid_project_id(&id));
        let dir_key = external_data_dir(&plain)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(id, dir_key);
        let (prefix, hash) = id.rsplit_once('-').unwrap();
        assert_eq!(prefix, "my-repo_1.x");
        assert_eq!(hash.len(), 12);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));

        let weird_id = project_id(&weird);
        assert!(weird_id.starts_with("My-Repo--copy--"));
        assert!(is_valid_project_id(&weird_id));
        assert_ne!(weird_id, id);
        let dotted_id = project_id(&dotted);
        assert!(dotted_id.starts_with("hidden-"));
        assert!(is_valid_project_id(&dotted_id));
        for bad in ["", "..", "../x", "a/b", "a b", ".x"] {
            assert!(!is_valid_project_id(bad), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn services_table_roundtrips_and_is_validated_on_load() {
        let root = std::env::temp_dir().join(format!("args0-svc-cfg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut cfg = ProjectConfig::default_for_project(&root);
        let raw_empty = toml::to_string_pretty(&cfg).unwrap();
        assert!(!raw_empty.contains("services"));
        let mut web = ServiceSpec::new("web", "pnpm dev --port $PORT");
        web.cwd = Some("web".into());
        cfg.services = vec![web];
        cfg.save(&root).unwrap();
        let loaded = ProjectConfig::load_or_default(&root).unwrap();
        assert_eq!(loaded.services, cfg.services);
        assert!(loaded.find_service("WEB").is_some());

        let path = root.join(".args0/config.toml");
        let raw = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{raw}\n[[services]]\nname = \"all\"\ncmd = \"x\"\n")).unwrap();
        let err = ProjectConfig::load_or_default(&root).unwrap_err();
        assert!(format!("{err:#}").contains("[[services]]"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn session_optimizer_config_defaults_and_roundtrips() {
        let minimal: ProjectConfig = toml::from_str(r#"project_name = "x""#).unwrap();
        let sess = &minimal.optimizer.session;
        assert_eq!(sess.cold_cache_action, ColdCacheAction::AutoRotate);
        assert_eq!(sess.cold_cache_prefill_threshold_tokens, 30_000);
        assert!(sess.disable_session_load_past_ttl);
        assert_eq!(sess.max_session_context_tokens, 100_000);
        assert!(!sess.coalesce_queued_messages);
        assert!(sess.distill_check_failures);
        assert!(sess.prepack_reviewer_diff);
        assert!(sess.prepack_worker_diff);
        assert_eq!(sess.skip_review_trivial_max_lines, None);
        assert_eq!(sess.check_detach_after_secs, 240);
        assert_eq!(sess.long_tool_call_action, LongToolCallAction::Warn);
        assert_eq!(SessionOptimizerConfig::default().check_detach_after_secs, 240);
        assert_eq!(sess.cache_ttl_ms("claude-code"), 300_000);
        assert_eq!(sess.cache_ttl_ms("AGY"), 240_000);
        assert_eq!(sess.cache_ttl_ms("custom-acp"), 300_000);

        let custom_toml = r#"
project_name = "x"

[optimizer.session]
cold_cache_action = "block-auto-dispatch"
cold_cache_prefill_threshold_tokens = 45000
disable_session_load_past_ttl = false
max_session_context_tokens = 120000
check_detach_after_secs = 0
long_tool_call_action = "rotate"

[optimizer.session.provider_cache_ttl_secs]
agy = 180
"#;
        let parsed: ProjectConfig = toml::from_str(custom_toml).unwrap();
        assert_eq!(
            parsed.optimizer.session.cold_cache_action,
            ColdCacheAction::BlockAutoDispatch
        );
        assert_eq!(
            parsed.optimizer.session.cold_cache_prefill_threshold_tokens,
            45_000
        );
        assert!(!parsed.optimizer.session.disable_session_load_past_ttl);
        assert_eq!(parsed.optimizer.session.max_session_context_tokens, 120_000);
        assert_eq!(parsed.optimizer.session.check_detach_after_secs, 0);
        assert_eq!(parsed.optimizer.session.long_tool_call_action, LongToolCallAction::Rotate);
        assert_eq!(parsed.optimizer.session.cache_ttl_ms("agy"), 180_000);

        let serialized = toml::to_string_pretty(&parsed).unwrap();
        let roundtrip: ProjectConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(roundtrip.optimizer.session, parsed.optimizer.session);
    }

    #[test]
    fn user_config_thinking_ladder_precedence_cap_and_clamping() {
        let dir = std::env::temp_dir().join(format!("args0-user-cfg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            r#"
[optimizer.thinking]
max_level = "medium"
default_level = "medium"
check_retry_level = "minimal"
"#,
        )
        .unwrap();

        let user = UserConfig::load_from_path(&path);
        let mut proj = OptimizerConfig::default();
        let eff = proj.effective_thinking_config(&user);
        assert_eq!(eff.max_level.as_deref(), Some("medium"));
        assert_eq!(eff.check_retry_level.as_deref(), Some("minimal"));

        // max_level = "medium" caps a role configured with "high".
        let available = vec!["low".into(), "medium".into(), "high".into()];
        let capped = resolve_thinking_level(
            &eff,
            &ThinkingResolutionInput {
                role_name: "Coder",
                role_class: RoleClass::Worker,
                role_thinking_level: Some("high"),
                explicit_override: None,
                is_warm: false,
                prev_turn_count: 0,
                is_check_retry: false,
                is_escalation: false,
                prompt: "Implement feature",
                ref_count: 1,
                available_levels: &available,
            },
        );
        assert_eq!(capped.level.as_deref(), Some("medium"));
        assert_eq!(capped.reason, "role-default");

        // Warm session enforces min_warm_level ("low"), clamping "minimal" up to "low".
        let warm_retry = resolve_thinking_level(
            &eff,
            &ThinkingResolutionInput {
                role_name: "Coder",
                role_class: RoleClass::Worker,
                role_thinking_level: Some("high"),
                explicit_override: None,
                is_warm: true,
                prev_turn_count: 1,
                is_check_retry: true,
                is_escalation: false,
                prompt: "Fix cargo test error",
                ref_count: 0,
                available_levels: &available,
            },
        );
        assert_eq!(warm_retry.level.as_deref(), Some("low"));
        assert_eq!(warm_retry.reason, "check-retry");

        // Explicit override bypasses max_level cap.
        let explicit = resolve_thinking_level(
            &eff,
            &ThinkingResolutionInput {
                role_name: "Coder",
                role_class: RoleClass::Worker,
                role_thinking_level: Some("medium"),
                explicit_override: Some("high"),
                is_warm: false,
                prev_turn_count: 0,
                is_check_retry: false,
                is_escalation: false,
                prompt: "Fix typo",
                ref_count: 0,
                available_levels: &available,
            },
        );
        assert_eq!(explicit.level.as_deref(), Some("high"));
        assert_eq!(explicit.reason, "explicit-override");

        // Project override beats user config.
        proj.thinking = Some(ThinkingLadderConfig {
            max_level: Some("high".into()),
            ..Default::default()
        });
        assert_eq!(
            proj.effective_thinking_config(&user).max_level.as_deref(),
            Some("high")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_model_and_legacy_role_toml_roundtrip() {
        use crate::models::QuotaRoutingMode;
        let legacy_toml = r#"
project_name = "legacy"
default_role = "Coder"

[[roles]]
name = "Coder"
provider = "codex"
model = "gpt-5"
"#;
        let legacy: ProjectConfig = toml::from_str(legacy_toml).unwrap();
        assert_eq!(legacy.roles[0].effective_bindings()[0].id, "default");
        assert_eq!(
            legacy.roles[0].effective_bindings()[0].provider,
            AcpProvider::Codex
        );

        let multi_toml = r#"
project_name = "multi"
default_role = "Coder"

[[roles]]
name = "Coder"
role_class = "worker"

[roles.routing]
default_tier = "light"
quota_mode = "pacing-aware"

[[roles.models]]
id = "hydrogen"
tier = "light"
provider = "agy"
model = "gemini-4-hydrogen"
priority = 0

[[roles.models]]
id = "opus"
tier = "standard"
provider = "claude-code"
model = "opus"
priority = 1
"#;
        let multi: ProjectConfig = toml::from_str(multi_toml).unwrap();
        let coder = &multi.roles[0];
        assert_eq!(coder.models.len(), 2);
        assert_eq!(coder.routing.default_tier, ModelTier::Light);
        assert_eq!(coder.routing.quota_mode, QuotaRoutingMode::PacingAware);
        assert_eq!(coder.default_binding().id, "hydrogen");
    }

    #[test]
    fn workflow_and_delegation_guardrails_roundtrip() {
        let raw = r#"
project_name = "wf"

[workflow]
auto_orchestrate = true
max_light_retries = 2
auto_rollback_on_light_escalation = true
enforce_slice_file_fence = true
require_checks_for_light = true
max_light_bloat_ratio = 3.0
critical_paths = ["crates/args0-server/src/auth.rs", "**/migrations/**"]
critical_diff_lines = 250
critical_diff_files = 6

[delegation]
policy = "approval-gated"
auto_approve_tiers = ["light"]
auto_approve_escalations = true
auto_approve_reviews = true
max_light_cycles = 3
max_role_pair_cycles = 5
"#;
        let cfg: ProjectConfig = toml::from_str(raw).unwrap();
        assert!(cfg.workflow.auto_orchestrate);
        assert_eq!(cfg.workflow.max_light_retries, 2);
        assert!((cfg.workflow.max_light_bloat_ratio - 3.0).abs() < 1e-6);
        assert_eq!(cfg.workflow.critical_diff_lines, 250);
        assert_eq!(cfg.delegation.auto_approve_tiers, vec![ModelTier::Light]);
        assert!(cfg.delegation.auto_approve_escalations);
        assert!(cfg.delegation.auto_approve_reviews);
        assert_eq!(cfg.delegation.max_light_cycles, 3);
        assert_eq!(cfg.delegation.max_role_pair_cycles, 5);
        assert_eq!(DelegationConfig::default().max_role_pair_cycles, 3);
    }

    #[test]
    fn tool_isolation_defaults_to_project_only_and_roundtrips_role_override() {
        let minimal: ProjectConfig = toml::from_str("project_name = \"iso\"\n").unwrap();
        assert_eq!(
            minimal.acp.tool_isolation.mode,
            crate::models::ToolIsolationMode::ProjectOnly
        );

        let raw = r#"
project_name = "iso"

[acp.tool_isolation]
mode = "project-only"

[[roles]]
name = "Planner"
provider = "claude-code"
tool_isolation = { mode = "project-only", allow_mcp_servers = ["posthog"], disallowed_tools = ["WebFetch"] }

[[roles]]
name = "Reviewer"
provider = "codex"
tool_isolation = { mode = "strict" }

[[roles]]
name = "Coder"
provider = "agy"
"#;
        let cfg: ProjectConfig = toml::from_str(raw).unwrap();
        let planner = cfg.roles.iter().find(|r| r.name == "Planner").unwrap();
        let planner_iso = planner.effective_tool_isolation(&cfg.acp.tool_isolation);
        assert_eq!(planner_iso.mode, crate::models::ToolIsolationMode::ProjectOnly);
        assert_eq!(planner_iso.allow_mcp_servers, vec!["posthog"]);
        assert_eq!(planner_iso.disallowed_tools, vec!["WebFetch"]);

        let reviewer = cfg.roles.iter().find(|r| r.name == "Reviewer").unwrap();
        assert_eq!(
            reviewer.effective_tool_isolation(&cfg.acp.tool_isolation).mode,
            crate::models::ToolIsolationMode::Strict
        );

        let coder = cfg.roles.iter().find(|r| r.name == "Coder").unwrap();
        assert!(coder.tool_isolation.is_none());
        assert_eq!(
            coder.effective_tool_isolation(&cfg.acp.tool_isolation).mode,
            crate::models::ToolIsolationMode::ProjectOnly
        );

        let serialized = toml::to_string_pretty(&cfg).unwrap();
        let roundtrip: ProjectConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(roundtrip.acp.tool_isolation, cfg.acp.tool_isolation);
        assert_eq!(
            roundtrip
                .roles
                .iter()
                .find(|r| r.name == "Planner")
                .unwrap()
                .tool_isolation,
            planner.tool_isolation
        );
    }
}
