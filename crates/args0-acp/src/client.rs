use anyhow::{Context, Result};
use args0_core::config::{AcpCommandSpec, AcpConfig};
use args0_core::interaction::{
    extract_questions_from_json_value, format_question_response_summary, parse_question_option,
    question_prompt_from_object, QuestionOption, QuestionPrompt, QuestionResponse,
};
use args0_core::models::{
    AcpProvider, Role, TokenUsage, ToolIsolationConfig, ToolIsolationMode,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::watch;

const MAX_STDERR_LINES: usize = 50;

/// Content block sent inside an ACP `session/prompt` `prompt` array.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PromptContentBlock {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

/// Standard RFC 4648 base64 encoder (used for ACP `image` content blocks).
pub fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpAvailability {
    pub agy: bool,
    pub claude_code: bool,
    pub codex: bool,
}

pub fn probe_availability(cfg: &AcpConfig) -> AcpAvailability {
    AcpAvailability {
        agy: binary_exists(&cfg.agy.program),
        claude_code: resolve_effective_command(cfg, &AcpProvider::ClaudeCode)
            .is_some_and(|spec| binary_exists(&spec.program)),
        codex: binary_exists(&cfg.codex.program),
    }
}

pub fn binary_exists(program: &str) -> bool {
    if Path::new(program).is_file() {
        return true;
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

pub fn detect_native_cli(provider: &str) -> Option<String> {
    match provider {
        "agy" if binary_exists("agy") => Some("agy".into()),
        "claude-code" if binary_exists("claude") => Some("claude".into()),
        "codex" if binary_exists("codex") => Some("codex".into()),
        "opencode" if binary_exists("opencode") => Some("opencode".into()),
        _ => None,
    }
}

pub fn inspect_external_defaults(provider: &str) -> Option<ExternalDefaultsInfo> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    inspect_external_defaults_in_home(provider, &home)
}

pub fn inspect_external_defaults_in_home(
    provider: &str,
    home_dir: &Path,
) -> Option<ExternalDefaultsInfo> {
    match provider {
        "agy" => {
            let path = home_dir
                .join(".gemini")
                .join("antigravity-cli")
                .join("settings.json");
            let exists = path.is_file();
            let mut entries = Vec::new();
            if exists {
                if let Ok(raw) = std::fs::read_to_string(&path) {
                    if let Ok(json) = serde_json::from_str::<Value>(&raw) {
                        collect_agy_safe_entries(&json, None, false, &mut entries);
                    }
                }
            }
            Some(ExternalDefaultsInfo {
                settings_path: Some(path.to_string_lossy().into_owned()),
                settings_exists: exists,
                entries,
                how_to_change: "Run `agy` in a terminal and use `/model` or `/config` (or edit `~/.gemini/antigravity-cli/settings.json`).".into(),
            })
        }
        "codex" => {
            let path = home_dir.join(".codex").join("config.toml");
            let exists = path.is_file();
            let mut entries = Vec::new();
            if exists {
                if let Ok(raw) = std::fs::read_to_string(&path) {
                    if let Ok(parsed) = toml::from_str::<toml::Value>(&raw) {
                        if let Some(tbl) = parsed.as_table() {
                            for key in [
                                "model",
                                "model_reasoning_effort",
                                "model_reasoning_summary",
                                "approval_policy",
                                "sandbox_mode",
                                "profile",
                            ] {
                                if let Some(val) = tbl.get(key).and_then(toml_scalar_to_string) {
                                    entries.push(ExternalDefaultEntry {
                                        label: key.to_string(),
                                        value: val,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            Some(ExternalDefaultsInfo {
                settings_path: Some(path.to_string_lossy().into_owned()),
                settings_exists: exists,
                entries,
                how_to_change: "Run `codex` in a terminal or edit `~/.codex/config.toml` (`model`, `model_reasoning_effort`).".into(),
            })
        }
        "claude-code" => {
            let path = home_dir.join(".claude").join("settings.json");
            let exists = path.is_file();
            let mut entries = Vec::new();
            if exists {
                if let Ok(raw) = std::fs::read_to_string(&path) {
                    if let Ok(json) = serde_json::from_str::<Value>(&raw) {
                        for key in [
                            "model",
                            "alwaysThinkingEnabled",
                            "effortLevel",
                            "thinkingLevel",
                        ] {
                            if let Some(val) = json.get(key).and_then(json_scalar_to_string) {
                                entries.push(ExternalDefaultEntry {
                                    label: key.to_string(),
                                    value: val,
                                });
                            }
                        }
                        if let Some(mode) = json
                            .pointer("/permissions/defaultMode")
                            .and_then(json_scalar_to_string)
                        {
                            entries.push(ExternalDefaultEntry {
                                label: "permissions.defaultMode".into(),
                                value: mode,
                            });
                        }
                    }
                }
            }
            Some(ExternalDefaultsInfo {
                settings_path: Some(path.to_string_lossy().into_owned()),
                settings_exists: exists,
                entries,
                how_to_change: "Run `claude` in a terminal and use `/model` or `/config` (or edit `~/.claude/settings.json`).".into(),
            })
        }
        _ => None,
    }
}

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    ["key", "token", "secret", "password", "credential", "auth", "cookie"]
        .iter()
        .any(|needle| lower.contains(needle))
}

fn is_agy_allowlisted_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "orchestrator",
        "planner",
        "executor",
        "thinking",
        "thought",
        "reasoning",
        "effort",
        "model",
        "agentmode",
        "toolpermission",
        "sandbox",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn collect_agy_safe_entries(
    val: &Value,
    prefix: Option<&str>,
    parent_allowlisted: bool,
    out: &mut Vec<ExternalDefaultEntry>,
) {
    if out.len() >= 40 {
        return;
    }
    let Some(obj) = val.as_object() else {
        return;
    };
    let mut keys: Vec<&String> = obj.keys().collect();
    keys.sort();
    for k in keys {
        if out.len() >= 40 {
            break;
        }
        if is_secret_key(k) {
            continue;
        }
        let allow = parent_allowlisted || is_agy_allowlisted_key(k);
        let full_key = match prefix {
            Some(p) => format!("{p}.{k}"),
            None => k.clone(),
        };
        let child = &obj[k];
        if child.is_object() {
            collect_agy_safe_entries(child, Some(&full_key), allow, out);
        } else if allow {
            if let Some(s) = json_scalar_to_string(child) {
                out.push(ExternalDefaultEntry {
                    label: full_key,
                    value: s,
                });
            }
        }
    }
}

fn json_scalar_to_string(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        Some(s.to_string())
    } else if let Some(b) = v.as_bool() {
        Some(b.to_string())
    } else if let Some(n) = v.as_i64() {
        Some(n.to_string())
    } else if let Some(n) = v.as_u64() {
        Some(n.to_string())
    } else {
        v.as_f64().map(|n| n.to_string())
    }
}

fn toml_scalar_to_string(v: &toml::Value) -> Option<String> {
    match v {
        toml::Value::String(s) => Some(s.clone()),
        toml::Value::Integer(n) => Some(n.to_string()),
        toml::Value::Float(f) => Some(f.to_string()),
        toml::Value::Boolean(b) => Some(b.to_string()),
        _ => None,
    }
}

pub fn resolve_command<'a>(cfg: &'a AcpConfig, provider: &AcpProvider) -> Option<&'a AcpCommandSpec> {
    match provider {
        AcpProvider::Agy => Some(&cfg.agy),
        AcpProvider::ClaudeCode => Some(&cfg.claude_code),
        AcpProvider::Codex => Some(&cfg.codex),
        AcpProvider::Custom(name) => cfg.custom.get(name),
    }
}

pub fn resolve_effective_command(cfg: &AcpConfig, provider: &AcpProvider) -> Option<AcpCommandSpec> {
    let spec = resolve_command(cfg, provider)?.clone();
    if matches!(provider, AcpProvider::ClaudeCode)
        && spec.program == "claude-agent-acp"
        && !binary_exists(&spec.program)
        && binary_exists("claude-acp")
    {
        return Some(AcpCommandSpec {
            program: "claude-acp".into(),
            args: spec.args,
            env: spec.env,
        });
    }
    Some(spec)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthMethodInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentConfigChoice {
    pub value: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfigOption {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    pub option_type: String,
    pub current_value: Value,
    #[serde(default)]
    pub options: Vec<AgentConfigChoice>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentModelInfo {
    pub model_id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentModeInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionInitInfo {
    pub session_id: String,
    #[serde(default)]
    pub config_options: Vec<AgentConfigOption>,
    #[serde(default)]
    pub models: Vec<AgentModelInfo>,
    #[serde(default)]
    pub current_model_id: Option<String>,
    #[serde(default)]
    pub modes: Vec<AgentModeInfo>,
    #[serde(default)]
    pub current_mode_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExternalDefaultEntry {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct ExternalDefaultsInfo {
    #[serde(default)]
    pub settings_path: Option<String>,
    #[serde(default)]
    pub settings_exists: bool,
    #[serde(default)]
    pub entries: Vec<ExternalDefaultEntry>,
    #[serde(default)]
    pub how_to_change: String,
}

pub fn provider_display_name(provider: &str) -> String {
    match provider {
        "agy" => "Antigravity".into(),
        "claude-code" => "Claude Code".into(),
        "codex" => "Codex".into(),
        "opencode" => "OpenCode".into(),
        other => other.to_string(),
    }
}

pub fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaMeter {
    pub meter_id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub used_percent: Option<f64>,
    #[serde(default)]
    pub used: Option<f64>,
    #[serde(default)]
    pub limit: Option<f64>,
    #[serde(default)]
    pub remaining: Option<f64>,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub window: Option<String>,
    #[serde(default)]
    pub resets_at: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaPool {
    pub pool_id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub meters: Vec<QuotaMeter>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderQuota {
    pub provider: String,
    pub display_name: String,
    pub available: bool,
    pub supported: bool,
    pub source: String,
    pub loading: bool,
    pub fetched: bool,
    #[serde(default)]
    pub updated_at_ms: Option<i64>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub pools: Vec<QuotaPool>,
}

impl ProviderQuota {
    pub fn initial(provider: &str, available: bool) -> Self {
        Self {
            provider: provider.to_string(),
            display_name: provider_display_name(provider),
            available,
            supported: false,
            source: "none".to_string(),
            loading: false,
            fetched: false,
            updated_at_ms: None,
            error: None,
            pools: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderCatalog {
    pub provider: String,
    pub program: String,
    pub available: bool,
    pub probing: bool,
    pub probed: bool,
    #[serde(default)]
    pub agent_name: Option<String>,
    #[serde(default)]
    pub agent_version: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub config_options: Vec<AgentConfigOption>,
    #[serde(default)]
    pub models: Vec<AgentModelInfo>,
    #[serde(default)]
    pub current_model_id: Option<String>,
    #[serde(default)]
    pub model_config_id: Option<String>,
    #[serde(default)]
    pub modes: Vec<AgentModeInfo>,
    #[serde(default)]
    pub current_mode_id: Option<String>,
    #[serde(default)]
    pub mode_config_id: Option<String>,
    #[serde(default)]
    pub thinking_config_id: Option<String>,
    #[serde(default)]
    pub thinking_levels: Vec<AgentConfigChoice>,
    #[serde(default)]
    pub current_thinking_level: Option<String>,
    #[serde(default)]
    pub auth_methods: Vec<AuthMethodInfo>,
    #[serde(default)]
    pub latency_ms: Option<u64>,
    #[serde(default)]
    pub native_cli_detected: Option<String>,
    #[serde(default)]
    pub external_defaults: Option<ExternalDefaultsInfo>,
    #[serde(default)]
    pub supports_quota: bool,
    #[serde(skip)]
    pub initial_quota_pools: Option<Vec<QuotaPool>>,
}

impl ProviderCatalog {
    pub fn unprobed(provider: &str, program: &str, available: bool) -> Self {
        Self {
            provider: provider.to_string(),
            program: program.to_string(),
            available,
            probing: false,
            probed: false,
            agent_name: None,
            agent_version: None,
            error: None,
            config_options: Vec::new(),
            models: Vec::new(),
            current_model_id: None,
            model_config_id: None,
            modes: Vec::new(),
            current_mode_id: None,
            mode_config_id: None,
            thinking_config_id: None,
            thinking_levels: Vec::new(),
            current_thinking_level: None,
            auth_methods: Vec::new(),
            latency_ms: None,
            native_cli_detected: detect_native_cli(provider),
            external_defaults: inspect_external_defaults(provider),
            supports_quota: false,
            initial_quota_pools: None,
        }
    }

    pub fn from_session_init(
        provider: &str,
        program: &str,
        agent_info: &Value,
        init: &SessionInitInfo,
    ) -> Self {
        let agent_name = agent_info
            .get("name")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let agent_version = agent_info
            .get("version")
            .and_then(Value::as_str)
            .map(ToString::to_string);

        let model_config_id = find_model_config_option(&init.config_options).map(|o| o.id.clone());
        let mode_config_id = find_mode_config_option(&init.config_options).map(|o| o.id.clone());
        let thinking_opt = extract_thinking_option(&init.config_options);
        let thinking_config_id = thinking_opt.map(|o| o.id.clone());
        let thinking_levels = thinking_opt.map(|o| o.options.clone()).unwrap_or_default();
        let current_thinking_level = thinking_opt.and_then(|o| value_as_option_str(&o.current_value));

        Self {
            provider: provider.to_string(),
            program: program.to_string(),
            available: true,
            probing: false,
            probed: true,
            agent_name,
            agent_version,
            error: None,
            config_options: init.config_options.clone(),
            models: init.models.clone(),
            current_model_id: init.current_model_id.clone(),
            model_config_id,
            modes: init.modes.clone(),
            current_mode_id: init.current_mode_id.clone(),
            mode_config_id,
            thinking_config_id,
            thinking_levels,
            current_thinking_level,
            auth_methods: Vec::new(),
            latency_ms: None,
            native_cli_detected: detect_native_cli(provider),
            external_defaults: inspect_external_defaults(provider),
            supports_quota: false,
            initial_quota_pools: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub tool_call: Value,
    pub options: Vec<PermissionOption>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PermissionDecision {
    Selected { option_id: String },
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpEnvVar {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpHttpHeader {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum McpServerSpec {
    Http {
        #[serde(rename = "type")]
        kind: String,
        name: String,
        url: String,
        #[serde(default)]
        headers: Vec<McpHttpHeader>,
    },
    Sse {
        #[serde(rename = "type")]
        kind: String,
        name: String,
        url: String,
        #[serde(default)]
        headers: Vec<McpHttpHeader>,
    },
    Stdio {
        name: String,
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: Vec<McpEnvVar>,
    },
}

impl McpServerSpec {
    pub fn stdio(
        name: impl Into<String>,
        command: impl Into<String>,
        args: Vec<String>,
        env: Vec<McpEnvVar>,
    ) -> Self {
        Self::Stdio {
            name: name.into(),
            command: command.into(),
            args,
            env,
        }
    }

    pub fn http(
        name: impl Into<String>,
        url: impl Into<String>,
        headers: Vec<McpHttpHeader>,
    ) -> Self {
        Self::Http {
            kind: "http".to_string(),
            name: name.into(),
            url: url.into(),
            headers,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptOutcome {
    pub full_text: String,
    pub stop_reason: String,
    pub usage: Option<TokenUsage>,
}

/// JSON-RPC 2.0 over stdio client for ACP-compliant coding agents
/// (`agy acp`, `claude-acp`, `codex-acp`), using the user's own CLI subscription.
pub struct AcpSession {
    child: Child,
    pgid: Option<u32>,
    tree_killed: Arc<AtomicBool>,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    pub session_id: Option<String>,
    pub agent_capabilities: Value,
    pub agent_info: Value,
    pub auth_methods: Vec<AuthMethodInfo>,
    pub init_info: Option<SessionInitInfo>,
    pub cwd: PathBuf,
    recent_stderr: Arc<Mutex<VecDeque<String>>>,
}

fn kill_acp_process_tree_once(pgid: Option<u32>, tree_killed: &AtomicBool) {
    if tree_killed
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let Some(pid) = pgid else {
        return;
    };
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

impl Drop for AcpSession {
    fn drop(&mut self) {
        if self.child.id().is_some() {
            kill_acp_process_tree_once(self.pgid, &self.tree_killed);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AcpEvent {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    ToolCall {
        tool_call_id: String,
        title: String,
        kind: Option<String>,
        status: String,
        input: Value,
    },
    ToolCallUpdate {
        tool_call_id: String,
        status: Option<String>,
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
        output: Value,
    },
    Usage {
        usage: TokenUsage,
    },
    QuotaStatusUpdate {
        pools: Vec<QuotaPool>,
    },
    Completed {
        full_text: String,
        stop_reason: String,
    },
    RawNotification {
        method: String,
        params: Value,
    },
}

fn is_valid_env_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn expand_env_value_with<F: Fn(&str) -> Option<String>>(val: &str, lookup: &F) -> String {
    let mut out = String::with_capacity(val.len());
    let mut rest = val;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after_prefix = &rest[start + 2..];
        if let Some(close) = after_prefix.find('}') {
            let name = &after_prefix[..close];
            if is_valid_env_var_name(name) {
                if let Some(resolved) = lookup(name) {
                    out.push_str(&resolved);
                } else {
                    out.push_str(&rest[start..start + 2 + close + 1]);
                }
                rest = &after_prefix[close + 1..];
                continue;
            }
        }
        out.push_str("${");
        rest = after_prefix;
    }
    out.push_str(rest);
    out
}

fn expand_acp_env_with<F: Fn(&str) -> Option<String>>(
    env_map: &HashMap<String, String>,
    lookup: F,
) -> HashMap<String, String> {
    env_map
        .iter()
        .map(|(k, v)| (k.clone(), expand_env_value_with(v, &lookup)))
        .collect()
}

/// Expand `${VAR}` references in an ACP command's environment map from the host environment.
/// Performs a single non-recursive pass and preserves missing or invalid placeholders verbatim.
///
/// Variables resolve against the environment of the process that spawns the agent: the
/// args0 server for local runs, or the runner daemon for remote runs (set keys there).
/// Values merged in from `[worktree].env` are also expanded (after worktree placeholders).
/// There is no escape syntax; a literal `${NAME}` is only preserved when `NAME` is unset.
pub fn expand_acp_env(env_map: &HashMap<String, String>) -> HashMap<String, String> {
    expand_acp_env_with(env_map, |k| std::env::var(k).ok())
}

/// Whether `program` launches the Antigravity CLI (`agy`), by executable basename.
fn is_agy_program(program: &str) -> bool {
    Path::new(program)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("agy"))
}

/// Resolves the git common dir (e.g. `<repo>/.git`) for `cwd` when it lies outside `cwd`,
/// which is the case for linked worktrees whose `.git` is a `gitdir:` pointer file.
async fn external_git_common_dir(cwd: &Path) -> Option<PathBuf> {
    if !cwd.join(".git").is_file() {
        return None;
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    let dir = PathBuf::from(raw);
    let dir = dir.canonicalize().unwrap_or(dir);
    let canon_cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    (!dir.starts_with(&canon_cwd)).then_some(dir)
}

/// Extra CLI args granting an agent access to the repository's git metadata.
///
/// Antigravity's terminal sandbox confines commands to the session workspace (`cwd`). In a
/// linked worktree, `.git` points into `<repo>/.git/worktrees/<slug>`, outside that sandbox,
/// so every `git` command fails with "not a git repository". Adding the git common dir to the
/// workspace via `--add-dir` makes git usable inside the sandbox.
fn agent_workspace_extra_args(spec: &AcpCommandSpec, git_common_dir: Option<&Path>) -> Vec<String> {
    let Some(dir) = git_common_dir else {
        return Vec::new();
    };
    if !is_agy_program(&spec.program) {
        return Vec::new();
    }
    let dir = dir.to_string_lossy().into_owned();
    let already = spec.args.windows(2).any(|w| w[0] == "--add-dir" && w[1] == dir)
        || spec.args.iter().any(|a| *a == format!("--add-dir={dir}"));
    if already {
        return Vec::new();
    }
    vec!["--add-dir".into(), dir]
}

/// Provider-specific spawn arguments and ACP `session/new` / `session/load` `_meta`
/// derived from a role's effective `ToolIsolationConfig`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProviderIsolationArgs {
    pub extra_args: Vec<String>,
    pub session_meta: Option<Value>,
    /// Allowlisted ambient MCP servers re-injected through ACP `session/new` / `session/load`
    /// for providers whose isolation drops them wholesale (Claude Code).
    pub mcp_servers: Vec<McpServerSpec>,
}

/// An MCP server declared in an agent CLI's own configuration files.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiscoveredMcpServer {
    pub name: String,
    /// `user` for CLI-global config, `project` for repository-local config.
    pub scope: &'static str,
    /// `stdio`, `http`, or `sse`.
    pub transport: String,
    /// `false` when the provider config itself disables the server.
    pub enabled: bool,
    pub source: String,
}

/// Name reserved for the args0 workbench MCP server injected into every session.
const ARGS0_MCP_NAME: &str = "args0";

fn codex_home_dir(
    spec: &AcpCommandSpec,
    home_dir: Option<&Path>,
    env_codex_home: Option<&Path>,
) -> Option<PathBuf> {
    expand_acp_env(&spec.env)
        .get("CODEX_HOME")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| env_codex_home.map(Path::to_path_buf))
        .or_else(|| home_dir.map(|h| h.join(".codex")))
}

fn read_codex_mcp_servers(path: &Path) -> Vec<(String, toml::Value)> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| toml::from_str::<toml::Value>(&raw).ok())
        .and_then(|parsed| parsed.get("mcp_servers").and_then(toml::Value::as_table).cloned())
        .map(|table| table.into_iter().collect())
        .unwrap_or_default()
}

fn read_claude_mcp_servers(path: &Path) -> Vec<(String, Value)> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|parsed| parsed.get("mcpServers").and_then(Value::as_object).cloned())
        .map(|map| map.into_iter().collect())
        .unwrap_or_default()
}

fn claude_mcp_transport(entry: &Value) -> String {
    match entry.get("type").and_then(Value::as_str) {
        Some(kind) => kind.to_string(),
        None if entry.get("url").is_some() || entry.get("serverUrl").is_some() => {
            "http".to_string()
        }
        None => "stdio".to_string(),
    }
}

fn agy_gemini_dir(spec: &AcpCommandSpec, home_dir: Option<&Path>) -> Option<PathBuf> {
    let mut dir: Option<&str> = None;
    let mut iter = spec.args.iter();
    while let Some(arg) = iter.next() {
        if let Some(val) = arg
            .strip_prefix("--gemini-dir=")
            .or_else(|| arg.strip_prefix("--gemini_dir="))
        {
            dir = Some(val);
        } else if arg == "--gemini-dir" || arg == "--gemini_dir" {
            if let Some(val) = iter.next() {
                dir = Some(val.as_str());
            }
        }
    }
    let rel_or_abs = dir.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(".gemini");
    let path = Path::new(rel_or_abs);
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        home_dir.map(|h| h.join(path))
    }
}

/// Convert a Claude Code `mcpServers` entry into an ACP server spec, expanding `${VAR}`
/// placeholders from the spawning process environment.
fn claude_mcp_spec(name: &str, entry: &Value) -> Option<McpServerSpec> {
    let lookup = |k: &str| std::env::var(k).ok();
    let expand = |v: &str| expand_env_value_with(v, &lookup);
    let pairs = |key: &str| -> Vec<(String, String)> {
        entry
            .get(key)
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), expand(v))))
                    .collect()
            })
            .unwrap_or_default()
    };
    match claude_mcp_transport(entry).as_str() {
        "stdio" => {
            let command = entry.get("command")?.as_str()?;
            let args = entry
                .get("args")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(expand).collect())
                .unwrap_or_default();
            let env = pairs("env")
                .into_iter()
                .map(|(name, value)| McpEnvVar { name, value })
                .collect();
            Some(McpServerSpec::stdio(name, expand(command), args, env))
        }
        kind @ ("http" | "sse") => {
            let url = expand(entry.get("url")?.as_str()?);
            let headers = pairs("headers")
                .into_iter()
                .map(|(name, value)| McpHttpHeader { name, value })
                .collect();
            Some(if kind == "http" {
                McpServerSpec::http(name, url, headers)
            } else {
                McpServerSpec::Sse {
                    kind: "sse".to_string(),
                    name: name.to_string(),
                    url,
                    headers,
                }
            })
        }
        _ => None,
    }
}

/// List MCP servers configured in a provider's own user-level and project-level config,
/// using `$HOME` / `$CODEX_HOME`.
pub fn discover_provider_mcp_servers(
    provider: &AcpProvider,
    spec: &AcpCommandSpec,
    project_dir: Option<&Path>,
) -> Option<Vec<DiscoveredMcpServer>> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let env_codex_home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    discover_provider_mcp_servers_in_home(
        provider,
        spec,
        home.as_deref(),
        env_codex_home.as_deref(),
        project_dir,
    )
}

/// Pure variant of `discover_provider_mcp_servers`. Returns `None` for providers whose
/// MCP configuration args0 cannot read.
pub fn discover_provider_mcp_servers_in_home(
    provider: &AcpProvider,
    spec: &AcpCommandSpec,
    home_dir: Option<&Path>,
    env_codex_home: Option<&Path>,
    project_dir: Option<&Path>,
) -> Option<Vec<DiscoveredMcpServer>> {
    let mut out = Vec::new();
    match provider {
        AcpProvider::Codex => {
            let mut sources = Vec::new();
            if let Some(ch) = codex_home_dir(spec, home_dir, env_codex_home) {
                sources.push(("user", ch.join("config.toml")));
            }
            if let Some(dir) = project_dir {
                sources.push(("project", dir.join(".codex").join("config.toml")));
            }
            for (scope, path) in sources {
                for (name, entry) in read_codex_mcp_servers(&path) {
                    out.push(DiscoveredMcpServer {
                        name,
                        scope,
                        transport: if entry.get("url").is_some() { "http" } else { "stdio" }
                            .to_string(),
                        enabled: entry
                            .get("enabled")
                            .and_then(toml::Value::as_bool)
                            .unwrap_or(true),
                        source: path.display().to_string(),
                    });
                }
            }
        }
        AcpProvider::ClaudeCode => {
            let mut sources = Vec::new();
            if let Some(home) = home_dir {
                sources.push(("user", home.join(".claude.json")));
            }
            if let Some(dir) = project_dir {
                sources.push(("project", dir.join(".mcp.json")));
            }
            for (scope, path) in sources {
                for (name, entry) in read_claude_mcp_servers(&path) {
                    out.push(DiscoveredMcpServer {
                        transport: claude_mcp_transport(&entry),
                        enabled: entry.get("disabled").and_then(Value::as_bool) != Some(true),
                        name,
                        scope,
                        source: path.display().to_string(),
                    });
                }
            }
        }
        AcpProvider::Agy => {
            if let Some(gemini_dir) = agy_gemini_dir(spec, home_dir) {
                let path = gemini_dir.join("config").join("mcp_config.json");
                for (name, entry) in read_claude_mcp_servers(&path) {
                    out.push(DiscoveredMcpServer {
                        transport: claude_mcp_transport(&entry),
                        enabled: entry.get("disabled").and_then(Value::as_bool) != Some(true),
                        name,
                        scope: "user",
                        source: path.display().to_string(),
                    });
                }
            }
        }
        AcpProvider::Custom(_) => return None,
    }
    out.retain(|server| server.name != ARGS0_MCP_NAME);
    out.sort_by(|a, b| (a.scope, &a.name).cmp(&(b.scope, &b.name)));
    Some(out)
}

/// Resolve provider-specific ambient MCP/skill isolation arguments using `$HOME` / `$CODEX_HOME`.
pub fn resolve_provider_isolation(
    provider: &AcpProvider,
    spec: &AcpCommandSpec,
    policy: &ToolIsolationConfig,
) -> ProviderIsolationArgs {
    resolve_provider_isolation_for_cwd(provider, spec, policy, None)
}

/// Resolve provider-specific ambient MCP/skill isolation arguments for a specific worktree `cwd`.
pub fn resolve_provider_isolation_for_cwd(
    provider: &AcpProvider,
    spec: &AcpCommandSpec,
    policy: &ToolIsolationConfig,
    cwd: Option<&Path>,
) -> ProviderIsolationArgs {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let env_codex_home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    resolve_provider_isolation_in_home(
        provider,
        spec,
        policy,
        home.as_deref(),
        env_codex_home.as_deref(),
        cwd,
    )
}

/// Pure, testable variant of `resolve_provider_isolation` with explicit `home_dir`,
/// `env_codex_home`, and worktree `cwd`.
pub fn resolve_provider_isolation_in_home(
    provider: &AcpProvider,
    spec: &AcpCommandSpec,
    policy: &ToolIsolationConfig,
    home_dir: Option<&Path>,
    env_codex_home: Option<&Path>,
    cwd: Option<&Path>,
) -> ProviderIsolationArgs {
    let mut out = ProviderIsolationArgs::default();
    let disallowed: Vec<String> = policy
        .disallowed_tools
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    match provider {
        AcpProvider::ClaudeCode => {
            let mut opts = serde_json::Map::new();
            match policy.mode {
                ToolIsolationMode::Inherit => {}
                ToolIsolationMode::ProjectOnly => {
                    opts.insert(
                        "settingSources".to_string(),
                        serde_json::json!(["project", "local"]),
                    );
                }
                ToolIsolationMode::Strict => {
                    opts.insert("settingSources".to_string(), serde_json::json!([]));
                }
            }
            if policy.mode != ToolIsolationMode::Inherit {
                let allow: HashSet<&str> = policy
                    .allow_mcp_servers
                    .iter()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty() && *s != ARGS0_MCP_NAME)
                    .collect();
                // `project-only` keeps `.mcp.json` via `settingSources`; `strict` drops it, so
                // allowlisted project servers are re-injected too (project wins on name clash).
                let mut sources = Vec::new();
                if let Some(home) = home_dir {
                    sources.push(home.join(".claude.json"));
                }
                if policy.mode == ToolIsolationMode::Strict {
                    if let Some(work_dir) = cwd {
                        sources.push(work_dir.join(".mcp.json"));
                    }
                }
                let mut selected = std::collections::BTreeMap::new();
                if !allow.is_empty() {
                    for path in sources {
                        for (name, entry) in read_claude_mcp_servers(&path) {
                            if allow.contains(name.as_str()) {
                                if let Some(server) = claude_mcp_spec(&name, &entry) {
                                    selected.insert(name, server);
                                }
                            }
                        }
                    }
                }
                out.mcp_servers = selected.into_values().collect();
            }
            if !disallowed.is_empty() {
                opts.insert(
                    "disallowedTools".to_string(),
                    Value::Array(disallowed.into_iter().map(Value::String).collect()),
                );
            }
            if !opts.is_empty() {
                out.session_meta = Some(serde_json::json!({
                    "claudeCode": {
                        "options": Value::Object(opts)
                    }
                }));
            }
        }
        AcpProvider::Agy => {
            if matches!(
                policy.mode,
                ToolIsolationMode::ProjectOnly | ToolIsolationMode::Strict
            ) {
                // Only skip if `--include-default-customizations=false` is already the last
                // effective setting in `spec.args`; an explicit `=true` must NOT bypass
                // `project-only` / `strict` isolation.
                let last_flag = spec
                    .args
                    .iter()
                    .rev()
                    .find(|a| {
                        a.as_str() == "--include-default-customizations"
                            || a.starts_with("--include-default-customizations=")
                    })
                    .map(String::as_str);
                if last_flag != Some("--include-default-customizations=false") {
                    out.extra_args
                        .push("--include-default-customizations=false".to_string());
                }
            }
        }
        AcpProvider::Codex => {
            if matches!(
                policy.mode,
                ToolIsolationMode::ProjectOnly | ToolIsolationMode::Strict
            ) {
                let allow: HashSet<String> = policy
                    .allow_mcp_servers
                    .iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();

                let codex_home = codex_home_dir(spec, home_dir, env_codex_home);

                let mut config_paths = Vec::new();
                let mut skill_roots = Vec::new();
                if let Some(ref ch) = codex_home {
                    config_paths.push(ch.join("config.toml"));
                    skill_roots.push(ch.join("skills"));
                }
                if let Some(home) = home_dir {
                    skill_roots.push(home.join(".agents").join("skills"));
                }
                if policy.mode == ToolIsolationMode::Strict {
                    if let Some(work_dir) = cwd {
                        config_paths.push(work_dir.join(".codex").join("config.toml"));
                        skill_roots.push(work_dir.join(".codex").join("skills"));
                        skill_roots.push(work_dir.join(".agents").join("skills"));
                    }
                }

                let mut server_names = std::collections::BTreeSet::new();
                for cfg_path in config_paths {
                    for (name, _) in read_codex_mcp_servers(&cfg_path) {
                        server_names.insert(name);
                    }
                }

                // Use a single TOML inline-table override (`mcp_servers={...}`) instead of
                // dotted `-c mcp_servers.<name>.enabled=false` paths, because Codex splits `-c`
                // keys on literal `.` and rejects quoted dotted segments like `mcp_servers."my.server"`.
                let disabled_entries: Vec<String> = server_names
                    .into_iter()
                    .filter(|name| !allow.contains(name.as_str()))
                    .map(|name| format!("{}={{enabled=false}}", format_toml_key(&name)))
                    .collect();
                if !disabled_entries.is_empty() {
                    let override_expr = format!("mcp_servers={{{}}}", disabled_entries.join(","));
                    push_codex_config_override(spec, &mut out.extra_args, override_expr);
                }

                // Disable ambient Codex plugins and apps/connectors under `project-only` / `strict`.
                push_codex_config_override(
                    spec,
                    &mut out.extra_args,
                    "features.plugins=false".to_string(),
                );
                push_codex_config_override(
                    spec,
                    &mut out.extra_args,
                    "features.apps=false".to_string(),
                );

                // Disable discovered ambient user skills (and project skills under `strict`).
                let mut skill_files = std::collections::BTreeSet::new();
                let mut visited_dirs = std::collections::HashSet::new();
                for root in skill_roots {
                    collect_codex_skill_files(&root, &mut skill_files, &mut visited_dirs, 6);
                }
                if !skill_files.is_empty() {
                    let entries: Vec<String> = skill_files
                        .into_iter()
                        .map(|p| {
                            format!(
                                "{{path={},enabled=false}}",
                                format_toml_string(&p.to_string_lossy())
                            )
                        })
                        .collect();
                    let override_expr = format!("skills.config=[{}]", entries.join(","));
                    push_codex_config_override(spec, &mut out.extra_args, override_expr);
                }
            }
        }
        AcpProvider::Custom(_) => {}
    }

    out
}

fn push_codex_config_override(
    spec: &AcpCommandSpec,
    extra_args: &mut Vec<String>,
    override_expr: String,
) {
    let already = spec
        .args
        .windows(2)
        .any(|w| (w[0] == "-c" || w[0] == "--config") && w[1] == override_expr);
    if !already {
        extra_args.push("-c".to_string());
        extra_args.push(override_expr);
    }
}

fn format_toml_key(name: &str) -> String {
    let bare_ok = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if bare_ok {
        name.to_string()
    } else {
        format_toml_string(name)
    }
}

fn format_toml_string(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn collect_codex_skill_files(
    dir: &Path,
    out: &mut std::collections::BTreeSet<PathBuf>,
    visited_dirs: &mut std::collections::HashSet<PathBuf>,
    depth_remaining: usize,
) {
    let Ok(canon_dir) = std::fs::canonicalize(dir) else {
        return;
    };
    if !visited_dirs.insert(canon_dir) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // Follow symlinks (Codex discovers symlinked skill directories and files),
        // while `visited_dirs` prevents symlink cycles and broken symlinks are skipped.
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.is_file() {
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == "SKILL.md")
            {
                out.insert(path);
            }
        } else if meta.is_dir() && depth_remaining > 0 {
            collect_codex_skill_files(&path, out, visited_dirs, depth_remaining - 1);
        }
    }
}

impl AcpSession {
    pub async fn spawn(spec: &AcpCommandSpec, cwd: &Path) -> Result<Self> {
        Self::spawn_with_extra_args(spec, cwd, &[]).await
    }

    pub async fn spawn_with_extra_args(
        spec: &AcpCommandSpec,
        cwd: &Path,
        caller_extra_args: &[String],
    ) -> Result<Self> {
        let extra_args = if is_agy_program(&spec.program) {
            agent_workspace_extra_args(spec, external_git_common_dir(cwd).await.as_deref())
        } else {
            Vec::new()
        };
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .args(&extra_args)
            .args(caller_extra_args)
            .current_dir(cwd)
            .envs(expand_acp_env(&spec.env))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed spawning ACP agent `{}`", spec.program))?;
        let pgid = child.id();
        let tree_killed = Arc::new(AtomicBool::new(false));
        let stdin = child.stdin.take().context("missing ACP stdin")?;
        let stdout = BufReader::new(child.stdout.take().context("missing ACP stdout")?);
        let stderr = child.stderr.take().context("missing ACP stderr")?;

        let recent_stderr = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)));
        let stderr_buf = Arc::clone(&recent_stderr);
        let prog_name = spec.program.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end();
                        if !trimmed.is_empty() {
                            tracing::debug!(program = %prog_name, stderr = %trimmed, "ACP stderr");
                            let mut q = stderr_buf.lock().unwrap();
                            if q.len() >= MAX_STDERR_LINES {
                                q.pop_front();
                            }
                            q.push_back(trimmed.to_string());
                        }
                    }
                }
            }
        });

        Ok(Self {
            child,
            pgid,
            tree_killed,
            stdin,
            stdout,
            next_id: 1,
            session_id: None,
            agent_capabilities: Value::Null,
            agent_info: Value::Null,
            auth_methods: Vec::new(),
            init_info: None,
            cwd: cwd.to_path_buf(),
            recent_stderr,
        })
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn supports_load_session(&self) -> bool {
        self.agent_capabilities
            .get("loadSession")
            .and_then(Value::as_bool)
            == Some(true)
            || self
                .agent_capabilities
                .get("load_session")
                .and_then(Value::as_bool)
                == Some(true)
            || self
                .agent_capabilities
                .pointer("/sessionCapabilities/load")
                .is_some()
            || self
                .agent_capabilities
                .pointer("/session_capabilities/load")
                .is_some()
    }

    pub fn supports_close_session(&self) -> bool {
        self.agent_capabilities
            .pointer("/sessionCapabilities/close")
            .is_some()
            || self
                .agent_capabilities
                .pointer("/session_capabilities/close")
                .is_some()
    }

    pub fn supports_http_mcp(&self) -> bool {
        self.agent_capabilities
            .pointer("/mcpCapabilities/http")
            .and_then(Value::as_bool)
            == Some(true)
            || self
                .agent_capabilities
                .pointer("/mcp_capabilities/http")
                .and_then(Value::as_bool)
                == Some(true)
    }

    pub fn supports_quota(&self) -> bool {
        self.agent_capabilities
            .get("quota")
            .is_some_and(|v| !v.is_null())
    }

    pub async fn quota_status(&mut self) -> Result<Vec<QuotaPool>> {
        let res = self.rpc_call("quota/status", serde_json::json!({})).await?;
        Ok(parse_quota_pools(&res))
    }

    pub async fn initialize(&mut self) -> Result<Value> {
        // Leave `fs` and `terminal` unadvertised so ACP agents execute tools directly
        // inside our isolated worktree `cwd` instead of issuing client-side fs/terminal RPCs.
        let res = self
            .rpc_call(
                "initialize",
                serde_json::json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {
                        "name": "args0",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            )
            .await?;
        self.agent_capabilities = res
            .get("agentCapabilities")
            .cloned()
            .unwrap_or(Value::Null);
        self.agent_info = res.get("agentInfo").cloned().unwrap_or(Value::Null);
        self.auth_methods = parse_auth_methods(&res);
        Ok(res)
    }

    pub async fn new_session_detailed(&mut self, cwd: &Path) -> Result<SessionInitInfo> {
        self.new_session_with_mcp(cwd, &[]).await
    }

    pub async fn new_session_with_mcp(
        &mut self,
        cwd: &Path,
        mcp_servers: &[McpServerSpec],
    ) -> Result<SessionInitInfo> {
        self.new_session_with_mcp_and_meta(cwd, mcp_servers, None)
            .await
    }

    pub async fn new_session_with_mcp_and_meta(
        &mut self,
        cwd: &Path,
        mcp_servers: &[McpServerSpec],
        session_meta: Option<&Value>,
    ) -> Result<SessionInitInfo> {
        let mut params = serde_json::json!({
            "cwd": cwd.to_string_lossy(),
            "mcpServers": mcp_servers
        });
        if let Some(meta) = session_meta {
            if let Some(obj) = params.as_object_mut() {
                obj.insert("_meta".to_string(), meta.clone());
            }
        }
        let (res, pending_cfg) = self.rpc_call_with_updates("session/new", params).await?;
        let sid = res
            .get("sessionId")
            .and_then(Value::as_str)
            .context("ACP session/new missing sessionId")?
            .to_string();
        let mut info = parse_session_init_info(&res, pending_cfg.as_ref());
        info.session_id = sid.clone();
        self.session_id = Some(sid);
        self.cwd = cwd.to_path_buf();
        self.init_info = Some(info.clone());
        Ok(info)
    }

    pub async fn new_session(&mut self, cwd: &Path) -> Result<String> {
        let info = self.new_session_detailed(cwd).await?;
        Ok(info.session_id)
    }

    pub async fn load_session(&mut self, session_id: &str, cwd: &Path) -> Result<bool> {
        self.load_session_with_mcp(session_id, cwd, &[]).await
    }

    pub async fn load_session_with_mcp(
        &mut self,
        session_id: &str,
        cwd: &Path,
        mcp_servers: &[McpServerSpec],
    ) -> Result<bool> {
        self.load_session_with_mcp_and_meta(session_id, cwd, mcp_servers, None)
            .await
    }

    pub async fn load_session_with_mcp_and_meta(
        &mut self,
        session_id: &str,
        cwd: &Path,
        mcp_servers: &[McpServerSpec],
        session_meta: Option<&Value>,
    ) -> Result<bool> {
        let mut params = serde_json::json!({
            "sessionId": session_id,
            "cwd": cwd.to_string_lossy(),
            "mcpServers": mcp_servers
        });
        if let Some(meta) = session_meta {
            if let Some(obj) = params.as_object_mut() {
                obj.insert("_meta".to_string(), meta.clone());
            }
        }
        match self.rpc_call_with_updates("session/load", params).await {
            Ok((res, pending_cfg)) => {
                let resolved_sid = res
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or(session_id)
                    .to_string();
                let mut info = parse_session_init_info(&res, pending_cfg.as_ref());
                info.session_id = resolved_sid.clone();
                self.session_id = Some(resolved_sid);
                self.cwd = cwd.to_path_buf();
                self.init_info = Some(info);
                Ok(true)
            }
            Err(err) => {
                tracing::warn!(session_id = %session_id, error = %err, "ACP session/load failed; falling back to new session");
                Ok(false)
            }
        }
    }

    pub async fn set_config_option(
        &mut self,
        config_id: &str,
        value: Value,
    ) -> Result<Option<Vec<AgentConfigOption>>> {
        let sid = self
            .session_id
            .clone()
            .context("ACP session not initialized (call new_session first)")?;
        let (res, pending_cfg) = self
            .rpc_call_with_updates(
                "session/set_config_option",
                serde_json::json!({
                    "sessionId": sid,
                    "configId": config_id,
                    "value": value,
                }),
            )
            .await?;

        let raw_opts = res
            .get("configOptions")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .or_else(|| pending_cfg.as_ref().and_then(Value::as_array));

        if let Some(arr) = raw_opts {
            let parsed = parse_config_options(arr);
            let mut info = self.init_info.take().unwrap_or_else(|| SessionInitInfo {
                session_id: sid.clone(),
                ..Default::default()
            });
            info.config_options = parsed.clone();
            merge_config_options_into_models_and_modes(&mut info);
            self.init_info = Some(info);
            return Ok(Some(parsed));
        }

        if let Some(ref mut info) = self.init_info {
            if let Some(opt) = info.config_options.iter_mut().find(|o| o.id == config_id) {
                opt.current_value = value;
            }
            merge_config_options_into_models_and_modes(info);
        }
        Ok(None)
    }

    pub async fn try_set_model(&mut self, model: &str) {
        let Some(sid) = self.session_id.clone() else {
            return;
        };
        if let Err(err) = self
            .rpc_call(
                "session/set_model",
                serde_json::json!({
                    "sessionId": sid,
                    "modelId": model,
                }),
            )
            .await
        {
            tracing::warn!(model = %model, error = %err, "ACP session/set_model unsupported or failed");
        } else if let Some(ref mut info) = self.init_info {
            info.current_model_id = Some(model.to_string());
        }
    }

    pub async fn try_set_mode(&mut self, mode_id: &str) {
        let Some(sid) = self.session_id.clone() else {
            return;
        };
        if let Err(err) = self
            .rpc_call(
                "session/set_mode",
                serde_json::json!({
                    "sessionId": sid,
                    "modeId": mode_id,
                }),
            )
            .await
        {
            tracing::warn!(mode_id = %mode_id, error = %err, "ACP session/set_mode unsupported or failed");
        } else if let Some(ref mut info) = self.init_info {
            info.current_mode_id = Some(mode_id.to_string());
        }
    }

    /// Returns the thinking levels advertised by the active ACP session, if any.
    pub fn available_thinking_levels(&self) -> Vec<String> {
        self.init_info
            .as_ref()
            .and_then(|info| extract_thinking_option(&info.config_options))
            .map(|opt| opt.options.iter().map(|o| o.value.clone()).collect())
            .unwrap_or_default()
    }

    /// Returns the active session's current thinking level, if known.
    pub fn current_thinking_level(&self) -> Option<String> {
        self.init_info.as_ref().and_then(|info| {
            extract_thinking_option(&info.config_options)
                .and_then(|opt| value_as_option_str(&opt.current_value))
        })
    }

    /// Updates the live session's thinking level via `session/set_config_option`
    /// without respawning the session. Returns `true` if applied.
    pub async fn apply_thinking_level(&mut self, level: &str) -> bool {
        let level = level.trim();
        if level.is_empty() {
            return false;
        }
        let Some(cid) = self
            .init_info
            .as_ref()
            .and_then(|info| extract_thinking_option(&info.config_options))
            .map(|opt| opt.id.clone())
        else {
            return false;
        };
        match self
            .set_config_option(&cid, Value::String(level.to_string()))
            .await
        {
            Ok(_) => {
                if let Some(ref mut info) = self.init_info {
                    if let Some(opt) = info.config_options.iter_mut().find(|o| o.id == cid) {
                        opt.current_value = Value::String(level.to_string());
                    }
                }
                true
            }
            Err(err) => {
                tracing::warn!(config_id = %cid, level = %level, error = %err, "ACP dynamic thinking level update failed");
                false
            }
        }
    }

    /// Applies a `Role`'s `model`, `agent_mode`, `thinking_level`, and `acp_config`
    /// overrides via ACP `session/set_config_option` (falling back to
    /// `session/set_model` / `session/set_mode` when needed).
    pub async fn apply_role_config(&mut self, role: &Role) -> Option<SessionInitInfo> {
        if let Some(model) = role.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let model_cid = self
                .init_info
                .as_ref()
                .and_then(|info| find_model_config_option(&info.config_options))
                .map(|o| o.id.clone());
            if let Some(cid) = model_cid {
                if let Err(err) = self
                    .set_config_option(&cid, Value::String(model.to_string()))
                    .await
                {
                    tracing::warn!(config_id = %cid, model = %model, error = %err, "set_config_option for model failed; trying session/set_model");
                    self.try_set_model(model).await;
                }
            } else {
                self.try_set_model(model).await;
            }
        }

        if let Some(mode) = role
            .agent_mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mode_cid = self
                .init_info
                .as_ref()
                .and_then(|info| find_mode_config_option(&info.config_options))
                .map(|o| o.id.clone());
            if let Some(cid) = mode_cid {
                if let Err(err) = self
                    .set_config_option(&cid, Value::String(mode.to_string()))
                    .await
                {
                    tracing::warn!(config_id = %cid, mode = %mode, error = %err, "set_config_option for mode failed; trying session/set_mode");
                    self.try_set_mode(mode).await;
                }
            } else {
                self.try_set_mode(mode).await;
            }
        }

        if let Some(level) = role
            .thinking_level
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let thinking_cid = match self.init_info.as_ref() {
                Some(info) => {
                    if let Some(opt) = extract_thinking_option(&info.config_options) {
                        Some(opt.id.clone())
                    } else if info.config_options.is_empty() {
                        Some("thought_level".to_string())
                    } else {
                        tracing::debug!(
                            level = %level,
                            "Skipping thinking_level: active model exposes no thought_level config option"
                        );
                        None
                    }
                }
                None => Some("thought_level".to_string()),
            };
            if let Some(thinking_cid) = thinking_cid {
                if let Err(err) = self
                    .set_config_option(&thinking_cid, Value::String(level.to_string()))
                    .await
                {
                    tracing::warn!(config_id = %thinking_cid, level = %level, error = %err, "ACP thinking level config failed");
                }
            }
        }

        if !role.acp_config.is_empty() {
            let mut keys: Vec<&String> = role.acp_config.keys().collect();
            keys.sort();
            for k in keys {
                if let Some(val) = role.acp_config.get(k) {
                    if let Err(err) = self.set_config_option(k, val.clone()).await {
                        tracing::warn!(config_id = %k, value = %val, error = %err, "ACP extra config override failed");
                    }
                }
            }
        }

        self.init_info.clone()
    }

    pub async fn close_session(&mut self) {
        if !self.supports_close_session() {
            return;
        }
        if let Some(sid) = self.session_id.take() {
            let _ = self
                .rpc_call(
                    "session/close",
                    serde_json::json!({
                        "sessionId": sid
                    }),
                )
                .await;
        }
    }

    pub async fn cancel(&mut self) -> Result<()> {
        if let Some(sid) = self.session_id.clone() {
            self.send_cancel(&sid).await?;
        }
        Ok(())
    }

    async fn send_cancel(&mut self, session_id: &str) -> Result<()> {
        self.write_json(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {
                "sessionId": session_id
            }
        }))
        .await
    }

    /// Sends a prompt turn, streams `AcpEvent` updates, handles agent-to-client
    /// `session/request_permission` calls, and honors `cancel_rx`.
    pub async fn prompt<F, P, PFut>(
        &mut self,
        text: &str,
        cancel_rx: watch::Receiver<bool>,
        on_event: F,
        on_permission: P,
    ) -> Result<PromptOutcome>
    where
        F: FnMut(AcpEvent),
        P: FnMut(PermissionRequest) -> PFut,
        PFut: Future<Output = PermissionDecision>,
    {
        self.prompt_with_callbacks(text, cancel_rx, on_event, on_permission, |_| async {
            QuestionResponse::Cancelled
        })
        .await
    }

    /// Whether the initialized ACP agent advertises native image prompt support
    /// (`agentCapabilities.promptCapabilities.image == true`).
    pub fn supports_prompt_image(&self) -> bool {
        self.agent_capabilities
            .pointer("/promptCapabilities/image")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// Sends a prompt turn, streams `AcpEvent` updates, handles agent-to-client
    /// `session/request_permission` and interactive question/elicitation calls,
    /// and honors `cancel_rx`.
    pub async fn prompt_with_callbacks<F, P, PFut, Q, QFut>(
        &mut self,
        text: &str,
        cancel_rx: watch::Receiver<bool>,
        on_event: F,
        on_permission: P,
        on_question: Q,
    ) -> Result<PromptOutcome>
    where
        F: FnMut(AcpEvent),
        P: FnMut(PermissionRequest) -> PFut,
        PFut: Future<Output = PermissionDecision>,
        Q: FnMut(QuestionPrompt) -> QFut,
        QFut: Future<Output = QuestionResponse>,
    {
        let blocks = [PromptContentBlock::Text {
            text: text.to_string(),
        }];
        self.prompt_blocks_with_callbacks(&blocks, cancel_rx, on_event, on_permission, on_question)
            .await
    }

    /// Sends a multimodal prompt turn (`text` and optional `image` blocks), streams `AcpEvent`
    /// updates, handles agent-to-client `session/request_permission` and interactive
    /// question/elicitation calls, and honors `cancel_rx`.
    pub async fn prompt_blocks_with_callbacks<F, P, PFut, Q, QFut>(
        &mut self,
        blocks: &[PromptContentBlock],
        mut cancel_rx: watch::Receiver<bool>,
        mut on_event: F,
        mut on_permission: P,
        mut on_question: Q,
    ) -> Result<PromptOutcome>
    where
        F: FnMut(AcpEvent),
        P: FnMut(PermissionRequest) -> PFut,
        PFut: Future<Output = PermissionDecision>,
        Q: FnMut(QuestionPrompt) -> QFut,
        QFut: Future<Output = QuestionResponse>,
    {
        let sid = self
            .session_id
            .clone()
            .context("ACP session not initialized (call new_session first)")?;
        let id = self.next_id;
        self.next_id += 1;

        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": blocks
            }
        });
        self.write_json(&req).await?;

        let mut full_text = String::new();
        let mut last_usage: Option<TokenUsage> = None;
        // Raw line buffer: `read_until` keeps partially read bytes when another select
        // branch wins (unlike `read_line`), so nothing is lost while permissions resolve.
        let mut buf: Vec<u8> = Vec::new();
        // Permission requests awaiting the client's decision. They resolve concurrently with
        // reading, so the agent's stream keeps flowing and an agent that withdraws a request
        // (e.g. its own approval timeout) is noticed.
        let mut pending_perms: Vec<PendingPermission<PFut>> = Vec::new();
        let mut cancel_sent = false;
        let mut cancel_deadline: Option<tokio::time::Instant> = None;

        loop {
            if !cancel_sent && *cancel_rx.borrow() {
                cancel_sent = true;
                let _ = self.send_cancel(&sid).await;
                cancel_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(3));
            }
            if cancel_sent && !pending_perms.is_empty() {
                for p in pending_perms.drain(..) {
                    self.write_permission_outcome(p.req_id, PermissionDecision::Cancelled)
                        .await?;
                }
            }

            let read_res = if let Some(deadline) = cancel_deadline {
                match tokio::time::timeout_at(deadline, self.stdout.read_until(b'\n', &mut buf)).await {
                    Ok(res) => res?,
                    Err(_) => {
                        let stop_reason = "cancelled".to_string();
                        on_event(AcpEvent::Completed {
                            full_text: full_text.clone(),
                            stop_reason: stop_reason.clone(),
                        });
                        return Ok(PromptOutcome {
                            full_text,
                            stop_reason,
                            usage: last_usage,
                        });
                    }
                }
            } else {
                tokio::select! {
                    res = self.stdout.read_until(b'\n', &mut buf) => res?,
                    changed = cancel_rx.changed() => {
                        if changed.is_ok() && *cancel_rx.borrow() && !cancel_sent {
                            cancel_sent = true;
                            let _ = self.send_cancel(&sid).await;
                            cancel_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(3));
                        }
                        continue;
                    }
                    (idx, decision) = poll_pending_permissions(&mut pending_perms) => {
                        let done = pending_perms.swap_remove(idx);
                        self.write_permission_outcome(done.req_id, decision).await?;
                        continue;
                    }
                }
            };

            if read_res == 0 {
                if cancel_sent {
                    let stop_reason = "cancelled".to_string();
                    on_event(AcpEvent::Completed {
                        full_text: full_text.clone(),
                        stop_reason: stop_reason.clone(),
                    });
                    return Ok(PromptOutcome {
                        full_text,
                        stop_reason,
                        usage: last_usage,
                    });
                }
                let tail = self.stderr_tail();
                if tail.is_empty() {
                    anyhow::bail!("ACP agent exited before completing prompt");
                } else {
                    anyhow::bail!("ACP agent exited before completing prompt (stderr: {tail})");
                }
            }

            let line = String::from_utf8_lossy(&buf).into_owned();
            buf.clear();
            let msg: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };

            // Disambiguate JSON-RPC response vs agent-to-client request:
            // A response has NO `method` field, whereas an agent-to-client request HAS `method`.
            if msg.get("method").is_none() && msg.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = msg.get("error") {
                    anyhow::bail!("ACP error: {err}");
                }
                let result = msg.get("result").cloned().unwrap_or(Value::Null);
                let stop_reason = result
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .unwrap_or(if cancel_sent { "cancelled" } else { "end_turn" })
                    .to_string();
                if let Some(u) = parse_usage_from_result(&result) {
                    last_usage = Some(u.clone());
                    on_event(AcpEvent::Usage { usage: u });
                }
                on_event(AcpEvent::Completed {
                    full_text: full_text.clone(),
                    stop_reason: stop_reason.clone(),
                });
                return Ok(PromptOutcome {
                    full_text,
                    stop_reason,
                    usage: last_usage,
                });
            }

            if let Some(method) = msg.get("method").and_then(Value::as_str) {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                if let Some(req_id) = msg.get("id").filter(|v| !v.is_null()).cloned() {
                    // Agent-to-client JSON-RPC request (must receive a response with matching `req_id`).
                    if method == "session/request_permission" {
                        let perm_req = parse_permission_request(&params);
                        if cancel_sent || *cancel_rx.borrow() {
                            self.write_permission_outcome(req_id, PermissionDecision::Cancelled)
                                .await?;
                        } else {
                            let tool_call_id = perm_req
                                .tool_call
                                .get("toolCallId")
                                .and_then(Value::as_str)
                                .map(ToString::to_string);
                            pending_perms.push(PendingPermission {
                                req_id,
                                tool_call_id,
                                fut: Box::pin(on_permission(perm_req)),
                            });
                        }
                    } else if is_acp_question_method(method) {
                        let q_prompt = parse_acp_question_request(method, &params);
                        let q_resp = if *cancel_rx.borrow() {
                            QuestionResponse::Cancelled
                        } else {
                            tokio::select! {
                                r = on_question(q_prompt.clone()) => r,
                                changed = cancel_rx.changed() => {
                                    if changed.is_ok() && *cancel_rx.borrow() && !cancel_sent {
                                        cancel_sent = true;
                                        let _ = self.send_cancel(&sid).await;
                                        cancel_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(3));
                                    }
                                    QuestionResponse::Cancelled
                                }
                            }
                        };
                        let result_payload = format_acp_question_reply(method, &q_prompt, &q_resp);
                        self.write_json(&serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": result_payload
                        }))
                        .await?;
                    } else {
                        tracing::warn!(method, "Unsupported ACP agent-to-client request");
                        self.write_json(&serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": {
                                "code": -32601,
                                "message": format!("Method `{method}` not supported by args0 client")
                            }
                        }))
                        .await?;
                    }
                    continue;
                }

                // Notification (no `id`).
                if let Some(idx) = withdrawn_permission(method, &params, &pending_perms) {
                    // The agent gave up on this request (explicit `$/cancel_request`, or it
                    // reported a terminal outcome for the tool call, e.g. after its own
                    // approval timeout). Dropping the future retracts the client-side prompt.
                    let gone = pending_perms.swap_remove(idx);
                    tracing::info!(
                        tool_call_id = ?gone.tool_call_id,
                        "ACP agent withdrew a pending permission request"
                    );
                    self.write_permission_outcome(gone.req_id, PermissionDecision::Cancelled)
                        .await?;
                }
                if method == "session/update" {
                    handle_session_update(&params, &mut full_text, &mut last_usage, &mut on_event);
                } else if method == "quota/status_update" {
                    on_event(AcpEvent::QuotaStatusUpdate {
                        pools: parse_quota_pools(&params),
                    });
                } else {
                    on_event(AcpEvent::RawNotification {
                        method: method.to_string(),
                        params,
                    });
                }
            }
        }
    }

    async fn write_permission_outcome(
        &mut self,
        req_id: Value,
        decision: PermissionDecision,
    ) -> Result<()> {
        let outcome = match decision {
            PermissionDecision::Selected { option_id } => serde_json::json!({
                "outcome": { "outcome": "selected", "optionId": option_id }
            }),
            PermissionDecision::Cancelled => serde_json::json!({
                "outcome": { "outcome": "cancelled" }
            }),
        };
        self.write_json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": outcome
        }))
        .await
    }

    async fn rpc_call(&mut self, method: &str, params: Value) -> Result<Value> {
        let (res, _) = self.rpc_call_with_updates(method, params).await?;
        Ok(res)
    }

    async fn rpc_call_with_updates(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<(Value, Option<Value>)> {
        let id = self.next_id;
        self.next_id += 1;
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        self.write_json(&req).await?;

        let mut pending_config_updates: Option<Value> = None;
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.stdout.read_line(&mut line).await?;
            if n == 0 {
                let tail = self.stderr_tail();
                if tail.is_empty() {
                    anyhow::bail!("ACP process closed stdout during `{method}`");
                } else {
                    anyhow::bail!("ACP process closed stdout during `{method}` (stderr: {tail})");
                }
            }
            let msg: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };

            if msg.get("method").is_none() && msg.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = msg.get("error") {
                    anyhow::bail!("ACP `{method}` error: {err}");
                }
                return Ok((
                    msg.get("result").cloned().unwrap_or(Value::Null),
                    pending_config_updates,
                ));
            }

            if msg.get("method").and_then(Value::as_str) == Some("session/update")
                && msg.get("id").is_none()
            {
                if let Some(update) = msg.pointer("/params/update") {
                    if update.get("sessionUpdate").and_then(Value::as_str)
                        == Some("config_option_update")
                    {
                        if let Some(opts) = update.get("configOptions") {
                            pending_config_updates = Some(opts.clone());
                        }
                    }
                }
                continue;
            }

            // Defensively respond to any unexpected agent-to-client requests so RPC never deadlocks.
            if let (Some(req_method), Some(req_id)) = (
                msg.get("method").and_then(Value::as_str),
                msg.get("id").filter(|v| !v.is_null()).cloned(),
            ) {
                if req_method == "session/request_permission" {
                    self.write_json(&serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": { "outcome": { "outcome": "cancelled" } }
                    }))
                    .await?;
                } else if is_acp_question_method(req_method) {
                    let fallback = QuestionPrompt {
                        id: "q1".into(),
                        question: "Input".into(),
                        context: None,
                        options: Vec::new(),
                        multi_select: false,
                        allow_other: true,
                        other_placeholder: None,
                    };
                    let result_payload = format_acp_question_reply(
                        req_method,
                        &fallback,
                        &QuestionResponse::Cancelled,
                    );
                    self.write_json(&serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": result_payload
                    }))
                    .await?;
                } else {
                    self.write_json(&serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {
                            "code": -32601,
                            "message": format!("Method `{req_method}` not supported by args0 client")
                        }
                    }))
                    .await?;
                }
            }
        }
    }

    async fn write_json(&mut self, val: &Value) -> Result<()> {
        let raw = serde_json::to_string(val)?;
        self.stdin.write_all(raw.as_bytes()).await?;
        self.stdin.write_all(b"\n").await?;
        self.stdin.flush().await?;
        Ok(())
    }

    fn stderr_tail(&self) -> String {
        let q = self.recent_stderr.lock().unwrap();
        q.iter().cloned().collect::<Vec<_>>().join(" | ")
    }

    /// Synchronous process-tree kill callback safe to register on `WorktreeLockGuard` so an
    /// aborted turn kills the ACP agent and its entire grandchild process group BEFORE any
    /// unfinalized drop snapshot runs (and strictly before `Child::wait()` can release the PID).
    pub fn kill_handle(&self) -> Arc<dyn Fn() + Send + Sync> {
        let pgid = if self.child.id().is_some() {
            self.pgid
        } else {
            None
        };
        let flag = Arc::clone(&self.tree_killed);
        Arc::new(move || {
            kill_acp_process_tree_once(pgid, &flag);
        })
    }

    pub async fn shutdown(mut self) -> Result<()> {
        if self.child.id().is_some() {
            kill_acp_process_tree_once(self.pgid, &self.tree_killed);
        }
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        Ok(())
    }
}

