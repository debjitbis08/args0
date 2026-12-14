//! Managed app preview services (`[[services]]`).
//!
//! A service is a long-running, declaratively configured process (typically a dev server such
//! as `pnpm dev` or `cargo run -p api`) supervised per worktree on the machine that owns the
//! worktree. Each running instance listens on an OS-assigned loopback port (`${PORT}`) and is
//! reachable from the browser only through the origin-isolated preview proxy
//! (`/preview/{project_id}/{slug}/{service}/...`, see SECURITY.md SEC-7).
//!
//! Everything in this module is plain, serializable data plus validation, so a future outbound
//! `args0 node` can host the supervisor without depending on HTTP/router state.

use crate::checks::normalize_worktree_cwd;
use crate::config::expand_worktree_env;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Default time a service has to pass its health probe after spawning.
pub const DEFAULT_READY_TIMEOUT_SECS: u64 = 60;
/// Upper bound for any configured `ready_timeout_secs`.
pub const MAX_READY_TIMEOUT_SECS: u64 = 15 * 60;
/// Maximum accepted `health_path` length.
pub const MAX_HEALTH_PATH_LEN: usize = 512;
/// Selector meaning "every configured service"; reserved so it can't shadow a real service.
pub const ALL_SERVICES_SELECTOR: &str = "all";
/// Route prefix served by the preview listener (never by the workbench router).
pub const PREVIEW_ROUTE_PREFIX: &str = "/preview";

fn is_false(v: &bool) -> bool {
    !*v
}

/// A declarative long-running service from `.args0/config.toml`:
///
/// ```toml
/// [[services]]
/// name = "web"
/// cmd = "pnpm dev --port $PORT --strictPort"
/// cwd = "web"
/// health_path = "/"
/// ready_timeout_secs = 90
/// [services.env]
/// API_URL = "http://127.0.0.1:${PORT}/api"
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceSpec {
    pub name: String,
    pub cmd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Worktree-relative working directory (defaults to the worktree root).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Extra environment variables; values support `${REPO_ROOT}`, `${DATA_DIR}`,
    /// `${WORKTREE_PATH}`, `${WORKTREE_SLUG}` and `${PORT}` templates.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
    /// HTTP path probed with `GET` for readiness; when absent a TCP connect probe is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_timeout_secs: Option<u64>,
    /// Reserved for opt-in auto start; services never start implicitly by default.
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto_start: bool,
}

impl ServiceSpec {
    pub fn new(name: impl Into<String>, cmd: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            cmd: cmd.into(),
            description: None,
            cwd: None,
            env: HashMap::new(),
            health_path: None,
            ready_timeout_secs: None,
            auto_start: false,
        }
    }

    pub fn effective_ready_timeout_secs(&self) -> u64 {
        self.ready_timeout_secs
            .filter(|t| *t > 0)
            .unwrap_or(DEFAULT_READY_TIMEOUT_SECS)
            .min(MAX_READY_TIMEOUT_SECS)
    }

    /// Returns the normalized worktree-relative cwd (or `None` for the worktree root).
    pub fn safe_cwd(&self) -> Result<Option<String>> {
        normalize_worktree_cwd("service", &self.name, self.cwd.as_deref())
    }

    /// Returns the validated HTTP health path (`None` => TCP probe).
    pub fn safe_health_path(&self) -> Result<Option<String>> {
        let Some(raw) = self
            .health_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        if !raw.starts_with('/') || raw.starts_with("//") {
            bail!(
                "service `{}` health_path `{raw}` must be an absolute path such as `/healthz`",
                self.name
            );
        }
        if raw.len() > MAX_HEALTH_PATH_LEN {
            bail!("service `{}` health_path is too long", self.name);
        }
        if raw
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '#')
        {
            bail!(
                "service `{}` health_path must not contain whitespace, control characters or '#'",
                self.name
            );
        }
        Ok(Some(raw.to_string()))
    }
}

/// Validates a service name: 1-64 chars of `[A-Za-z0-9._-]`, not the reserved `all`, and not
/// `.`/`..` (names are used verbatim as preview URL path segments).
pub fn validate_service_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("service name cannot be empty");
    }
    if trimmed != name {
        bail!("service name `{name}` must not have surrounding whitespace");
    }
    if trimmed.eq_ignore_ascii_case(ALL_SERVICES_SELECTOR) {
        bail!("service name `{trimmed}` is reserved (it selects every service)");
    }
    if trimmed.len() > 64 {
        bail!("service name `{trimmed}` is longer than 64 characters");
    }
    if trimmed.chars().all(|c| c == '.') {
        bail!("service name `{trimmed}` is not allowed");
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("service name `{trimmed}` may only contain letters, digits, '-', '_' and '.'");
    }
    Ok(())
}

