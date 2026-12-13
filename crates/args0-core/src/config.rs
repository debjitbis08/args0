use crate::models::{AcpProvider, GitPolicy, Role, RoleClass, SessionMode};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectConfig {
    pub project_name: String,
    #[serde(default = "default_role_name")]
    pub default_role: String,
    #[serde(default)]
    pub git_policy: GitPolicy,
    /// Paths agents are allowed to track/commit when git_policy permits.
    #[serde(default = "default_allowed_paths")]
    pub allowed_paths: Vec<String>,
    /// Paths never tracked in Git (large artifacts, checkpoints, local state).
    #[serde(default = "default_ignore_paths")]
    pub ignore_paths: Vec<String>,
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
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            agy: default_agy_cmd(),
            claude_code: default_claude_cmd(),
            codex: default_codex_cmd(),
            custom: HashMap::new(),
            auto_approve_permissions: false,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    /// Optional external/proprietary optimizer command speaking JSON-RPC over stdio.
    #[serde(default)]
    pub external_plugin_cmd: Option<Vec<String>>,
}

impl Default for OptimizerConfig {
    fn default() -> Self {
        Self {
            max_thread_turns: default_thread_window(),
            thread_step: default_thread_step(),
            max_tool_output_chars: default_max_tool_chars(),
            external_plugin_cmd: None,
        }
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactConfig {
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
            kernel_access: true,
            want_verdict: false,
            can_record: true,
            can_search_records: true,
            can_delegate: true,
            auto_approve_permissions: None,
            standing_discipline: "Design principled, domain-general mechanisms. Propose minimal falsifiable experiments and respect the repository's AGENTS.md workflow.".into(),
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
            kernel_access: true,
            want_verdict: false,
            can_record: true,
            can_search_records: true,
            can_delegate: false,
            auto_approve_permissions: None,
            standing_discipline: "Implement changes cleanly, run unit tests and startup gates first, record compute costs, and never relax tests or gates.".into(),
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
            kernel_access: true,
            want_verdict: true,
            can_record: false,
            can_search_records: false,
            can_delegate: false,
            auto_approve_permissions: None,
            standing_discipline: "Act as a cold, independent reviewer. Check for shortcuts, seed leakage, or artifacts; recompute discriminating nulls on a kernel fork and end with a structured verdict.".into(),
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
            default_role: default_role_name(),
            git_policy: GitPolicy::ReviewGated,
            allowed_paths: default_allowed_paths(),
            ignore_paths: default_ignore_paths(),
            acp: AcpConfig::default(),
            kernel: KernelConfig::default(),
            optimizer: OptimizerConfig::default(),
            artifacts: ArtifactConfig::default(),
            backup: BackupConfig::default(),
            roles: default_roles(),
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
}

fn args0_data_base() -> PathBuf {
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
    let canonical = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    let digest = hex::encode(hasher.finalize());
    let short_hash = &digest[..12];
    let name = canonical
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("project");

    args0_data_base()
        .join("projects")
        .join(format!("{name}-{short_hash}"))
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
}