/// Probes an external ACP adapter subprocess (`initialize` -> `session/new` -> optional
/// `session/set_config_option` overrides -> `session/close`) to extract its exact
/// advertised models, thinking/reasoning levels, modes, and config options.
pub async fn probe_provider_catalog(
    provider_name: &str,
    spec: &AcpCommandSpec,
    cwd: &Path,
    config_overrides: &HashMap<String, Value>,
    timeout: Duration,
) -> ProviderCatalog {
    let started = std::time::Instant::now();
    if !binary_exists(&spec.program) {
        let mut cat = ProviderCatalog::unprobed(provider_name, &spec.program, false);
        cat.probed = true;
        cat.error = Some(format!("Binary `{}` not found in PATH", spec.program));
        return cat;
    }

    let fut = async {
        let mut session = AcpSession::spawn(spec, cwd).await?;
        session.initialize().await?;

        if let Err(err) = session.new_session_detailed(cwd).await {
            let mut cat = ProviderCatalog::unprobed(provider_name, &spec.program, true);
            cat.probed = true;
            cat.agent_name = session
                .agent_info
                .get("name")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            cat.agent_version = session
                .agent_info
                .get("version")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            cat.auth_methods = session.auth_methods.clone();
            cat.latency_ms = Some(started.elapsed().as_millis() as u64);
            cat.error = Some(err.to_string());
            let _ = session.shutdown().await;
            return Ok::<ProviderCatalog, anyhow::Error>(cat);
        }

        if !config_overrides.is_empty() {
            // Apply model selection overrides first so model-dependent options (e.g. thought_level)
            // reflect the chosen model.
            let model_cid = session
                .init_info
                .as_ref()
                .and_then(|i| find_model_config_option(&i.config_options))
                .map(|o| o.id.clone());
            let mut ordered: Vec<(&String, &Value)> = config_overrides.iter().collect();
            ordered.sort_by_key(|(k, _)| {
                let is_model = model_cid.as_deref() == Some(k.as_str())
                    || k.eq_ignore_ascii_case("model")
                    || k.eq_ignore_ascii_case("models");
                if is_model {
                    (0, k.as_str())
                } else {
                    (1, k.as_str())
                }
            });
            for (cid, val) in ordered {
                if let Err(err) = session.set_config_option(cid, val.clone()).await {
                    tracing::warn!(provider = %provider_name, config_id = %cid, error = %err, "probe set_config_option failed");
                }
            }
        }

        let init = session.init_info.clone().unwrap_or_default();
        let mut catalog =
            ProviderCatalog::from_session_init(provider_name, &spec.program, &session.agent_info, &init);
        catalog.auth_methods = session.auth_methods.clone();
        catalog.supports_quota = session.supports_quota();
        if session.supports_quota() {
            match session.quota_status().await {
                Ok(pools) => {
                    catalog.initial_quota_pools = Some(pools);
                }
                Err(err) => {
                    tracing::debug!(provider = %provider_name, error = %err, "initial quota/status probe failed");
                }
            }
        }
        catalog.latency_ms = Some(started.elapsed().as_millis() as u64);
        session.close_session().await;
        let _ = session.shutdown().await;
        Ok::<ProviderCatalog, anyhow::Error>(catalog)
    };

    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(cat)) => cat,
        Ok(Err(err)) => {
            let mut cat = ProviderCatalog::unprobed(provider_name, &spec.program, true);
            cat.probed = true;
            cat.latency_ms = Some(started.elapsed().as_millis() as u64);
            cat.error = Some(err.to_string());
            cat
        }
        Err(_) => {
            let mut cat = ProviderCatalog::unprobed(provider_name, &spec.program, true);
            cat.probed = true;
            cat.latency_ms = Some(started.elapsed().as_millis() as u64);
            cat.error = Some(format!(
                "Timed out probing `{}` after {}s",
                spec.program,
                timeout.as_secs()
            ));
            cat
        }
    }
}