/// Validates a full `[[services]]` list (names, uniqueness, commands, cwd, env keys, health).
pub fn validate_services(services: &[ServiceSpec]) -> Result<()> {
    let mut seen = HashSet::new();
    for spec in services {
        validate_service_name(&spec.name)?;
        if !seen.insert(spec.name.to_ascii_lowercase()) {
            bail!("duplicate service name `{}`", spec.name);
        }
        if spec.cmd.trim().is_empty() {
            bail!("service `{}` has an empty `cmd`", spec.name);
        }
        spec.safe_cwd()?;
        spec.safe_health_path()?;
        for key in spec.env.keys() {
            if key.is_empty() || key.contains('=') || key.contains('\0') {
                bail!("service `{}` has an invalid env key `{key}`", spec.name);
            }
        }
    }
    Ok(())
}

/// Expands `[worktree].env`-style templates plus `${PORT}` for a service instance.
pub fn expand_service_env(
    env_map: &HashMap<String, String>,
    repo_root: &Path,
    data_dir: &Path,
    worktree_path: &Path,
    worktree_slug: &str,
    port: u16,
) -> HashMap<String, String> {
    let port_str = port.to_string();
    let with_port: HashMap<String, String> = env_map
        .iter()
        .map(|(k, v)| (k.clone(), v.replace("${PORT}", &port_str)))
        .collect();
    expand_worktree_env(&with_port, repo_root, data_dir, worktree_path, worktree_slug)
}

/// Path of a service on the preview origin: `/preview/{project_id}/{slug}/{service}/`.
pub fn preview_path(project_id: &str, worktree_slug: &str, service: &str) -> String {
    format!("{PREVIEW_ROUTE_PREFIX}/{project_id}/{worktree_slug}/{service}/")
}

/// Lifecycle of a supervised service instance.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum ServiceStatus {
    /// Spawned; waiting for the health probe to pass.
    Starting,
    /// Health probe passed; reachable through the preview proxy.
    Ready,
    /// Exited unexpectedly, failed to spawn, or never became ready in time.
    Failed,
    /// Stopped on request (or by worktree cleanup / daemon shutdown).
    Stopped,
}

impl ServiceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ServiceStatus::Starting => "starting",
            ServiceStatus::Ready => "ready",
            ServiceStatus::Failed => "failed",
            ServiceStatus::Stopped => "stopped",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, ServiceStatus::Starting | ServiceStatus::Ready)
    }
}

/// Serializable status of one service instance in one worktree (API, WS and MCP payloads).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceInstanceView {
    pub project_id: String,
    pub worktree: String,
    pub name: String,
    /// Unique id of this start (changes on every start/restart).
    pub instance_id: String,
    pub status: ServiceStatus,
    pub cmd: String,
    #[serde(default)]
    pub pid: Option<u32>,
    /// Loopback port the service listens on (`${PORT}`); never exposed beyond the hub.
    #[serde(default)]
    pub local_port: Option<u16>,
    /// Origin of the isolated preview listener (`None` when previews are disabled).
    #[serde(default)]
    pub preview_origin: Option<String>,
    pub preview_path: String,
    /// `preview_origin + preview_path`; the only URL clients should open.
    #[serde(default)]
    pub preview_url: Option<String>,
    #[serde(default)]
    pub health: String,
    /// Unix epoch milliseconds.
    pub started_at: i64,
    #[serde(default)]
    pub ready_at: Option<i64>,
    #[serde(default)]
    pub stopped_at: Option<i64>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub error: Option<String>,
    /// `user` or `@Role` that started the instance.
    #[serde(default)]
    pub triggered_by: String,
}

/// A configured service plus its current instance (if any) in a worktree.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceView {
    pub spec: ServiceSpec,
    #[serde(default)]
    pub instance: Option<ServiceInstanceView>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeServicesView {
    pub project_id: String,
    pub worktree: String,
    pub preview_enabled: bool,
    #[serde(default)]
    pub preview_origin: Option<String>,
    pub services: Vec<ServiceView>,
}