fn opt_non_empty_str(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

pub fn parse_quota_pools(val: &Value) -> Vec<QuotaPool> {
    let Some(arr) = val.get("pools").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let pool_id = item
                .get("poolId")
                .or_else(|| item.get("pool_id"))
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?
                .to_string();
            let meters = item
                .get("meters")
                .and_then(Value::as_array)
                .map(|m_arr| {
                    m_arr
                        .iter()
                        .filter_map(|m| {
                            let meter_id = m
                                .get("meterId")
                                .or_else(|| m.get("meter_id"))
                                .or_else(|| m.get("id"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())?
                                .to_string();
                            Some(QuotaMeter {
                                meter_id,
                                label: opt_non_empty_str(m.get("label")),
                                used_percent: m
                                    .get("usedPercent")
                                    .or_else(|| m.get("used_percent"))
                                    .and_then(Value::as_f64),
                                used: m.get("used").and_then(Value::as_f64),
                                limit: m.get("limit").and_then(Value::as_f64),
                                remaining: m.get("remaining").and_then(Value::as_f64),
                                unit: opt_non_empty_str(m.get("unit")),
                                window: opt_non_empty_str(m.get("window")),
                                resets_at: opt_non_empty_str(
                                    m.get("resetsAt").or_else(|| m.get("resets_at")),
                                ),
                                status: opt_non_empty_str(m.get("status")),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(QuotaPool {
                pool_id,
                label: opt_non_empty_str(item.get("label")),
                description: opt_non_empty_str(item.get("description")),
                url: opt_non_empty_str(item.get("url")),
                state: opt_non_empty_str(item.get("state")),
                meters,
            })
        })
        .collect()
}

fn slugify_pool_id(s: &str) -> String {
    let mut out = String::new();
    let mut prev_underscore = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    out.trim_end_matches('_').to_string()
}

fn strip_remaining_suffix(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.to_ascii_lowercase().ends_with(" remaining") {
        trimmed[..trimmed.len() - " remaining".len()]
            .trim()
            .to_string()
    } else {
        trimmed.to_string()
    }
}

fn quota_window_sort_rank(window: Option<&str>) -> usize {
    match window {
        Some("PT5H") => 0,
        Some("P1D") => 1,
        Some("P7D") => 2,
        Some("P1M") => 3,
        _ => 4,
    }
}

pub fn parse_agy_usage_json(raw: &str) -> Result<Vec<QuotaPool>> {
    let trimmed = raw.trim();
    let parsed: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(first_err) => {
            let line_json = raw
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| l.starts_with('{') && l.ends_with('}'));
            match line_json {
                Some(candidate) => serde_json::from_str(candidate)
                    .with_context(|| format!("failed parsing agy usage JSON: {first_err}"))?,
                None => {
                    return Err(anyhow::anyhow!(
                        "failed parsing agy usage JSON: {first_err}"
                    ));
                }
            }
        }
    };

    let groups = parsed
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .context("missing `command.data.groups` in `agy usage --json` output")?;

    let mut pools = Vec::with_capacity(groups.len());
    for (idx, group) in groups.iter().enumerate() {
        let label = opt_non_empty_str(group.get("name"));
        let description = opt_non_empty_str(group.get("description"));
        let pool_id = label
            .as_deref()
            .map(slugify_pool_id)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("agy_group_{idx}"));

        let mut meters = Vec::new();
        if let Some(buckets) = group.get("buckets").and_then(Value::as_array) {
            for (b_idx, bucket) in buckets.iter().enumerate() {
                let meter_id = opt_non_empty_str(bucket.get("id"))
                    .unwrap_or_else(|| format!("meter_{b_idx}"));
                let raw_window = bucket
                    .get("window")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let window = match raw_window {
                    "5h" => Some("PT5H".to_string()),
                    "weekly" => Some("P7D".to_string()),
                    "daily" => Some("P1D".to_string()),
                    "monthly" => Some("P1M".to_string()),
                    w if w.starts_with('P') => Some(w.to_string()),
                    _ => None,
                };
                let raw_name = opt_non_empty_str(bucket.get("name"));
                let meter_label = match raw_window {
                    "5h" => Some("5-hour limit".to_string()),
                    "weekly" => Some("Weekly limit".to_string()),
                    "daily" => Some("Daily limit".to_string()),
                    "monthly" => Some("Monthly limit".to_string()),
                    _ => raw_name.as_deref().map(strip_remaining_suffix),
                };
                let remaining_fraction = bucket.get("remaining_fraction").and_then(Value::as_f64);
                let used_percent = remaining_fraction
                    .map(|rf| ((1.0 - rf).clamp(0.0, 1.0) * 1000.0).round() / 10.0);
                let status = remaining_fraction.map(|rf| {
                    if rf <= 0.0 {
                        "exceeded".to_string()
                    } else if rf <= 0.15 {
                        "warning".to_string()
                    } else {
                        "ok".to_string()
                    }
                });
                let resets_at = opt_non_empty_str(bucket.get("reset_time"));
                meters.push(QuotaMeter {
                    meter_id,
                    label: meter_label,
                    used_percent,
                    used: None,
                    limit: None,
                    remaining: None,
                    unit: None,
                    window,
                    resets_at,
                    status,
                });
            }
        }
        meters.sort_by_key(|m| quota_window_sort_rank(m.window.as_deref()));

        let state = if meters
            .iter()
            .any(|m| m.status.as_deref() == Some("exceeded"))
        {
            Some("exhausted".to_string())
        } else {
            Some("available".to_string())
        };

        pools.push(QuotaPool {
            pool_id,
            label,
            description,
            url: None,
            state,
            meters,
        });
    }

    Ok(pools)
}

pub fn agy_usage_command_args(provider_name: &str, spec: &AcpCommandSpec) -> Option<Vec<String>> {
    let is_agy_stem = Path::new(&spec.program).file_stem() == Some(OsStr::new("agy"));
    if provider_name != "agy" && !is_agy_stem {
        return None;
    }
    if spec.args.last().map(String::as_str) == Some("acp") {
        let mut args = spec.args.clone();
        args.pop();
        args.push("usage".into());
        args.push("--json".into());
        Some(args)
    } else if is_agy_stem && spec.args.is_empty() {
        Some(vec!["usage".into(), "--json".into()])
    } else {
        None
    }
}

pub fn opencode_usage_command_args(
    provider_name: &str,
    spec: &AcpCommandSpec,
) -> Option<Vec<String>> {
    let is_opencode_stem = Path::new(&spec.program).file_stem() == Some(OsStr::new("opencode"));
    if provider_name != "opencode" && !is_opencode_stem {
        return None;
    }
    let usage_args = || {
        vec![
            "api".into(),
            "get".into(),
            "/api/experimental/usage/limits".into(),
        ]
    };
    if spec.args.last().map(String::as_str) == Some("acp") {
        let mut args = spec.args.clone();
        args.pop();
        args.extend(usage_args());
        Some(args)
    } else if is_opencode_stem && spec.args.is_empty() {
        Some(usage_args())
    } else {
        None
    }
}

pub fn parse_opencode_usage_json(raw: &str) -> Result<Vec<QuotaPool>> {
    let parsed: Value = serde_json::from_str(raw.trim())
        .context("failed parsing `opencode api get /api/experimental/usage/limits` JSON")?;
    let data = parsed
        .get("data")
        .and_then(Value::as_object)
        .context("missing `data` in OpenCode usage limits output")?;
    let Some(go) = data.get("go") else {
        // Workspaces without an OpenCode Go subscription have no shared allowance meters.
        return Ok(Vec::new());
    };
    let go = go
        .as_object()
        .context("invalid `data.go` in OpenCode usage limits output")?;

    let meter_specs = [
        ("rolling", "5-hour limit", "PT5H"),
        ("weekly", "Weekly limit", "P7D"),
        ("monthly", "Monthly limit", "P1M"),
    ];
    let mut meters = Vec::with_capacity(meter_specs.len());
    for (meter_id, label, window) in meter_specs {
        let raw_meter = go
            .get(meter_id)
            .with_context(|| format!("missing `data.go.{meter_id}` in OpenCode usage output"))?;
        let used_percent = raw_meter
            .get("percent")
            .and_then(Value::as_f64)
            .with_context(|| format!("missing `data.go.{meter_id}.percent`"))?;
        if !used_percent.is_finite() || !(0.0..=100.0).contains(&used_percent) {
            anyhow::bail!("invalid `data.go.{meter_id}.percent`: {used_percent}");
        }
        let limited = raw_meter
            .get("limited")
            .and_then(Value::as_bool)
            .with_context(|| format!("missing `data.go.{meter_id}.limited`"))?;
        let resets_at_ms = raw_meter
            .get("resetsAt")
            .and_then(Value::as_i64)
            .with_context(|| format!("missing `data.go.{meter_id}.resetsAt`"))?;
        let resets_at = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(resets_at_ms)
            .with_context(|| format!("invalid `data.go.{meter_id}.resetsAt`: {resets_at_ms}"))?
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        meters.push(QuotaMeter {
            meter_id: meter_id.to_string(),
            label: Some(label.to_string()),
            used_percent: Some(used_percent),
            used: None,
            limit: None,
            remaining: None,
            unit: None,
            window: Some(window.to_string()),
            resets_at: Some(resets_at),
            status: limited.then(|| "exceeded".to_string()),
        });
    }

    let limited = meters
        .iter()
        .any(|m| m.status.as_deref() == Some("exceeded"));
    Ok(vec![QuotaPool {
        pool_id: "opencode".to_string(),
        label: Some("OpenCode".to_string()),
        description: None,
        url: data
            .get("workspace")
            .and_then(|w| w.get("usageURL"))
            .and_then(Value::as_str)
            .map(ToString::to_string),
        state: Some(if limited { "exhausted" } else { "available" }.to_string()),
        meters,
    }])
}

pub async fn probe_cli_usage(
    provider_name: &str,
    spec: &AcpCommandSpec,
    cwd: &Path,
    timeout: Duration,
) -> ProviderQuota {
    let (args, command_label, parse): (Vec<String>, &str, fn(&str) -> Result<Vec<QuotaPool>>) =
        if let Some(args) = agy_usage_command_args(provider_name, spec) {
            (args, "usage", parse_agy_usage_json)
        } else if let Some(args) = opencode_usage_command_args(provider_name, spec) {
            (
                args,
                "api get /api/experimental/usage/limits",
                parse_opencode_usage_json,
            )
        } else {
            return ProviderQuota {
                provider: provider_name.to_string(),
                display_name: provider_display_name(provider_name),
                available: binary_exists(&spec.program),
                supported: false,
                source: "none".to_string(),
                loading: false,
                fetched: true,
                updated_at_ms: Some(unix_now_ms()),
                error: None,
                pools: Vec::new(),
            };
        };

    if !binary_exists(&spec.program) {
        return ProviderQuota {
            provider: provider_name.to_string(),
            display_name: provider_display_name(provider_name),
            available: false,
            supported: false,
            source: "none".to_string(),
            loading: false,
            fetched: true,
            updated_at_ms: Some(unix_now_ms()),
            error: Some(format!("Binary `{}` not found in PATH", spec.program)),
            pools: Vec::new(),
        };
    }

    let mut cmd = Command::new(&spec.program);
    cmd.args(&args)
        .current_dir(cwd)
        .envs(expand_acp_env(&spec.env))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let fut = async {
        let child = cmd
            .spawn()
            .with_context(|| format!("failed spawning `{}` usage command", spec.program))?;
        let out = child.wait_with_output().await?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            anyhow::bail!(
                "usage command exited with {}{}",
                out.status,
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            );
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        parse(&raw)
    };

    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(pools)) => ProviderQuota {
            provider: provider_name.to_string(),
            display_name: provider_display_name(provider_name),
            available: true,
            supported: true,
            source: "cli".to_string(),
            loading: false,
            fetched: true,
            updated_at_ms: Some(unix_now_ms()),
            error: None,
            pools,
        },
        Ok(Err(err)) => ProviderQuota {
            provider: provider_name.to_string(),
            display_name: provider_display_name(provider_name),
            available: true,
            supported: true,
            source: "cli".to_string(),
            loading: false,
            fetched: true,
            updated_at_ms: Some(unix_now_ms()),
            error: Some(err.to_string()),
            pools: Vec::new(),
        },
        Err(_) => ProviderQuota {
            provider: provider_name.to_string(),
            display_name: provider_display_name(provider_name),
            available: true,
            supported: true,
            source: "cli".to_string(),
            loading: false,
            fetched: true,
            updated_at_ms: Some(unix_now_ms()),
            error: Some(format!(
                "Timed out running `{} {}` after {}s",
                spec.program,
                command_label,
                timeout.as_secs()
            )),
            pools: Vec::new(),
        },
    }
}

/// Probes an external ACP adapter subprocess for account quota via ACP `quota/status`
/// (with a `session/new` fallback when pre-session `quota/status` returns empty pools,
/// as seen in `@agentclientprotocol/claude-agent-acp`), or falls back to the native
/// `agy usage --json` / `opencode api get /api/experimental/usage/limits` commands.
pub async fn probe_provider_quota(
    provider_name: &str,
    spec: &AcpCommandSpec,
    cwd: &Path,
    timeout: Duration,
) -> ProviderQuota {
    if !binary_exists(&spec.program) {
        return ProviderQuota {
            provider: provider_name.to_string(),
            display_name: provider_display_name(provider_name),
            available: false,
            supported: false,
            source: "none".to_string(),
            loading: false,
            fetched: true,
            updated_at_ms: Some(unix_now_ms()),
            error: Some(format!("Binary `{}` not found in PATH", spec.program)),
            pools: Vec::new(),
        };
    }

    let started = std::time::Instant::now();
    let fut = async {
        let mut session = AcpSession::spawn(spec, cwd).await?;
        session.initialize().await?;

        if session.supports_quota() {
            let mut pools = session.quota_status().await?;
            // Claude Code's adapter advertises `quota` and responds pre-session with empty pools
            // until a session has been created and initialized.
            if pools.is_empty() {
                match session.new_session_detailed(cwd).await {
                    Ok(_) => {
                        if let Ok(post_pools) = session.quota_status().await {
                            pools = post_pools;
                        }
                        session.close_session().await;
                    }
                    Err(err) => {
                        tracing::debug!(
                            provider = %provider_name,
                            error = %err,
                            "session/new fallback during quota probe failed"
                        );
                    }
                }
            }
            let _ = session.shutdown().await;
            return Ok::<ProviderQuota, anyhow::Error>(ProviderQuota {
                provider: provider_name.to_string(),
                display_name: provider_display_name(provider_name),
                available: true,
                supported: true,
                source: "acp".to_string(),
                loading: false,
                fetched: true,
                updated_at_ms: Some(unix_now_ms()),
                error: None,
                pools,
            });
        }

        let _ = session.shutdown().await;
        if agy_usage_command_args(provider_name, spec).is_some()
            || opencode_usage_command_args(provider_name, spec).is_some()
        {
            let remaining = timeout
                .saturating_sub(started.elapsed())
                .max(Duration::from_secs(2));
            return Ok(probe_cli_usage(provider_name, spec, cwd, remaining).await);
        }

        Ok(ProviderQuota {
            provider: provider_name.to_string(),
            display_name: provider_display_name(provider_name),
            available: true,
            supported: false,
            source: "none".to_string(),
            loading: false,
            fetched: true,
            updated_at_ms: Some(unix_now_ms()),
            error: None,
            pools: Vec::new(),
        })
    };

    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(quota)) => quota,
        Ok(Err(err)) => ProviderQuota {
            provider: provider_name.to_string(),
            display_name: provider_display_name(provider_name),
            available: true,
            supported: false,
            source: "none".to_string(),
            loading: false,
            fetched: true,
            updated_at_ms: Some(unix_now_ms()),
            error: Some(err.to_string()),
            pools: Vec::new(),
        },
        Err(_) => ProviderQuota {
            provider: provider_name.to_string(),
            display_name: provider_display_name(provider_name),
            available: true,
            supported: false,
            source: "none".to_string(),
            loading: false,
            fetched: true,
            updated_at_ms: Some(unix_now_ms()),
            error: Some(format!(
                "Timed out probing quota for `{}` after {}s",
                spec.program,
                timeout.as_secs()
            )),
            pools: Vec::new(),
        },
    }
}

fn parse_auth_methods(init_result: &Value) -> Vec<AuthMethodInfo> {
    let Some(arr) = init_result.get("authMethods").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.to_string();
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_string();
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            Some(AuthMethodInfo {
                id,
                name,
                description,
            })
        })
        .collect()
}

pub fn parse_session_init_info(
    result: &Value,
    pending_config_updates: Option<&Value>,
) -> SessionInitInfo {
    let session_id = result
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let raw_cfg = result
        .get("configOptions")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .or_else(|| pending_config_updates.and_then(Value::as_array));

    let config_options = raw_cfg
        .map(|arr| parse_config_options(arr))
        .unwrap_or_default();

    let mut models = Vec::new();
    let mut current_model_id = None;
    if let Some(models_obj) = result.get("models") {
        current_model_id = models_obj
            .get("currentModelId")
            .or_else(|| models_obj.get("current_model_id"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        if let Some(arr) = models_obj
            .get("availableModels")
            .or_else(|| models_obj.get("available_models"))
            .and_then(Value::as_array)
        {
            for item in arr {
                let Some(mid) = item
                    .get("modelId")
                    .or_else(|| item.get("model_id"))
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(mid)
                    .to_string();
                let description = item
                    .get("description")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let group = item
                    .get("group")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                models.push(AgentModelInfo {
                    model_id: mid.to_string(),
                    name,
                    description,
                    group,
                });
            }
        }
    }

    let mut modes = Vec::new();
    let mut current_mode_id = None;
    if let Some(modes_obj) = result.get("modes") {
        current_mode_id = modes_obj
            .get("currentModeId")
            .or_else(|| modes_obj.get("current_mode_id"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        if let Some(arr) = modes_obj
            .get("availableModes")
            .or_else(|| modes_obj.get("available_modes"))
            .and_then(Value::as_array)
        {
            for item in arr {
                let Some(id) = item.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(id)
                    .to_string();
                let description = item
                    .get("description")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                modes.push(AgentModeInfo {
                    id: id.to_string(),
                    name,
                    description,
                });
            }
        }
    }

    let mut info = SessionInitInfo {
        session_id,
        config_options,
        models,
        current_model_id,
        modes,
        current_mode_id,
    };
    merge_config_options_into_models_and_modes(&mut info);
    info
}

fn merge_config_options_into_models_and_modes(info: &mut SessionInitInfo) {
    if let Some(model_opt) = find_model_config_option(&info.config_options) {
        if !model_opt.options.is_empty() {
            if let Some(cur) = value_as_option_str(&model_opt.current_value) {
                info.current_model_id = Some(cur);
            }
            info.models = model_opt
                .options
                .iter()
                .map(|ch| AgentModelInfo {
                    model_id: ch.value.clone(),
                    name: ch.name.clone(),
                    description: ch.description.clone(),
                    group: ch.group.clone(),
                })
                .collect();
        }
    }

    if let Some(mode_opt) = find_mode_config_option(&info.config_options) {
        if !mode_opt.options.is_empty() {
            if let Some(cur) = value_as_option_str(&mode_opt.current_value) {
                info.current_mode_id = Some(cur);
            }
            info.modes = mode_opt
                .options
                .iter()
                .map(|ch| AgentModeInfo {
                    id: ch.value.clone(),
                    name: ch.name.clone(),
                    description: ch.description.clone(),
                })
                .collect();
        }
    }
}

pub fn parse_config_options(arr: &[Value]) -> Vec<AgentConfigOption> {
    let mut out = Vec::new();
    for item in arr {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_string();
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let category = item
            .get("category")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let current_value = item
            .get("currentValue")
            .or_else(|| item.get("current_value"))
            .cloned()
            .unwrap_or(Value::Null);

        let mut options = Vec::new();
        if let Some(opt_arr) = item.get("options").and_then(Value::as_array) {
            for entry in opt_arr {
                if let Some(sub) = entry.get("options").and_then(Value::as_array) {
                    let group_name = entry
                        .get("group")
                        .or_else(|| entry.get("name"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    for sub_entry in sub {
                        if let Some(choice) = parse_flat_choice(sub_entry, group_name.clone()) {
                            options.push(choice);
                        }
                    }
                } else if let Some(choice) = parse_flat_choice(
                    entry,
                    entry
                        .get("group")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                ) {
                    options.push(choice);
                }
            }
        }

        let option_type = item
            .get("type")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                if !options.is_empty() {
                    "select".to_string()
                } else if current_value.is_boolean() {
                    "boolean".to_string()
                } else {
                    "string".to_string()
                }
            });

        out.push(AgentConfigOption {
            id: id.to_string(),
            name,
            description,
            category,
            option_type,
            current_value,
            options,
        });
    }
    out
}

fn parse_flat_choice(entry: &Value, group: Option<String>) -> Option<AgentConfigChoice> {
    let val_raw = entry.get("value").or_else(|| entry.get("id"))?;
    let value = value_as_option_str(val_raw)?;
    let name = entry
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&value)
        .to_string();
    let description = entry
        .get("description")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    Some(AgentConfigChoice {
        value,
        name,
        description,
        group,
    })
}

fn value_as_option_str(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        Some(s.to_string())
    } else if let Some(b) = v.as_bool() {
        Some(b.to_string())
    } else if let Some(n) = v.as_i64() {
        Some(n.to_string())
    } else {
        v.as_u64().map(|n| n.to_string())
    }
}

pub fn find_model_config_option(opts: &[AgentConfigOption]) -> Option<&AgentConfigOption> {
    opts.iter()
        .find(|o| o.category.as_deref() == Some("model"))
        .or_else(|| {
            opts.iter()
                .find(|o| o.id.eq_ignore_ascii_case("model") || o.id.eq_ignore_ascii_case("models"))
        })
}

pub fn find_mode_config_option(opts: &[AgentConfigOption]) -> Option<&AgentConfigOption> {
    opts.iter()
        .find(|o| o.category.as_deref() == Some("mode"))
        .or_else(|| opts.iter().find(|o| o.id.eq_ignore_ascii_case("mode")))
}

pub fn extract_thinking_option(opts: &[AgentConfigOption]) -> Option<&AgentConfigOption> {
    opts.iter()
        .find(|o| o.category.as_deref() == Some("thought_level"))
        .or_else(|| {
            opts.iter().find(|o| {
                let id_l = o.id.to_ascii_lowercase();
                id_l.contains("thought")
                    || id_l.contains("thinking")
                    || id_l.contains("reasoning")
                    || id_l.contains("effort")
            })
        })
}

fn handle_session_update<F>(
    params: &Value,
    full_text: &mut String,
    last_usage: &mut Option<TokenUsage>,
    on_event: &mut F,
) where
    F: FnMut(AcpEvent),
{
    let Some(update) = params.get("update") else {
        on_event(AcpEvent::RawNotification {
            method: "session/update".into(),
            params: params.clone(),
        });
        return;
    };

    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        "agent_message_chunk" => {
            if let Some(t) = extract_update_text(update) {
                full_text.push_str(&t);
                on_event(AcpEvent::TextDelta { text: t });
            }
        }
        "agent_thought_chunk" => {
            if let Some(t) = extract_update_text(update) {
                on_event(AcpEvent::ThinkingDelta { text: t });
            }
        }
        "tool_call" => {
            let tool_call_id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let title = update
                .get("title")
                .or_else(|| update.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let tool_kind = update
                .get("kind")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending")
                .to_string();
            let input = update
                .get("rawInput")
                .or_else(|| update.get("input"))
                .cloned()
                .unwrap_or(Value::Null);
            on_event(AcpEvent::ToolCall {
                tool_call_id,
                title,
                kind: tool_kind,
                status,
                input,
            });
        }
        "tool_call_update" => {
            let tool_call_id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let title = update
                .get("title")
                .or_else(|| update.get("name"))
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let input = update
                .get("rawInput")
                .or_else(|| update.get("input"))
                .filter(|v| !v.is_null())
                .cloned();
            let output = update
                .get("rawOutput")
                .or_else(|| update.get("content"))
                .cloned()
                .unwrap_or(Value::Null);
            on_event(AcpEvent::ToolCallUpdate {
                tool_call_id,
                status,
                title,
                input,
                output,
            });
        }
        "usage_update" => {
            if let Some(u) = parse_usage_obj(update) {
                *last_usage = Some(u.clone());
                on_event(AcpEvent::Usage { usage: u });
            }
        }
        _ => {
            on_event(AcpEvent::RawNotification {
                method: "session/update".into(),
                params: params.clone(),
            });
        }
    }
}

fn extract_update_text(update: &Value) -> Option<String> {
    if let Some(s) = update.pointer("/content/text").and_then(Value::as_str) {
        return Some(s.to_string());
    }
    if let Some(arr) = update.get("content").and_then(Value::as_array) {
        let mut combined = String::new();
        for item in arr {
            if let Some(t) = item.get("text").and_then(Value::as_str) {
                combined.push_str(t);
            }
        }
        if !combined.is_empty() {
            return Some(combined);
        }
    }
    None
}

/// A `session/request_permission` the client is still deciding.
struct PendingPermission<F> {
    req_id: Value,
    tool_call_id: Option<String>,
    fut: std::pin::Pin<Box<F>>,
}

/// Resolves with the index and decision of the first pending permission that completes;
/// never resolves while the list is empty. Completed entries must be removed by the caller.
fn poll_pending_permissions<F: Future<Output = PermissionDecision>>(
    pending: &mut [PendingPermission<F>],
) -> impl Future<Output = (usize, PermissionDecision)> + '_ {
    std::future::poll_fn(move |cx| {
        for (i, p) in pending.iter_mut().enumerate() {
            if let std::task::Poll::Ready(d) = p.fut.as_mut().poll(cx) {
                return std::task::Poll::Ready((i, d));
            }
        }
        std::task::Poll::Pending
    })
}

/// Index of a pending permission the agent has withdrawn: a JSON-RPC `$/cancel_request`
/// naming its request id, or a terminal `tool_call_update` for its tool call (the agent
/// moved on without our answer, e.g. its own approval timeout auto-rejected it).
fn withdrawn_permission<F>(
    method: &str,
    params: &Value,
    pending: &[PendingPermission<F>],
) -> Option<usize> {
    match method {
        "$/cancel_request" | "$/cancelRequest" | "notifications/cancelled" => {
            let id = params.get("id").or_else(|| params.get("requestId"))?;
            pending.iter().position(|p| &p.req_id == id)
        }
        "session/update" => {
            let update = params.get("update")?;
            if update.get("sessionUpdate").and_then(Value::as_str) != Some("tool_call_update") {
                return None;
            }
            let status = update.get("status").and_then(Value::as_str)?;
            if !matches!(status, "completed" | "failed" | "cancelled" | "rejected") {
                return None;
            }
            let tc = update.get("toolCallId").and_then(Value::as_str)?;
            pending
                .iter()
                .position(|p| p.tool_call_id.as_deref() == Some(tc))
        }
        _ => None,
    }
}

fn parse_permission_request(params: &Value) -> PermissionRequest {
    let tool_call = params.get("toolCall").cloned().unwrap_or(Value::Null);
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|opt| {
                    let option_id = opt.get("optionId").and_then(Value::as_str)?.to_string();
                    let name = opt
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(&option_id)
                        .to_string();
                    let kind = opt
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("allow_once")
                        .to_string();
                    Some(PermissionOption {
                        option_id,
                        name,
                        kind,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    PermissionRequest { tool_call, options }
}

fn is_acp_question_method(method: &str) -> bool {
    matches!(
        method,
        "session/ask_user"
            | "session/ask_question"
            | "session/request_input"
            | "session/elicit"
            | "session/elicit_input"
            | "session/question"
            | "elicitation/create"
            | "client/ask_user"
            | "client/ask_question"
            | "ask_user"
            | "ask_question"
    )
}

fn parse_acp_question_request(_method: &str, params: &Value) -> QuestionPrompt {
    if let Some(mut prompt) = extract_questions_from_json_value(params, 0).into_iter().next() {
        if prompt.options.is_empty() {
            if let Some(schema) = params.get("requestedSchema").or_else(|| params.get("schema")) {
                let (opts, multi) = extract_options_from_json_schema(schema);
                if !opts.is_empty() {
                    prompt.options = opts;
                    prompt.multi_select = prompt.multi_select || multi;
                }
            }
        }
        return prompt;
    }

    if let Some(obj) = params.as_object() {
        if let Some(mut prompt) = question_prompt_from_object(obj, 0) {
            if prompt.options.is_empty() {
                if let Some(schema) = obj.get("requestedSchema").or_else(|| obj.get("schema")) {
                    let (opts, multi) = extract_options_from_json_schema(schema);
                    if !opts.is_empty() {
                        prompt.options = opts;
                        prompt.multi_select = prompt.multi_select || multi;
                    }
                }
            }
            return prompt;
        }
    }

    let question = params
        .get("message")
        .or_else(|| params.get("question"))
        .or_else(|| params.get("prompt"))
        .or_else(|| params.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Agent requests input")
        .to_string();

    let (options, multi_select) = params
        .get("requestedSchema")
        .or_else(|| params.get("schema"))
        .map(extract_options_from_json_schema)
        .unwrap_or_default();

    QuestionPrompt {
        id: "q1".into(),
        question,
        context: None,
        options,
        multi_select,
        allow_other: true,
        other_placeholder: None,
    }
}

fn extract_options_from_json_schema(schema: &Value) -> (Vec<QuestionOption>, bool) {
    let mut options = Vec::new();
    let mut multi_select = false;

    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return (options, multi_select);
    };

    for prop in props.values() {
        if let Some(enum_arr) = prop.get("enum").and_then(Value::as_array) {
            for (idx, val) in enum_arr.iter().enumerate() {
                if let Some(opt) = parse_question_option(val, idx) {
                    options.push(opt);
                }
            }
            if !options.is_empty() {
                break;
            }
        }
        if prop.get("type").and_then(Value::as_str) == Some("array") {
            if let Some(enum_arr) = prop.pointer("/items/enum").and_then(Value::as_array) {
                multi_select = true;
                for (idx, val) in enum_arr.iter().enumerate() {
                    if let Some(opt) = parse_question_option(val, idx) {
                        options.push(opt);
                    }
                }
                if !options.is_empty() {
                    break;
                }
            }
        }
        if let Some(one_of) = prop
            .get("oneOf")
            .or_else(|| prop.get("anyOf"))
            .and_then(Value::as_array)
        {
            for (idx, item) in one_of.iter().enumerate() {
                let const_val = item.get("const").or_else(|| item.get("title"));
                let title_val = item.get("title").or_else(|| item.get("description"));
                if let Some(cv) = const_val.and_then(Value::as_str) {
                    let label = title_val
                        .and_then(Value::as_str)
                        .unwrap_or(cv)
                        .to_string();
                    options.push(QuestionOption {
                        id: cv.to_string(),
                        label,
                        description: item
                            .get("description")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        recommended: false,
                    });
                } else if let Some(opt) = parse_question_option(item, idx) {
                    options.push(opt);
                }
            }
            if !options.is_empty() {
                break;
            }
        }
    }

    (options, multi_select)
}

fn format_acp_question_reply(
    method: &str,
    prompt: &QuestionPrompt,
    resp: &QuestionResponse,
) -> Value {
    if method == "elicitation/create" {
        return match resp {
            QuestionResponse::Cancelled => serde_json::json!({ "action": "cancel" }),
            QuestionResponse::Answered {
                selected_ids,
                selected_labels,
                other_text,
            } => {
                let summary = format_question_response_summary(prompt, resp);
                serde_json::json!({
                    "action": "accept",
                    "content": {
                        "answer": summary,
                        "selectedIds": selected_ids,
                        "selectedLabels": selected_labels,
                        "otherText": other_text,
                    }
                })
            }
        };
    }

    match resp {
        QuestionResponse::Cancelled => serde_json::json!({
            "outcome": {
                "outcome": "cancelled"
            }
        }),
        QuestionResponse::Answered {
            selected_ids,
            selected_labels,
            other_text,
        } => {
            let summary = format_question_response_summary(prompt, resp);
            serde_json::json!({
                "outcome": {
                    "outcome": "answered",
                    "selectedIds": selected_ids,
                    "selectedLabels": selected_labels,
                    "otherText": other_text,
                    "answer": summary,
                }
            })
        }
    }
}

fn parse_usage_from_result(result: &Value) -> Option<TokenUsage> {
    if let Some(u) = result.get("usage").and_then(parse_usage_obj) {
        return Some(u);
    }
    if let Some(u) = result
        .pointer("/_meta/antigravity/turnUsage")
        .and_then(parse_usage_obj)
    {
        return Some(u);
    }
    if let Some(u) = result.get("_meta").and_then(parse_usage_obj) {
        return Some(u);
    }
    None
}

fn parse_usage_obj(obj: &Value) -> Option<TokenUsage> {
    let input_tokens = obj
        .get("inputTokens")
        .or_else(|| obj.get("input_tokens"))
        .or_else(|| obj.get("used"))
        .and_then(Value::as_u64);
    let output_tokens = obj
        .get("outputTokens")
        .or_else(|| obj.get("output_tokens"))
        .and_then(Value::as_u64);
    let cache_read_tokens = obj
        .get("cachedReadTokens")
        .or_else(|| obj.get("cacheReadTokens"))
        .or_else(|| obj.get("cache_read_input_tokens"))
        .or_else(|| obj.get("cache_read_tokens"))
        .or_else(|| obj.get("cachedTokens"))
        .or_else(|| obj.get("cached_tokens"))
        .and_then(Value::as_u64);
    let cache_creation_tokens = obj
        .get("cachedWriteTokens")
        .or_else(|| obj.get("cacheCreationTokens"))
        .or_else(|| obj.get("cache_creation_input_tokens"))
        .or_else(|| obj.get("cache_creation_tokens"))
        .and_then(Value::as_u64);

    if input_tokens.is_none()
        && output_tokens.is_none()
        && cache_read_tokens.is_none()
        && cache_creation_tokens.is_none()
    {
        return None;
    }
    let cache_read = cache_read_tokens.unwrap_or(0);
    Some(TokenUsage {
        input_tokens: input_tokens.unwrap_or(0),
        output_tokens: output_tokens.unwrap_or(0),
        cached_tokens: cache_read,
        cache_read_tokens: cache_read,
        cache_creation_tokens: cache_creation_tokens.unwrap_or(0),
        saved_tokens_estimate: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use args0_core::models::{GitPolicy, RoleClass, SessionMode};
    use std::sync::atomic::{AtomicBool, Ordering};
    use uuid::Uuid;

    fn spec(program: &str, args: &[&str]) -> AcpCommandSpec {
        AcpCommandSpec {
            program: program.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            env: HashMap::new(),
        }
    }

    #[test]
    fn agy_gets_add_dir_for_external_git_common_dir() {
        let dir = Path::new("/repo/.git");
        assert_eq!(
            agent_workspace_extra_args(&spec("agy", &["acp"]), Some(dir)),
            vec!["--add-dir".to_string(), "/repo/.git".to_string()]
        );
        assert_eq!(
            agent_workspace_extra_args(&spec("/home/u/.local/bin/agy", &["acp"]), Some(dir)),
            vec!["--add-dir".to_string(), "/repo/.git".to_string()]
        );
        // No external git dir (plain repo or non-git cwd): nothing to add.
        assert!(agent_workspace_extra_args(&spec("agy", &["acp"]), None).is_empty());
        // Other agents are untouched.
        assert!(agent_workspace_extra_args(&spec("codex-acp", &[]), Some(dir)).is_empty());
        assert!(agent_workspace_extra_args(&spec("claude-agent-acp", &[]), Some(dir)).is_empty());
        // Respect an explicit user-configured --add-dir for the same path.
        assert!(agent_workspace_extra_args(
            &spec("agy", &["acp", "--add-dir", "/repo/.git"]),
            Some(dir)
        )
        .is_empty());
        assert!(agent_workspace_extra_args(&spec("agy", &["acp", "--add-dir=/repo/.git"]), Some(dir))
            .is_empty());
    }

    #[tokio::test]
    async fn external_git_common_dir_resolves_linked_worktree_only() {
        let root = std::env::temp_dir().join(format!("args0-gitdir-test-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let wt = root.join("wt");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let st = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(st.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&st.stderr));
        };
        git(&repo, &["init", "-q"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        git(&repo, &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()]);

        let common = external_git_common_dir(&wt).await.expect("linked worktree common dir");
        assert_eq!(common, repo.join(".git").canonicalize().unwrap());
        // Main checkout's git dir is already inside its workspace.
        assert!(external_git_common_dir(&repo).await.is_none());
        // Non-git directory.
        let plain = root.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(external_git_common_dir(&plain).await.is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    fn write_mock_acp_script(dir: &Path) -> PathBuf {
        let script_path = dir.join("mock_acp.py");
        let script = r#"import json, os, sys

state = {
    "model": "gemini-2.5-pro",
    "thought_level": "medium",
    "mode": "code",
    "fast_mode": False,
}

def build_config_options():
    if state["model"] == "orchestrator-neon":
        thought_choices = [
            {"value": "low", "name": "Low"},
            {"value": "high", "name": "High"},
            {"value": "max", "name": "Max"},
        ]
    else:
        thought_choices = [
            {"value": "low", "name": "Low"},
            {"value": "medium", "name": "Medium"},
            {"value": "high", "name": "High"},
        ]
    return [
        {
            "id": "models",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": state["model"],
            "options": [
                {
                    "group": "Antigravity Modes",
                    "options": [
                        {"value": "orchestrator-neon", "name": "Orchestrator (Neon)", "description": "Multi-step planning + execution"},
                    ],
                },
                {
                    "group": "Gemini",
                    "options": [
                        {"value": "gemini-2.5-pro", "name": "Gemini 2.5 Pro"},
                    ],
                },
            ],
        },
        {
            "id": "thought_level",
            "name": "Thinking Level",
            "category": "thought_level",
            "type": "select",
            "currentValue": state["thought_level"],
            "options": thought_choices,
        },
        {
            "id": "mode",
            "name": "Agent Mode",
            "category": "mode",
            "type": "select",
            "currentValue": state["mode"],
            "options": [
                {"value": "code", "name": "Code"},
                {"value": "plan", "name": "Plan"},
            ],
        },
        {
            "id": "fast_mode",
            "name": "Fast Mode",
            "category": "speed",
            "type": "boolean",
            "currentValue": state["fast_mode"],
        },
    ]

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")

    if method == "initialize":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "Mock ACP", "version": "1.2.3"},
                "agentCapabilities": {
                    "loadSession": True,
                    "sessionCapabilities": {"load": {}, "close": {}}
                }
            }
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/new":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": "mock-sess-1",
                "configOptions": build_config_options(),
            }
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/set_config_option":
        cid = msg["params"]["configId"]
        val = msg["params"]["value"]
        if cid in ("model", "models"):
            state["model"] = val
        elif cid == "thought_level":
            state["thought_level"] = val
        elif cid == "mode":
            state["mode"] = val
        elif cid == "fast_mode":
            state["fast_mode"] = val
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"configOptions": build_config_options()}
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/close":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {}
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/prompt":
        prompt_text = msg["params"]["prompt"][0]["text"]
        if "WITHDRAW" in prompt_text or "CANCELREQ" in prompt_text:
            # Ask permission, keep streaming without waiting for the answer, then give up on
            # the request (agent-side approval timeout) and finish the turn.
            def emit(obj):
                sys.stdout.write(json.dumps(obj) + "\n")
                sys.stdout.flush()
            emit({"jsonrpc": "2.0", "id": 7, "method": "session/request_permission",
                  "params": {"sessionId": "mock-sess-1",
                             "toolCall": {"toolCallId": "call_w", "title": "rm -rf build"},
                             "options": [{"optionId": "allow_once", "name": "Allow", "kind": "allow_once"}]}})
            emit({"jsonrpc": "2.0", "method": "session/update",
                  "params": {"sessionId": "mock-sess-1",
                             "update": {"sessionUpdate": "agent_message_chunk",
                                        "content": {"type": "text", "text": "streamed while pending. "}}}})
            if "WITHDRAW" in prompt_text:
                emit({"jsonrpc": "2.0", "method": "session/update",
                      "params": {"sessionId": "mock-sess-1",
                                 "update": {"sessionUpdate": "tool_call_update", "toolCallId": "call_w",
                                            "status": "failed"}}})
            else:
                emit({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"id": 7}})
            perm_resp = json.loads(sys.stdin.readline())
            assert perm_resp["id"] == 7, perm_resp
            assert perm_resp["result"]["outcome"]["outcome"] == "cancelled", perm_resp
            emit({"jsonrpc": "2.0", "method": "session/update",
                  "params": {"sessionId": "mock-sess-1",
                             "update": {"sessionUpdate": "agent_message_chunk",
                                        "content": {"type": "text", "text": "moved on."}}}})
            emit({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
            continue
        if "SLEEP" in prompt_text:
            for cancel_line in sys.stdin:
                cmsg = json.loads(cancel_line.strip())
                if cmsg.get("method") == "session/cancel":
                    sys.stdout.write(json.dumps({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {"stopReason": "cancelled"}
                    }) + "\n")
                    sys.stdout.flush()
                    break
            continue

        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "mock-sess-1",
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"text": "Thinking about edit..."}
                }
            }
        }) + "\n")
        sys.stdout.flush()

        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "mock-sess-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call_1",
                    "title": "Write output.txt",
                    "kind": "edit",
                    "status": "pending",
                    "rawInput": {"path": "output.txt"}
                }
            }
        }) + "\n")
        sys.stdout.flush()

        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/request_permission",
            "params": {
                "sessionId": "mock-sess-1",
                "toolCall": {"toolCallId": "call_1", "title": "Write output.txt"},
                "options": [
                    {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"}
                ]
            }
        }) + "\n")
        sys.stdout.flush()

        perm_resp = json.loads(sys.stdin.readline())
        assert perm_resp["id"] == 1
        assert perm_resp["result"]["outcome"]["outcome"] == "selected"
        assert perm_resp["result"]["outcome"]["optionId"] == "allow_once"

        with open(os.path.join(os.getcwd(), "output.txt"), "w") as f:
            f.write(f"{state['model']}:{state['thought_level']}:{state['mode']}:{state['fast_mode']}\n")

        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "mock-sess-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call_1",
                    "status": "completed",
                    "rawOutput": "wrote output.txt"
                }
            }
        }) + "\n")
        sys.stdout.flush()

        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "mock-sess-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"text": "Done writing output.txt."}
                }
            }
        }) + "\n")
        sys.stdout.flush()

        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "mock-sess-1",
                "update": {
                    "sessionUpdate": "usage_update",
                    "inputTokens": 120,
                    "outputTokens": 35,
                    "cachedReadTokens": 40
                }
            }
        }) + "\n")
        sys.stdout.flush()

        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"stopReason": "end_turn"}
        }) + "\n")
        sys.stdout.flush()