/// A slice of a service's bounded log ring buffer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceLogChunk {
    pub project_id: String,
    pub worktree: String,
    pub name: String,
    #[serde(default)]
    pub instance_id: Option<String>,
    /// Sequence number of the first returned line.
    pub first_seq: u64,
    /// Sequence number the next unseen line will get (pass as `since` to resume).
    pub next_seq: u64,
    /// True when older lines were evicted from the ring buffer or skipped by `limit`.
    pub truncated: bool,
    pub lines: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_spec_toml_roundtrip_and_defaults() {
        let raw = r#"
            name = "web"
            cmd = "pnpm dev --port $PORT"
            cwd = "./web"
            health_path = "/healthz"
            [env]
            API = "http://127.0.0.1:${PORT}/api"
        "#;
        let spec: ServiceSpec = toml::from_str(raw).unwrap();
        assert!(!spec.auto_start);
        assert_eq!(spec.effective_ready_timeout_secs(), DEFAULT_READY_TIMEOUT_SECS);
        assert_eq!(spec.safe_cwd().unwrap().as_deref(), Some("web"));
        assert_eq!(spec.safe_health_path().unwrap().as_deref(), Some("/healthz"));
        let back: ServiceSpec = toml::from_str(&toml::to_string(&spec).unwrap()).unwrap();
        assert_eq!(back, spec);
        assert!(!toml::to_string(&spec).unwrap().contains("auto_start"));

        let mut slow = ServiceSpec::new("x", "true");
        slow.ready_timeout_secs = Some(u64::MAX);
        assert_eq!(slow.effective_ready_timeout_secs(), MAX_READY_TIMEOUT_SECS);
        slow.ready_timeout_secs = Some(0);
        assert_eq!(slow.effective_ready_timeout_secs(), DEFAULT_READY_TIMEOUT_SECS);
    }

    #[test]
    fn validates_names_duplicates_cwd_and_health() {
        assert!(validate_services(&[ServiceSpec::new("web", "pnpm dev")]).is_ok());
        for bad in ["", "all", "ALL", "a b", "a/b", "..", ".", " web", "x?y"] {
            assert!(
                validate_services(&[ServiceSpec::new(bad, "x")]).is_err(),
                "`{bad}` should be rejected"
            );
        }
        assert!(validate_service_name("api.v2_x-1").is_ok());
        assert!(validate_services(&[ServiceSpec::new("ok", "  ")]).is_err());
        assert!(validate_services(&[
            ServiceSpec::new("Web", "x"),
            ServiceSpec::new("web", "y")
        ])
        .is_err());

        let mut s = ServiceSpec::new("svc", "x");
        for bad_cwd in ["../outside", "/abs", ".git/hooks", "web/../../x"] {
            s.cwd = Some(bad_cwd.into());
            assert!(validate_services(&[s.clone()]).is_err(), "cwd {bad_cwd}");
        }
        s.cwd = Some("web/app".into());
        assert!(validate_services(&[s.clone()]).is_ok());

        for bad_health in ["healthz", "//evil.example/x", "/a b", "/x#frag"] {
            s.health_path = Some(bad_health.into());
            assert!(validate_services(&[s.clone()]).is_err(), "health {bad_health}");
        }
        s.health_path = Some("/api/health?full=1".into());
        assert!(validate_services(&[s.clone()]).is_ok());

        s.env.insert("A=B".into(), "x".into());
        assert!(validate_services(&[s]).is_err());
    }

    #[test]
    fn expands_port_and_worktree_templates() {
        let mut env = HashMap::new();
        env.insert("URL".into(), "http://127.0.0.1:${PORT}/${WORKTREE_SLUG}".into());
        env.insert("CACHE".into(), "${DATA_DIR}/cache".into());
        let out = expand_service_env(
            &env,
            Path::new("/repo"),
            Path::new("/data"),
            Path::new("/data/worktrees/thread-a"),
            "thread-a",
            41234,
        );
        assert_eq!(out["URL"], "http://127.0.0.1:41234/thread-a");
        assert_eq!(out["CACHE"], "/data/cache");
    }

    #[test]
    fn preview_path_and_status_strings() {
        assert_eq!(
            preview_path("args0-0123456789ab", "thread-m8", "web"),
            "/preview/args0-0123456789ab/thread-m8/web/"
        );
        for s in [
            ServiceStatus::Starting,
            ServiceStatus::Ready,
            ServiceStatus::Failed,
            ServiceStatus::Stopped,
        ] {
            assert_eq!(
                serde_json::to_value(s).unwrap(),
                serde_json::Value::String(s.as_str().into())
            );
        }
        assert!(ServiceStatus::Ready.is_active());
        assert!(!ServiceStatus::Failed.is_active());
    }
}