"#;
        std::fs::write(&script_path, script).unwrap();
        script_path
    }

    #[tokio::test]
    async fn streams_events_handles_id_collision_permissions_and_cancel() {
        let dir = std::env::temp_dir().join(format!("args0-acp-client-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = write_mock_acp_script(&dir);

        let spec = AcpCommandSpec {
            program: "python3".into(),
            args: vec![script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };

        // 1. Verify probe_provider_catalog discovers models (including grouped Orchestrator),
        //    modes, thinking levels, and refreshes model-dependent options on override.
        let base_catalog =
            probe_provider_catalog("agy", &spec, &dir, &HashMap::new(), Duration::from_secs(5))
                .await;
        assert!(base_catalog.available);
        assert!(base_catalog.probed);
        assert_eq!(base_catalog.agent_name.as_deref(), Some("Mock ACP"));
        assert_eq!(base_catalog.models.len(), 2);
        assert_eq!(base_catalog.models[0].model_id, "orchestrator-neon");
        assert_eq!(base_catalog.models[0].name, "Orchestrator (Neon)");
        assert_eq!(
            base_catalog.models[0].group.as_deref(),
            Some("Antigravity Modes")
        );
        assert_eq!(base_catalog.model_config_id.as_deref(), Some("models"));
        assert_eq!(
            base_catalog.thinking_config_id.as_deref(),
            Some("thought_level")
        );
        assert_eq!(base_catalog.thinking_levels.len(), 3);
        assert_eq!(base_catalog.modes.len(), 2);

        let mut overrides = HashMap::new();
        overrides.insert("models".into(), Value::String("orchestrator-neon".into()));
        let neon_catalog =
            probe_provider_catalog("agy", &spec, &dir, &overrides, Duration::from_secs(5)).await;
        assert_eq!(
            neon_catalog.current_model_id.as_deref(),
            Some("orchestrator-neon")
        );
        assert!(neon_catalog
            .thinking_levels
            .iter()
            .any(|t| t.value == "max"));

        // 2. Verify apply_role_config applies model -> mode -> thinking_level -> acp_config
        //    and streaming + permission + cancel continue working cleanly.
        let mut session = AcpSession::spawn(&spec, &dir).await.unwrap();
        session.initialize().await.unwrap();
        assert!(session.supports_load_session());
        let init = session.new_session_detailed(&dir).await.unwrap();
        assert_eq!(init.session_id, "mock-sess-1");

        let mut extra = HashMap::new();
        extra.insert("fast_mode".into(), Value::Bool(true));
        let role = Role {
            name: "Proposer".into(),
            provider: AcpProvider::Agy,
            model: Some("orchestrator-neon".into()),
            thinking_level: Some("max".into()),
            agent_mode: Some("plan".into()),
            acp_config: extra,
            role_class: RoleClass::Worker,
            default_mode: SessionMode::Continue,
            git_policy: GitPolicy::ReviewGated,
            worktree_scope: None,
            default_lease: None,
            kernel_access: true,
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
            routing: args0_core::models::RoleRoutingPolicy::default(),
        };
        let applied = session.apply_role_config(&role).await.unwrap();
        assert_eq!(applied.current_model_id.as_deref(), Some("orchestrator-neon"));
        assert_eq!(applied.current_mode_id.as_deref(), Some("plan"));

        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let mut events = Vec::new();
        let perm_called = Arc::new(AtomicBool::new(false));
        let perm_flag = Arc::clone(&perm_called);

        let outcome = session
            .prompt(
                "Please edit",
                cancel_rx,
                |evt| events.push(evt),
                move |req| {
                    let flag = Arc::clone(&perm_flag);
                    async move {
                        flag.store(true, Ordering::SeqCst);
                        assert_eq!(req.options[0].option_id, "allow_once");
                        PermissionDecision::Selected {
                            option_id: "allow_once".into(),
                        }
                    }
                },
            )
            .await
            .unwrap();

        assert!(perm_called.load(Ordering::SeqCst));
        assert_eq!(outcome.stop_reason, "end_turn");
        assert_eq!(outcome.full_text, "Done writing output.txt.");
        let usage = outcome.usage.unwrap();
        assert_eq!(usage.input_tokens, 120);
        assert_eq!(usage.output_tokens, 35);
        assert_eq!(usage.cached_tokens, 40);
        assert_eq!(
            std::fs::read_to_string(dir.join("output.txt")).unwrap(),
            "orchestrator-neon:max:plan:True\n"
        );
        assert!(events
            .iter()
            .any(|e| matches!(e, AcpEvent::ThinkingDelta { .. })));
        assert!(events.iter().any(|e| matches!(e, AcpEvent::ToolCall { .. })));
        assert!(events
            .iter()
            .any(|e| matches!(e, AcpEvent::ToolCallUpdate { .. })));
        assert!(events.iter().any(|e| matches!(e, AcpEvent::TextDelta { .. })));
        assert!(events.iter().any(|e| matches!(e, AcpEvent::Completed { .. })));

        // A pending permission doesn't stall the stream, and an agent that withdraws it
        // (terminal tool_call_update, or `$/cancel_request`) gets a `cancelled` answer while
        // the client-side decision future is dropped unresolved.
        for prompt in ["WITHDRAW", "CANCELREQ"] {
            let dropped = Arc::new(AtomicBool::new(false));
            struct DropFlag(Arc<AtomicBool>);
            impl Drop for DropFlag {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            let (_keep_tx, keep_rx) = watch::channel(false);
            let flag = Arc::clone(&dropped);
            let mut texts = Vec::new();
            let out = tokio::time::timeout(
                Duration::from_secs(10),
                session.prompt(
                    prompt,
                    keep_rx,
                    |e| {
                        if let AcpEvent::TextDelta { text } = e {
                            texts.push(text);
                        }
                    },
                    move |_| {
                        let guard = DropFlag(Arc::clone(&flag));
                        async move {
                            let _guard = guard;
                            std::future::pending::<PermissionDecision>().await
                        }
                    },
                ),
            )
            .await
            .expect("a withdrawn permission must not block the turn")
            .unwrap();
            assert_eq!(out.stop_reason, "end_turn", "{prompt}");
            assert_eq!(out.full_text, "streamed while pending. moved on.", "{prompt}");
            assert!(dropped.load(Ordering::SeqCst), "{prompt}: client prompt must be retracted");
        }

        // Verify cancellation cleanly interrupts a long-running prompt.
        let (cancel_tx2, cancel_rx2) = watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = cancel_tx2.send(true);
        });
        let cancel_outcome = session
            .prompt("SLEEP", cancel_rx2, |_| {}, |_| async {
                PermissionDecision::Cancelled
            })
            .await
            .unwrap();
        assert_eq!(cancel_outcome.stop_reason, "cancelled");

        session.close_session().await;
        session.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefers_config_options_over_legacy_flattened_models() {
        let both_payload = serde_json::json!({
            "sessionId": "s1",
            "models": {
                "currentModelId": "gemini-4-neon-high",
                "availableModels": [
                    {"modelId": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)"},
                    {"modelId": "gemini-4-neon-low", "name": "Gemini 4 Neon (Low)"},
                    {"modelId": "gemini-pro-orchestrator-neon", "name": "Orchestrator (Neon)"}
                ]
            },
            "modes": {
                "currentModeId": "default",
                "availableModes": [
                    {"id": "legacy-mode", "name": "Legacy Mode"}
                ]
            },
            "configOptions": [
                {
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "gemini-4-neon",
                    "options": [
                        {"value": "gemini-4-neon", "name": "Gemini 4 Neon"},
                        {"value": "gemini-pro-orchestrator-neon", "name": "Orchestrator (Neon)"}
                    ]
                },
                {
                    "id": "thought_level",
                    "name": "Thinking Level",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "high",
                    "options": [
                        {"value": "low", "name": "Low"},
                        {"value": "high", "name": "High"}
                    ]
                },
                {
                    "id": "mode",
                    "name": "Mode",
                    "category": "mode",
                    "type": "select",
                    "currentValue": "default",
                    "options": [
                        {"value": "default", "name": "Default", "description": "Ask before edits"},
                        {"value": "plan", "name": "Plan"}
                    ]
                }
            ]
        });

        let info = parse_session_init_info(&both_payload, None);
        assert_eq!(info.models.len(), 2);
        assert_eq!(info.models[0].model_id, "gemini-4-neon");
        assert_eq!(info.models[1].model_id, "gemini-pro-orchestrator-neon");
        assert!(!info.models.iter().any(|m| m.model_id == "gemini-4-neon-high"));
        assert_eq!(info.current_model_id.as_deref(), Some("gemini-4-neon"));
        assert_eq!(info.modes.len(), 2);
        assert!(!info.modes.iter().any(|m| m.id == "legacy-mode"));

        let legacy_only_payload = serde_json::json!({
            "sessionId": "s2",
            "models": {
                "currentModelId": "legacy-m1",
                "availableModels": [
                    {"modelId": "legacy-m1", "name": "Legacy M1"}
                ]
            }
        });
        let legacy_info = parse_session_init_info(&legacy_only_payload, None);
        assert_eq!(legacy_info.models.len(), 1);
        assert_eq!(legacy_info.models[0].model_id, "legacy-m1");
        assert_eq!(legacy_info.current_model_id.as_deref(), Some("legacy-m1"));
    }

    #[test]
    fn inspects_safe_external_defaults_and_redacts_secrets() {
        let home = std::env::temp_dir().join(format!("args0-ext-def-{}", Uuid::new_v4()));

        // Missing files still return path + instructions cleanly.
        let missing_agy = inspect_external_defaults_in_home("agy", &home).unwrap();
        assert!(!missing_agy.settings_exists);
        assert!(missing_agy.entries.is_empty());
        assert!(missing_agy.how_to_change.contains("/model"));
        assert!(inspect_external_defaults_in_home("custom-x", &home).is_none());

        // Populate agy settings.json including nested orchestrator settings + secrets.
        let agy_dir = home.join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&agy_dir).unwrap();
        std::fs::write(
            agy_dir.join("settings.json"),
            r#"{
                "apiKey": "SECRET-MUST-NOT-LEAK",
                "authToken": "SECRET-TOKEN",
                "model": "gemini-pro-orchestrator-neon",
                "agentMode": "auto",
                "orchestrator": {
                    "plannerModel": "gemini-4-carbon",
                    "plannerThinkingLevel": "high",
                    "executorModel": "gemini-4-neon",
                    "executorThinkingLevel": "medium",
                    "secretToken": "NOPE"
                },
                "modelThinking": {
                    "gemini-4-neon": "high",
                    "gemini-4-carbon": "medium",
                    "gemini-4-hydrogen": "low",
                    "gemini-pro-orchestrator-neon": "xhigh",
                    "gemini-pro-orchestrator": "high",
                    "gemini-pro-orchestrator-argon": "medium",
                    "claude-opus-5-5": "high",
                    "claude-sonnet-5-5": "medium",
                    "model-9": "low",
                    "model-10": "medium",
                    "model-11": "high",
                    "model-12": "low",
                    "model-13": "medium",
                    "model-14": "high"
                },
                "unrelatedSetting": 123
            }"#,
        )
        .unwrap();

        let agy_info = inspect_external_defaults_in_home("agy", &home).unwrap();
        assert!(agy_info.settings_exists);
        let serialized = serde_json::to_string(&agy_info).unwrap();
        assert!(!serialized.contains("SECRET"));
        assert!(!serialized.contains("NOPE"));
        assert!(!serialized.contains("unrelatedSetting"));
        assert!(
            agy_info.entries.len() > 12,
            "expected > 12 safe entries so multi-model settings are not truncated at 12, got {}",
            agy_info.entries.len()
        );
        assert!(agy_info
            .entries
            .iter()
            .any(|e| e.label == "orchestrator.plannerThinkingLevel" && e.value == "high"));
        assert!(agy_info
            .entries
            .iter()
            .any(|e| e.label == "orchestrator.executorThinkingLevel" && e.value == "medium"));
        assert!(agy_info
            .entries
            .iter()
            .any(|e| e.label == "modelThinking.model-14" && e.value == "high"));

        // Populate codex config.toml and claude settings.json.
        let codex_dir = home.join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("config.toml"),
            "model = \"gpt-5-codex\"\nmodel_reasoning_effort = \"high\"\nsecret_key = \"nope\"\n",
        )
        .unwrap();
        let codex_info = inspect_external_defaults_in_home("codex", &home).unwrap();
        assert!(codex_info.settings_exists);
        assert_eq!(codex_info.entries.len(), 2);
        assert_eq!(codex_info.entries[0].label, "model");
        assert_eq!(codex_info.entries[1].label, "model_reasoning_effort");

        let claude_dir = home.join(".claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(
            claude_dir.join("settings.json"),
            r#"{"model": "claude-sonnet-4-6", "alwaysThinkingEnabled": true, "permissions": {"defaultMode": "plan"}}"#,
        )
        .unwrap();
        let claude_info = inspect_external_defaults_in_home("claude-code", &home).unwrap();
        assert!(claude_info.settings_exists);
        assert_eq!(claude_info.entries.len(), 3);
        assert!(claude_info
            .entries
            .iter()
            .any(|e| e.label == "permissions.defaultMode" && e.value == "plan"));

        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn injects_mcp_servers_and_handles_interactive_questions_and_elicitation() {
        let dir = std::env::temp_dir().join(format!("args0-acp-mcp-qa-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let script_path = dir.join("mock_mcp_qa_acp.py");
        std::fs::write(
            &script_path,
            r#"import json, sys

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {
                    "loadSession": True,
                    "mcpCapabilities": {"http": True}
                }
            }
        }) + "\n")
        sys.stdout.flush()
    elif method in ("session/new", "session/load"):
        mcps = msg["params"].get("mcpServers", [])
        assert len(mcps) == 1
        assert mcps[0]["name"] == "args0"
        assert mcps[0]["command"] == "/usr/local/bin/args0"
        assert mcps[0]["env"] == [{"name": "ARGS0_MCP_TOKEN", "value": "tok-123"}]
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"sessionId": "mcp-sess-1"}
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/prompt":
        prompt_text = msg["params"]["prompt"][0]["text"]
        if prompt_text == "CANCEL_Q":
            sys.stdout.write(json.dumps({
                "jsonrpc": "2.0",
                "id": 70,
                "method": "session/ask_user",
                "params": {"question": "Hang until cancelled?", "options": ["Wait"]}
            }) + "\n")
            sys.stdout.flush()
            q_resp = json.loads(sys.stdin.readline())
            assert q_resp["result"]["outcome"]["outcome"] == "cancelled"
            # Wait for session/cancel
            for c_raw in sys.stdin:
                cmsg = json.loads(c_raw.strip())
                if cmsg.get("method") == "session/cancel":
                    sys.stdout.write(json.dumps({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {"stopReason": "cancelled"}
                    }) + "\n")
                    sys.stdout.flush()
                    break
            continue

        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": 51,
            "method": "session/ask_user",
            "params": {
                "question": "Pick gate seed",
                "options": [
                    {"id": "s42", "label": "Seed 42", "recommended": True},
                    {"id": "s7", "label": "Seed 7"}
                ]
            }
        }) + "\n")
        sys.stdout.flush()
        ans1 = json.loads(sys.stdin.readline())
        assert ans1["id"] == 51
        assert ans1["result"]["outcome"]["outcome"] == "answered"
        assert ans1["result"]["outcome"]["selectedIds"] == ["s42"]

        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": 52,
            "method": "elicitation/create",
            "params": {
                "message": "Choose metric",
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "metric": {"type": "string", "enum": ["F1", "AUROC"]}
                    }
                }
            }
        }) + "\n")
        sys.stdout.flush()
        ans2 = json.loads(sys.stdin.readline())
        assert ans2["id"] == 52
        assert ans2["result"]["action"] == "accept"
        assert ans2["result"]["content"]["answer"] == "AUROC"

        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "mcp-sess-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"text": "Selected " + ans1["result"]["outcome"]["answer"] + " & " + ans2["result"]["content"]["answer"]}
                }
            }
        }) + "\n")
        sys.stdout.flush()
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"stopReason": "end_turn"}
        }) + "\n")
        sys.stdout.flush()
"#,
        )
        .unwrap();

        let mcp_stdio = McpServerSpec::stdio(
            "args0",
            "/usr/local/bin/args0",
            vec!["mcp-bridge".into(), "--endpoint".into(), "http://127.0.0.1:9000/mcp".into()],
            vec![McpEnvVar {
                name: "ARGS0_MCP_TOKEN".into(),
                value: "tok-123".into(),
            }],
        );
        let serialized = serde_json::to_value(&mcp_stdio).unwrap();
        assert!(serialized.get("type").is_none());
        assert_eq!(serialized["env"][0]["name"], "ARGS0_MCP_TOKEN");

        let mcp_http = McpServerSpec::http(
            "args0",
            "http://127.0.0.1:9000/mcp",
            vec![McpHttpHeader {
                name: "Authorization".into(),
                value: "Bearer tok-123".into(),
            }],
        );
        assert_eq!(serde_json::to_value(&mcp_http).unwrap()["type"], "http");

        let spec = AcpCommandSpec {
            program: "python3".into(),
            args: vec![script_path.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        let mut session = AcpSession::spawn(&spec, &dir).await.unwrap();
        session.initialize().await.unwrap();
        assert!(session.supports_http_mcp());

        let init = session
            .new_session_with_mcp(&dir, std::slice::from_ref(&mcp_stdio))
            .await
            .unwrap();
        assert_eq!(init.session_id, "mcp-sess-1");
        assert!(session
            .load_session_with_mcp("mcp-sess-1", &dir, std::slice::from_ref(&mcp_stdio))
            .await
            .unwrap());

        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let outcome = session
            .prompt_with_callbacks(
                "Run with Q&A",
                cancel_rx,
                |_| {},
                |_| async { PermissionDecision::Cancelled },
                |q| async move {
                    if q.question.contains("Pick gate seed") {
                        assert_eq!(q.options.len(), 2);
                        assert!(q.options[0].recommended);
                        QuestionResponse::Answered {
                            selected_ids: vec!["s42".into()],
                            selected_labels: vec!["Seed 42".into()],
                            other_text: None,
                        }
                    } else {
                        assert_eq!(q.options.len(), 2);
                        QuestionResponse::Answered {
                            selected_ids: vec!["opt_2".into()],
                            selected_labels: vec!["AUROC".into()],
                            other_text: None,
                        }
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(outcome.full_text, "Selected Seed 42 & AUROC");

        // Cancel while blocked on a mid-turn question.
        let (cancel_tx2, cancel_rx2) = watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            let _ = cancel_tx2.send(true);
        });
        let cancelled = session
            .prompt_with_callbacks(
                "CANCEL_Q",
                cancel_rx2,
                |_| {},
                |_| async { PermissionDecision::Cancelled },
                |_q| async move {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    QuestionResponse::Cancelled
                },
            )
            .await
            .unwrap();
        assert_eq!(cancelled.stop_reason, "cancelled");

        session.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_acp_quota_pools_for_codex_claude_and_snake_case() {
        let codex_payload = serde_json::json!({
            "pools": [
                {
                    "poolId": "codex",
                    "state": "available",
                    "meters": [
                        {
                            "meterId": "primary",
                            "usedPercent": 64,
                            "window": "PT5H",
                            "resetsAt": "2026-12-14T18:51:18.000Z"
                        },
                        {
                            "meterId": "secondary",
                            "usedPercent": 29,
                            "window": "P7D",
                            "resetsAt": "2026-12-20T16:05:08.000Z"
                        }
                    ]
                },
                {
                    "poolId": "credits",
                    "label": "Credits",
                    "state": "available",
                    "meters": [
                        {
                            "meterId": "balance",
                            "remaining": 575.40987,
                            "unit": "credits"
                        }
                    ]
                }
            ]
        });
        let codex_pools = parse_quota_pools(&codex_payload);
        assert_eq!(codex_pools.len(), 2);
        assert_eq!(codex_pools[0].pool_id, "codex");
        assert_eq!(codex_pools[0].meters[0].used_percent, Some(64.0));
        assert_eq!(codex_pools[0].meters[0].window.as_deref(), Some("PT5H"));
        assert_eq!(codex_pools[1].meters[0].remaining, Some(575.40987));
        assert_eq!(codex_pools[1].meters[0].unit.as_deref(), Some("credits"));

        let claude_payload = serde_json::json!({
            "pools": [
                {
                    "poolId": "plan",
                    "label": "Plan usage",
                    "state": "exhausted",
                    "meters": [
                        {
                            "meterId": "five_hour",
                            "label": "5-hour limit",
                            "usedPercent": 100,
                            "window": "PT5H",
                            "resetsAt": "2026-12-14T18:00:00.000Z",
                            "status": "exceeded"
                        },
                        {
                            "meterId": "seven_day",
                            "label": "Weekly limit",
                            "usedPercent": 16.4,
                            "window": "P7D",
                            "resetsAt": "2026-12-20T19:00:00.000Z"
                        }
                    ]
                },
                {
                    "poolId": "extra_usage",
                    "label": "Extra usage",
                    "state": "available",
                    "meters": [
                        {
                            "meterId": "monthly_cap",
                            "label": "Monthly spend limit",
                            "usedPercent": 16,
                            "used": 16.04,
                            "limit": 100,
                            "unit": "USD"
                        }
                    ]
                }
            ]
        });
        let claude_pools = parse_quota_pools(&claude_payload);
        assert_eq!(claude_pools.len(), 2);
        assert_eq!(claude_pools[0].state.as_deref(), Some("exhausted"));
        assert_eq!(claude_pools[0].meters[0].status.as_deref(), Some("exceeded"));
        assert_eq!(claude_pools[0].meters[1].used_percent, Some(16.4));
        assert_eq!(claude_pools[1].meters[0].used, Some(16.04));
        assert_eq!(claude_pools[1].meters[0].limit, Some(100.0));
        assert_eq!(claude_pools[1].meters[0].unit.as_deref(), Some("USD"));

        let snake_payload = serde_json::json!({
            "pools": [
                {
                    "pool_id": "custom_pool",
                    "meters": [
                        {
                            "meter_id": "daily_req",
                            "used_percent": 45.5,
                            "resets_at": "2026-12-15T00:00:00Z"
                        }
                    ]
                }
            ]
        });
        let snake_pools = parse_quota_pools(&snake_payload);
        assert_eq!(snake_pools[0].pool_id, "custom_pool");
        assert_eq!(snake_pools[0].meters[0].meter_id, "daily_req");
        assert_eq!(snake_pools[0].meters[0].used_percent, Some(45.5));
        assert_eq!(
            snake_pools[0].meters[0].resets_at.as_deref(),
            Some("2026-12-15T00:00:00Z")
        );
    }

    #[test]
    fn parses_agy_usage_json_with_sorting_rounding_and_exhausted_state() {
        let raw = r#"{"conversation_id":"","status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","description":"Models within this group: Gemini 4 Neon","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.6257713437080383,"reset_time":"2026-12-20T04:37:02Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.7638662457466125,"reset_time":"2026-12-14T17:58:37Z"}]},{"name":"Claude and GPT models","description":"3P models","buckets":[{"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.0,"reset_time":"2026-12-19T15:59:16Z"},{"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.9}]}]}}}"#;
        let pools = parse_agy_usage_json(raw).unwrap();
        assert_eq!(pools.len(), 2);

        // First group: 5h sorted before weekly, rounded to 0.1%
        assert_eq!(pools[0].pool_id, "gemini_models");
        assert_eq!(pools[0].label.as_deref(), Some("Gemini Models"));
        assert_eq!(pools[0].state.as_deref(), Some("available"));
        assert_eq!(pools[0].meters.len(), 2);
        assert_eq!(pools[0].meters[0].meter_id, "gemini-5h");
        assert_eq!(pools[0].meters[0].window.as_deref(), Some("PT5H"));
        assert_eq!(pools[0].meters[0].label.as_deref(), Some("5-hour limit"));
        assert_eq!(pools[0].meters[0].used_percent, Some(23.6));
        assert_eq!(pools[0].meters[0].status.as_deref(), Some("ok"));
        assert_eq!(pools[0].meters[1].meter_id, "gemini-weekly");
        assert_eq!(pools[0].meters[1].window.as_deref(), Some("P7D"));
        assert_eq!(pools[0].meters[1].label.as_deref(), Some("Weekly limit"));
        assert_eq!(pools[0].meters[1].used_percent, Some(37.4));

        // Second group: exhausted because weekly remaining_fraction == 0.0
        assert_eq!(pools[1].pool_id, "claude_and_gpt_models");
        assert_eq!(pools[1].state.as_deref(), Some("exhausted"));
        assert_eq!(pools[1].meters[0].meter_id, "3p-5h");
        assert_eq!(pools[1].meters[0].used_percent, Some(10.0));
        assert_eq!(pools[1].meters[0].resets_at, None);
        assert_eq!(pools[1].meters[1].meter_id, "3p-weekly");
        assert_eq!(pools[1].meters[1].used_percent, Some(100.0));
        assert_eq!(pools[1].meters[1].status.as_deref(), Some("exceeded"));
    }

    #[test]
    fn parses_opencode_usage_json_with_windows_resets_and_explicit_limited_state() {
        let raw = r#"{"location":{"directory":"/home/example"},"data":{"workspace":{"id":"org_example","usageURL":"https://opencode.ai/console/org_example/activity/overview"},"go":{"rolling":{"percent":35,"limited":true,"resetsAt":1797492442000},"weekly":{"percent":14,"limited":false,"resetsAt":1797811200000},"monthly":{"percent":7,"limited":false,"resetsAt":1800123820000}},"budgets":[]}}"#;
        let pools = parse_opencode_usage_json(raw).unwrap();
        assert_eq!(pools.len(), 1);
        let pool = &pools[0];
        assert_eq!(pool.pool_id, "opencode");
        assert_eq!(pool.label.as_deref(), Some("OpenCode"));
        assert_eq!(pool.state.as_deref(), Some("exhausted"));
        assert_eq!(
            pool.url.as_deref(),
            Some("https://opencode.ai/console/org_example/activity/overview")
        );
        assert_eq!(pool.meters.len(), 3);
        assert_eq!(pool.meters[0].meter_id, "rolling");
        assert_eq!(pool.meters[0].label.as_deref(), Some("5-hour limit"));
        assert_eq!(pool.meters[0].used_percent, Some(35.0));
        assert_eq!(pool.meters[0].window.as_deref(), Some("PT5H"));
        assert_eq!(
            pool.meters[0].resets_at.as_deref(),
            Some("2026-12-17T07:27:22.000Z")
        );
        assert_eq!(pool.meters[0].status.as_deref(), Some("exceeded"));
        assert_eq!(pool.meters[1].window.as_deref(), Some("P7D"));
        assert_eq!(pool.meters[1].status, None);
        assert_eq!(pool.meters[2].window.as_deref(), Some("P1M"));
        assert_eq!(pool.meters[2].used_percent, Some(7.0));

        let no_go = r#"{"data":{"workspace":{"id":"org_example","usageURL":"https://example.test"},"budgets":[]}}"#;
        assert!(parse_opencode_usage_json(no_go).unwrap().is_empty());
        let invalid = raw.replace("\"percent\":35", "\"percent\":101");
        assert!(parse_opencode_usage_json(&invalid)
            .unwrap_err()
            .to_string()
            .contains("percent"));
    }

    #[test]
    fn builds_opencode_usage_command_from_acp_and_bare_invocations() {
        let acp_spec = AcpCommandSpec {
            program: "/opt/opencode".into(),
            args: vec!["--verbose".into(), "acp".into()],
            env: HashMap::new(),
        };
        assert_eq!(
            opencode_usage_command_args("custom", &acp_spec),
            Some(vec![
                "--verbose".into(),
                "api".into(),
                "get".into(),
                "/api/experimental/usage/limits".into(),
            ])
        );
        let bare_spec = AcpCommandSpec {
            program: "opencode".into(),
            args: Vec::new(),
            env: HashMap::new(),
        };
        assert_eq!(
            opencode_usage_command_args("opencode", &bare_spec),
            Some(vec![
                "api".into(),
                "get".into(),
                "/api/experimental/usage/limits".into(),
            ])
        );
    }

    #[tokio::test]
    async fn probes_quota_across_acp_variants_native_cli_and_streaming_updates() {
        let dir = std::env::temp_dir().join(format!("args0-acp-quota-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // (a) Codex pattern: pre-session quota/status returns pools immediately; session/new not called
        let codex_script = dir.join("mock_codex.py");
        std::fs::write(
            &codex_script,
            r#"import json, sys
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {"quota": {}}}}
    elif m == "quota/status":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"pools": [{"poolId": "codex", "state": "available", "meters": [{"meterId": "primary", "usedPercent": 42, "window": "PT5H"}]}]}}
    elif m == "session/new":
        raise RuntimeError("session/new should not be called when pre-session quota/status is non-empty")
    else:
        resp = {"jsonrpc": "2.0", "id": rid, "result": {}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();
        let codex_spec = AcpCommandSpec {
            program: "python3".into(),
            args: vec![codex_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        let codex_q = probe_provider_quota("codex", &codex_spec, &dir, Duration::from_secs(5)).await;
        assert!(codex_q.available);
        assert!(codex_q.supported);
        assert_eq!(codex_q.source, "acp");
        assert!(codex_q.fetched);
        assert!(codex_q.error.is_none());
        assert_eq!(codex_q.pools.len(), 1);
        assert_eq!(codex_q.pools[0].pool_id, "codex");
        assert_eq!(codex_q.pools[0].meters[0].used_percent, Some(42.0));

        // (b) Claude pattern: empty pools pre-session, populated after session/new; also emits quota/status_update during prompt
        let claude_script = dir.join("mock_claude.py");
        std::fs::write(
            &claude_script,
            r#"import json, sys
has_session = False
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {"quota": {}, "sessionCapabilities": {"close": {}}}}}
    elif m == "session/new":
        has_session = True
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "cl-sess-1"}}
    elif m == "quota/status":
        pools = [] if not has_session else [{"poolId": "plan", "label": "Plan usage", "state": "available", "meters": [{"meterId": "five_hour", "usedPercent": 55, "window": "PT5H"}]}]
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"pools": pools}}
    elif m == "session/prompt":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "quota/status_update",
            "params": {"pools": [{"poolId": "plan", "state": "available", "meters": [{"meterId": "five_hour", "usedPercent": 58, "window": "PT5H"}]}]}
        }) + "\n")
        sys.stdout.flush()
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}}
    else:
        resp = {"jsonrpc": "2.0", "id": rid, "result": {}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();
        let claude_spec = AcpCommandSpec {
            program: "python3".into(),
            args: vec![claude_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        let claude_q =
            probe_provider_quota("claude-code", &claude_spec, &dir, Duration::from_secs(5)).await;
        assert!(claude_q.supported);
        assert_eq!(claude_q.source, "acp");
        assert!(claude_q.error.is_none());
        assert_eq!(claude_q.pools.len(), 1);
        assert_eq!(claude_q.pools[0].meters[0].used_percent, Some(55.0));

        // Verify streaming quota/status_update notification during prompt_with_callbacks
        let mut claude_sess = AcpSession::spawn(&claude_spec, &dir).await.unwrap();
        claude_sess.initialize().await.unwrap();
        assert!(claude_sess.supports_quota());
        claude_sess.new_session_detailed(&dir).await.unwrap();
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let mut seen_events = Vec::new();
        claude_sess
            .prompt(
                "hi",
                cancel_rx,
                |ev| seen_events.push(ev),
                |_| async { PermissionDecision::Cancelled },
            )
            .await
            .unwrap();
        assert!(seen_events.iter().any(|ev| matches!(
            ev,
            AcpEvent::QuotaStatusUpdate { pools } if pools.len() == 1 && pools[0].meters[0].used_percent == Some(58.0)
        )));
        claude_sess.shutdown().await.unwrap();

        // (c) agy CLI fallback (`args: [script, "acp"]` -> `[script, "usage", "--json"]`)
        let agy_script = dir.join("mock_agy.py");
        std::fs::write(
            &agy_script,
            r#"import json, sys
mode = sys.argv[1] if len(sys.argv) > 1 else ""
if mode == "usage":
    sys.stdout.write(json.dumps({"status": "SUCCESS", "command": {"name": "usage", "data": {"groups": [{"name": "Gemini Models", "buckets": [{"id": "g-5h", "window": "5h", "remaining_fraction": 0.75}]}]}}}) + "\n")
    sys.stdout.flush()
    sys.exit(0)
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {}}}
    else:
        resp = {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "Method not found"}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();
        let agy_spec = AcpCommandSpec {
            program: "python3".into(),
            args: vec![agy_script.to_string_lossy().into_owned(), "acp".into()],
            env: HashMap::new(),
        };
        let agy_q = probe_provider_quota("agy", &agy_spec, &dir, Duration::from_secs(5)).await;
        assert!(agy_q.supported);
        assert_eq!(agy_q.source, "cli");
        assert!(agy_q.error.is_none());
        assert_eq!(agy_q.pools.len(), 1);
        assert_eq!(agy_q.pools[0].meters[0].used_percent, Some(25.0));

        // (d) OpenCode CLI fallback (`acp` -> `api get /api/experimental/usage/limits`)
        let opencode_script = dir.join("mock_opencode.py");
        std::fs::write(
            &opencode_script,
            r#"import json, sys
mode = sys.argv[1] if len(sys.argv) > 1 else ""
if mode == "api":
    assert sys.argv[2:] == ["get", "/api/experimental/usage/limits"]
    sys.stdout.write(json.dumps({"location": {"directory": "/tmp"}, "data": {"workspace": {"id": "org_test", "usageURL": "https://example.test/usage"}, "go": {"rolling": {"percent": 36, "limited": False, "resetsAt": 1797492442000}, "weekly": {"percent": 14, "limited": False, "resetsAt": 1797811200000}, "monthly": {"percent": 7, "limited": False, "resetsAt": 1800123820000}}, "budgets": []}}) + "\n")
    sys.stdout.flush()
    sys.exit(0)
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {}}}
    else:
        resp = {"jsonrpc": "2.0", "id": rid, "result": {}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();
        let opencode_spec = AcpCommandSpec {
            program: "python3".into(),
            args: vec![opencode_script.to_string_lossy().into_owned(), "acp".into()],
            env: HashMap::new(),
        };
        let opencode_q =
            probe_provider_quota("opencode", &opencode_spec, &dir, Duration::from_secs(5)).await;
        assert!(opencode_q.supported);
        assert_eq!(opencode_q.display_name, "OpenCode");
        assert_eq!(opencode_q.source, "cli");
        assert!(opencode_q.error.is_none());
        assert_eq!(opencode_q.pools.len(), 1);
        assert_eq!(opencode_q.pools[0].pool_id, "opencode");
        assert_eq!(opencode_q.pools[0].meters[0].used_percent, Some(36.0));
        assert_eq!(
            opencode_q.pools[0].meters[0].window.as_deref(),
            Some("PT5H")
        );

        // (e) Unsupported agent (no quota capability or supported native CLI)
        let unsup_spec = AcpCommandSpec {
            program: "python3".into(),
            args: vec![agy_script.to_string_lossy().into_owned(), "acp".into()],
            env: HashMap::new(),
        };
        let unsup_q =
            probe_provider_quota("custom-agent", &unsup_spec, &dir, Duration::from_secs(5)).await;
        assert!(unsup_q.available);
        assert!(!unsup_q.supported);
        assert_eq!(unsup_q.source, "none");
        assert!(unsup_q.pools.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_acp_env_substitutes_single_pass_and_preserves_invalid_or_missing() {
        let mut input = HashMap::new();
        input.insert("EXACT".into(), "${NVIDIA_API_KEY}".into());
        input.insert("HEADER".into(), "Bearer ${TOKEN}".into());
        input.insert("MULTI".into(), "${HOST}:${PORT}/v1".into());
        input.insert("MISSING".into(), "${DOES_NOT_EXIST}".into());
        input.insert("EMPTY_BRACES".into(), "${}".into());
        input.insert("INVALID_NAME".into(), "${1BAD}".into());
        input.insert("UNCLOSED".into(), "prefix-${OPEN".into());
        input.insert("NON_RECURSIVE".into(), "${INDIRECT}".into());
        input.insert("PLAIN".into(), "literal-value".into());
        input.insert("UTF8".into(), "ключ=${TOKEN}→é".into());

        let expanded = expand_acp_env_with(&input, |key| match key {
            "NVIDIA_API_KEY" => Some("nvapi-secret".into()),
            "TOKEN" => Some("tok-123".into()),
            "HOST" => Some("127.0.0.1".into()),
            "PORT" => Some("8080".into()),
            "INDIRECT" => Some("${NVIDIA_API_KEY}".into()),
            _ => None,
        });

        assert_eq!(expanded["EXACT"], "nvapi-secret");
        assert_eq!(expanded["HEADER"], "Bearer tok-123");
        assert_eq!(expanded["MULTI"], "127.0.0.1:8080/v1");
        assert_eq!(expanded["MISSING"], "${DOES_NOT_EXIST}");
        assert_eq!(expanded["EMPTY_BRACES"], "${}");
        assert_eq!(expanded["INVALID_NAME"], "${1BAD}");
        assert_eq!(expanded["UNCLOSED"], "prefix-${OPEN");
        assert_eq!(expanded["NON_RECURSIVE"], "${NVIDIA_API_KEY}");
        assert_eq!(expanded["PLAIN"], "literal-value");
        assert_eq!(expanded["UTF8"], "ключ=tok-123→é");
    }

    #[test]
    fn discovers_provider_mcp_servers_and_injects_allowlisted_claude_servers() {
        let tmp = std::env::temp_dir().join(format!(
            "args0_mcp_discover_{}",
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let home = tmp.join("home");
        let project = tmp.join("project");
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::create_dir_all(project.join(".codex")).unwrap();
        std::fs::write(
            home.join(".codex/config.toml"),
            "[mcp_servers.posthog]\ncommand = \"npx\"\n\n[mcp_servers.docs]\nurl = \"https://docs.example/mcp\"\nenabled = false\n",
        )
        .unwrap();
        std::fs::write(
            project.join(".codex/config.toml"),
            "[mcp_servers.repo]\ncommand = \"repo-mcp\"\n",
        )
        .unwrap();
        std::fs::write(
            home.join(".claude.json"),
            r#"{"mcpServers":{
                "linear":{"type":"http","url":"https://linear.example/mcp","headers":{"Authorization":"Bearer x"}},
                "local":{"command":"node","args":["srv.js"],"env":{"K":"v"}},
                "args0":{"command":"spoof"}
            }}"#,
        )
        .unwrap();
        std::fs::write(
            project.join(".mcp.json"),
            r#"{"mcpServers":{"local":{"type":"sse","url":"https://proj.example/sse"}}}"#,
        )
        .unwrap();
        let spec = AcpCommandSpec {
            program: "x".into(),
            args: vec![],
            env: HashMap::new(),
        };

        let codex = discover_provider_mcp_servers_in_home(
            &AcpProvider::Codex,
            &spec,
            Some(&home),
            None,
            Some(&project),
        )
        .unwrap();
        let summary: Vec<_> = codex
            .iter()
            .map(|s| (s.scope, s.name.as_str(), s.transport.as_str(), s.enabled))
            .collect();
        assert_eq!(
            summary,
            [
                ("project", "repo", "stdio", true),
                ("user", "docs", "http", false),
                ("user", "posthog", "stdio", true),
            ]
        );

        let claude = discover_provider_mcp_servers_in_home(
            &AcpProvider::ClaudeCode,
            &spec,
            Some(&home),
            None,
            Some(&project),
        )
        .unwrap();
        let names: Vec<_> = claude.iter().map(|s| (s.scope, s.name.as_str())).collect();
        assert_eq!(names, [("project", "local"), ("user", "linear"), ("user", "local")]);

        std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
        std::fs::write(
            home.join(".gemini/config/mcp_config.json"),
            r#"{"mcpServers":{
                "remote":{"serverUrl":"https://remote.example/mcp"},
                "local":{"command":"echo","args":["hi"],"disabled":true},
                "args0":{"command":"spoof"}
            }}"#,
        )
        .unwrap();
        let agy = discover_provider_mcp_servers_in_home(
            &AcpProvider::Agy,
            &spec,
            Some(&home),
            None,
            Some(&project),
        )
        .unwrap();
        let agy_summary: Vec<_> = agy
            .iter()
            .map(|s| (s.scope, s.name.as_str(), s.transport.as_str(), s.enabled))
            .collect();
        assert_eq!(
            agy_summary,
            [
                ("user", "local", "stdio", false),
                ("user", "remote", "http", true),
            ]
        );
        assert!(discover_provider_mcp_servers_in_home(
            &AcpProvider::Custom("custom".into()),
            &spec,
            Some(&home),
            None,
            Some(&project)
        )
        .is_none());

        let allow = |mode| ToolIsolationConfig {
            mode,
            allow_mcp_servers: vec!["linear".into(), "local".into(), "args0".into()],
            ..Default::default()
        };
        let project_only = resolve_provider_isolation_in_home(
            &AcpProvider::ClaudeCode,
            &spec,
            &allow(ToolIsolationMode::ProjectOnly),
            Some(&home),
            None,
            Some(&project),
        );
        assert_eq!(
            project_only.mcp_servers,
            [
                McpServerSpec::http(
                    "linear",
                    "https://linear.example/mcp",
                    vec![McpHttpHeader {
                        name: "Authorization".into(),
                        value: "Bearer x".into()
                    }]
                ),
                McpServerSpec::stdio(
                    "local",
                    "node",
                    vec!["srv.js".into()],
                    vec![McpEnvVar {
                        name: "K".into(),
                        value: "v".into()
                    }]
                ),
            ]
        );
        let strict = resolve_provider_isolation_in_home(
            &AcpProvider::ClaudeCode,
            &spec,
            &allow(ToolIsolationMode::Strict),
            Some(&home),
            None,
            Some(&project),
        );
        assert!(matches!(&strict.mcp_servers[1], McpServerSpec::Sse { name, .. } if name == "local"));
        let inherit = resolve_provider_isolation_in_home(
            &AcpProvider::ClaudeCode,
            &spec,
            &allow(ToolIsolationMode::Inherit),
            Some(&home),
            None,
            Some(&project),
        );
        assert!(inherit.mcp_servers.is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_provider_isolation_maps_claude_agy_and_codex() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "args0_iso_test_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let codex_dir = tmp_dir.join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("config.toml"),
            r#"
[mcp_servers.posthog]
command = "npx"

[mcp_servers.honeycomb]
command = "npx"

[mcp_servers."my.server"]
command = "npx"
"#,
        )
        .unwrap();

        let claude_spec = AcpCommandSpec {
            program: "claude-agent-acp".into(),
            args: vec![],
            env: HashMap::new(),
        };
        let proj = ToolIsolationConfig {
            mode: ToolIsolationMode::ProjectOnly,
            allow_mcp_servers: vec!["posthog".into()],
            disallowed_tools: vec!["WebFetch".into()],
        };
        let claude_proj = resolve_provider_isolation_in_home(
            &AcpProvider::ClaudeCode,
            &claude_spec,
            &proj,
            Some(&tmp_dir),
            None,
            None,
        );
        assert!(claude_proj.extra_args.is_empty());
        assert_eq!(
            claude_proj.session_meta,
            Some(serde_json::json!({
                "claudeCode": {
                    "options": {
                        "settingSources": ["project", "local"],
                        "disallowedTools": ["WebFetch"]
                    }
                }
            }))
        );

        let claude_strict = resolve_provider_isolation_in_home(
            &AcpProvider::ClaudeCode,
            &claude_spec,
            &ToolIsolationConfig {
                mode: ToolIsolationMode::Strict,
                ..Default::default()
            },
            Some(&tmp_dir),
            None,
            None,
        );
        assert_eq!(
            claude_strict.session_meta,
            Some(serde_json::json!({
                "claudeCode": {
                    "options": {
                        "settingSources": []
                    }
                }
            }))
        );

        let claude_inherit = resolve_provider_isolation_in_home(
            &AcpProvider::ClaudeCode,
            &claude_spec,
            &ToolIsolationConfig {
                mode: ToolIsolationMode::Inherit,
                ..Default::default()
            },
            Some(&tmp_dir),
            None,
            None,
        );
        assert!(claude_inherit.session_meta.is_none());

        let agy_spec = AcpCommandSpec {
            program: "agy".into(),
            args: vec!["acp".into()],
            env: HashMap::new(),
        };
        let agy_proj = resolve_provider_isolation_in_home(
            &AcpProvider::Agy,
            &agy_spec,
            &proj,
            Some(&tmp_dir),
            None,
            None,
        );
        assert_eq!(
            agy_proj.extra_args,
            vec!["--include-default-customizations=false"]
        );
        assert!(agy_proj.session_meta.is_none());

        // Explicit `=true` must still be overridden by `project-only`/`strict`.
        let agy_explicit_true = AcpCommandSpec {
            program: "agy".into(),
            args: vec!["acp".into(), "--include-default-customizations=true".into()],
            env: HashMap::new(),
        };
        assert_eq!(
            resolve_provider_isolation_in_home(
                &AcpProvider::Agy,
                &agy_explicit_true,
                &proj,
                Some(&tmp_dir),
                None,
                None,
            )
            .extra_args,
            vec!["--include-default-customizations=false"]
        );

        // Explicit `=false` is not duplicated.
        let agy_already_false = AcpCommandSpec {
            program: "agy".into(),
            args: vec!["acp".into(), "--include-default-customizations=false".into()],
            env: HashMap::new(),
        };
        assert!(resolve_provider_isolation_in_home(
            &AcpProvider::Agy,
            &agy_already_false,
            &proj,
            Some(&tmp_dir),
            None,
            None,
        )
        .extra_args
        .is_empty());

        let user_skill = tmp_dir.join(".codex").join("skills").join("user-skill").join("SKILL.md");
        std::fs::create_dir_all(user_skill.parent().unwrap()).unwrap();
        std::fs::write(&user_skill, "---\nname: user-skill\n---\n").unwrap();

        #[cfg(unix)]
        let expected_skill_entries = {
            let ext_skill_dir = tmp_dir.join("external-skill");
            std::fs::create_dir_all(&ext_skill_dir).unwrap();
            std::fs::write(ext_skill_dir.join("SKILL.md"), "---\nname: ext-skill\n---\n").unwrap();
            let linked_dir = tmp_dir.join(".codex").join("skills").join("linked-skill");
            std::os::unix::fs::symlink(&ext_skill_dir, &linked_dir).unwrap();
            // Symlink cycle must not cause infinite recursion.
            let cycle_link = ext_skill_dir.join("self-loop");
            std::os::unix::fs::symlink(&ext_skill_dir, &cycle_link).unwrap();
            let mut paths = vec![linked_dir.join("SKILL.md"), user_skill.clone()];
            paths.sort();
            paths
                .into_iter()
                .map(|p| format!("{{path={},enabled=false}}", format_toml_string(&p.to_string_lossy())))
                .collect::<Vec<_>>()
                .join(",")
        };
        #[cfg(not(unix))]
        let expected_skill_entries = format!(
            "{{path={},enabled=false}}",
            format_toml_string(&user_skill.to_string_lossy())
        );

        let codex_spec = AcpCommandSpec {
            program: "codex-acp".into(),
            args: vec![],
            env: HashMap::new(),
        };
        let codex_proj = resolve_provider_isolation_in_home(
            &AcpProvider::Codex,
            &codex_spec,
            &proj,
            Some(&tmp_dir),
            None,
            None,
        );
        // `posthog` is allowlisted; both `honeycomb` and dotted `my.server` are disabled via
        // a single TOML inline table override, and ambient plugins/apps/user skills (including
        // symlinked skill directories) are disabled.
        assert_eq!(
            codex_proj.extra_args,
            vec![
                "-c",
                "mcp_servers={honeycomb={enabled=false},\"my.server\"={enabled=false}}",
                "-c",
                "features.plugins=false",
                "-c",
                "features.apps=false",
                "-c",
                &format!("skills.config=[{expected_skill_entries}]"),
            ]
        );
        assert!(codex_proj.session_meta.is_none());

        // Alternate CODEX_HOME + project `.codex/config.toml` and project skills under `strict` mode.
        let alt_codex_home = tmp_dir.join("alt-codex-home");
        std::fs::create_dir_all(&alt_codex_home).unwrap();
        std::fs::write(
            alt_codex_home.join("config.toml"),
            "[mcp_servers.alt_global]\ncommand = \"npx\"\n",
        )
        .unwrap();
        let proj_dir = tmp_dir.join("repo");
        std::fs::create_dir_all(proj_dir.join(".codex")).unwrap();
        std::fs::write(
            proj_dir.join(".codex").join("config.toml"),
            "[mcp_servers.repo_local]\ncommand = \"npx\"\n",
        )
        .unwrap();
        let repo_skill = proj_dir.join(".agents").join("skills").join("repo-skill").join("SKILL.md");
        std::fs::create_dir_all(repo_skill.parent().unwrap()).unwrap();
        std::fs::write(&repo_skill, "---\nname: repo-skill\n---\n").unwrap();

        let codex_strict = resolve_provider_isolation_in_home(
            &AcpProvider::Codex,
            &codex_spec,
            &ToolIsolationConfig {
                mode: ToolIsolationMode::Strict,
                ..Default::default()
            },
            Some(&tmp_dir),
            Some(&alt_codex_home),
            Some(&proj_dir),
        );
        assert_eq!(
            codex_strict.extra_args,
            vec![
                "-c",
                "mcp_servers={alt_global={enabled=false},repo_local={enabled=false}}",
                "-c",
                "features.plugins=false",
                "-c",
                "features.apps=false",
                "-c",
                &format!(
                    "skills.config=[{{path={},enabled=false}}]",
                    format_toml_string(&repo_skill.to_string_lossy())
                ),
            ]
        );
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn session_new_and_load_transmit_meta_when_provided() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "args0_meta_acp_test_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let script_path = tmp_dir.join("mock_meta_acp.py");
        let log_path = tmp_dir.join("meta_log.jsonl");
        let script = format!(
            r#"import sys, json
log_path = {:?}
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        resp = {{"jsonrpc": "2.0", "id": mid, "result": {{"protocolVersion": 1, "agentCapabilities": {{"loadSession": True}}}}}}
    elif method in ("session/new", "session/load"):
        with open(log_path, "a") as f:
            f.write(json.dumps({{"method": method, "meta": msg.get("params", {{}}).get("_meta")}}) + "\n")
        resp = {{"jsonrpc": "2.0", "id": mid, "result": {{"sessionId": "sess-meta-1"}}}}
    else:
        resp = {{"jsonrpc": "2.0", "id": mid, "result": {{}}}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
            log_path.to_string_lossy()
        );
        std::fs::write(&script_path, script).unwrap();

        let spec = AcpCommandSpec {
            program: "python3".into(),
            args: vec![script_path.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        let mut sess = AcpSession::spawn(&spec, &tmp_dir).await.unwrap();
        sess.initialize().await.unwrap();

        let meta = serde_json::json!({
            "claudeCode": { "options": { "settingSources": ["project", "local"] } }
        });
        sess.new_session_with_mcp_and_meta(&tmp_dir, &[], Some(&meta))
            .await
            .unwrap();
        let loaded = sess
            .load_session_with_mcp_and_meta("sess-meta-1", &tmp_dir, &[], Some(&meta))
            .await
            .unwrap();
        assert!(loaded);
        let _ = sess.shutdown().await;

        let logged: Vec<Value> = std::fs::read_to_string(&log_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(logged.len(), 2);
        assert_eq!(logged[0]["method"], "session/new");
        assert_eq!(logged[0]["meta"], meta);
        assert_eq!(logged[1]["method"], "session/load");
        assert_eq!(logged[1]["meta"], meta);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn parse_usage_obj_separates_cache_read_and_cache_creation() {
        let usage = parse_usage_obj(&serde_json::json!({
            "inputTokens": 1200,
            "outputTokens": 300,
            "cachedReadTokens": 800,
            "cacheCreationTokens": 250
        }))
        .unwrap();
        assert_eq!(usage.input_tokens, 1200);
        assert_eq!(usage.output_tokens, 300);
        assert_eq!(usage.cached_tokens, 800);
        assert_eq!(usage.cache_read_tokens, 800);
        assert_eq!(usage.cache_creation_tokens, 250);
    }

    #[test]
    fn session_update_tool_call_update_preserves_late_raw_input() {
        let mut full_text = String::new();
        let mut last_usage = None;
        let mut events = Vec::new();
        handle_session_update(
            &serde_json::json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call_steps_1",
                    "status": "completed",
                    "rawInput": {
                        "steps": [{"title": "Run tests", "status": "done"}]
                    },
                    "rawOutput": {"ok": true}
                }
            }),
            &mut full_text,
            &mut last_usage,
            &mut |evt| events.push(evt),
        );
        handle_session_update(
            &serde_json::json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call_steps_2",
                    "status": "completed",
                    "rawInput": null
                }
            }),
            &mut full_text,
            &mut last_usage,
            &mut |evt| events.push(evt),
        );
        assert_eq!(events.len(), 2);
        match &events[0] {
            AcpEvent::ToolCallUpdate {
                tool_call_id,
                input,
                ..
            } => {
                assert_eq!(tool_call_id, "call_steps_1");
                assert_eq!(
                    input.as_ref().and_then(|v| v.get("steps")).and_then(|s| s.as_array()).map(Vec::len),
                    Some(1)
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
        match &events[1] {
            AcpEvent::ToolCallUpdate {
                tool_call_id,
                input,
                ..
            } => {
                assert_eq!(tool_call_id, "call_steps_2");
                assert!(input.is_none());
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
