//! Managed app preview services (`[[services]]`) supervised per worktree.
//!
//! Each `AppState` owns one [`ServiceManager`] (no process-global statics) so a future
//! multi-project daemon can load/unload projects independently, and so the manager can later be
//! hosted on an outbound `args0 node`: its views are plain serializable structs from
//! `args0_core::services`, and it only needs `AppState` for config, broadcasts and paths.
//!
//! Safety invariants (mirroring `CheckManager`):
//! * services listen on OS-assigned loopback ports (`127.0.0.1:0` -> `${PORT}`) and are only
//!   reachable from browsers through the origin-isolated preview proxy (SEC-7);
//! * the working directory is canonicalized and must stay inside the worktree (SEC-5);
//! * each service runs in its own process group so stop / worktree cleanup / daemon shutdown
//!   reaps the whole tree (dev servers love to fork watchers);
//! * output is ANSI-stripped into a bounded ring buffer with per-line and pending caps;
//! * services never start on closing/removed or ephemeral scratch snapshot worktrees (`is_scratch_slug`).

use crate::state::AppState;
use anyhow::{bail, Result};
use args0_core::checks::LineAssembler;
use args0_core::services::{
    expand_service_env, preview_path, ServiceInstanceView, ServiceLogChunk, ServiceSpec,
    ServiceStatus, ServiceView, WorktreeServicesView,
};
use args0_server::preview::PreviewTargetResolver;
use chrono::Utc;
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::watch;
use uuid::Uuid;

/// Lines retained per instance in the log ring buffer.
pub const LOG_MAX_LINES: usize = 5_000;
/// Bytes retained per instance in the log ring buffer.
pub const LOG_MAX_BYTES: usize = 512 * 1024;
/// Upper bound on lines returned by one log request.
pub const MAX_LOG_REQUEST_LINES: usize = 2_000;
/// Interval between batched `service_log` WebSocket broadcasts.
const LOG_FLUSH_INTERVAL: Duration = Duration::from_millis(200);
/// Maximum lines broadcast per flush (everything is still kept in the ring buffer).
const MAX_LINES_PER_FLUSH: usize = 400;
/// Lines buffered for streaming between flushes; older lines are dropped beyond this.
const MAX_PENDING_LINES: usize = 2_000;
/// Read chunk size for service output pipes.
const READ_CHUNK_BYTES: usize = 8 * 1024;
/// Interval between readiness probes while `Starting`.
const PROBE_INTERVAL: Duration = Duration::from_millis(250);
/// Per-probe connect/response timeout.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Grace period between SIGTERM and SIGKILL when stopping.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// Grace period for output readers to drain after the process group is gone.
const READER_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
/// Upper bound on how long stop / cleanup / shutdown waits for a supervisor to finish.
const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(20);
/// Environment variables never inherited by services (workbench credentials, SEC-3). The
/// variable named by `--auth-token-env` and any variable holding the API token are added at
/// spawn time (see [`scrub_inherited_credentials`]).
const SCRUBBED_ENV: &[&str] = &["ARGS0_API_TOKEN", "ARGS0_MCP_TOKEN"];
/// Upper bound for a process group to disappear after SIGKILL.
const GROUP_EXIT_TIMEOUT: Duration = Duration::from_secs(5);

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// Bounded, sequence-numbered ring buffer of ANSI-stripped output lines.
#[derive(Debug, Default)]
pub struct ServiceLog {
    lines: VecDeque<String>,
    bytes: usize,
    /// Sequence number of `lines[0]`.
    first_seq: u64,
}

impl ServiceLog {
    fn next_seq(&self) -> u64 {
        self.first_seq + self.lines.len() as u64
    }

    pub fn push(&mut self, line: String) {
        self.bytes += line.len() + 1;
        self.lines.push_back(line);
        while (self.lines.len() > LOG_MAX_LINES || self.bytes > LOG_MAX_BYTES) && self.lines.len() > 1
        {
            if let Some(old) = self.lines.pop_front() {
                self.bytes -= old.len() + 1;
                self.first_seq += 1;
            }
        }
    }

    /// Lines with sequence `>= since` (or the latest `limit` lines when `since` is `None`),
    /// clipped to the most recent `limit`. Returns `(first_seq, next_seq, truncated, lines)`.
    pub fn chunk(&self, since: Option<u64>, limit: usize) -> (u64, u64, bool, Vec<String>) {
        let limit = limit.clamp(1, MAX_LOG_REQUEST_LINES);
        let next = self.next_seq();
        let (start, mut truncated) = match since {
            Some(s) if s >= next => return (next, next, false, Vec::new()),
            Some(s) if s < self.first_seq => (self.first_seq, true),
            Some(s) => (s, false),
            None => (self.first_seq, self.first_seq > 0),
        };
        let mut start = start;
        if next - start > limit as u64 {
            start = next - limit as u64;
            truncated = true;
        }
        let skip = (start - self.first_seq) as usize;
        let lines = self.lines.iter().skip(skip).cloned().collect();
        (start, next, truncated, lines)
    }
}

/// Lines waiting to be streamed, bounded at ingestion (oldest dropped first).
#[derive(Default)]
struct PendingLines {
    lines: VecDeque<String>,
    skipped: usize,
}

impl PendingLines {
    fn push(&mut self, line: String) {
        if self.lines.len() >= MAX_PENDING_LINES {
            self.lines.pop_front();
            self.skipped += 1;
        }
        self.lines.push_back(line);
    }

    fn take(&mut self, max: usize) -> Vec<String> {
        let mut skipped = std::mem::take(&mut self.skipped);
        let mut lines: Vec<String> = std::mem::take(&mut self.lines).into();
        if lines.len() > max {
            let extra = lines.len() - max;
            lines.drain(..extra);
            skipped += extra;
        }
        if skipped > 0 {
            lines.insert(0, format!("… [{skipped} lines not streamed; see full log] …"));
        }
        lines
    }
}

struct ServiceInstance {
    view: Mutex<ServiceInstanceView>,
    log: Mutex<ServiceLog>,
    stop_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<bool>,
    /// Set once the supervisor verified that no process of the instance's group survives
    /// (or nothing was ever spawned). Cleanup must not treat a worktree as free otherwise.
    reaped: AtomicBool,
}

impl ServiceInstance {
    fn snapshot(&self) -> ServiceInstanceView {
        self.view.lock().unwrap().clone()
    }

    fn is_active(&self) -> bool {
        self.view.lock().unwrap().status.is_active()
    }

    /// Waits for the supervisor to finish and confirms the process group was reaped.
    async fn wait_stopped(&self, timeout: Duration) -> std::result::Result<(), String> {
        let name = self.snapshot().name;
        if !self.wait_done(timeout).await {
            return Err(format!(
                "service `{name}` did not stop within {}s",
                timeout.as_secs()
            ));
        }
        if !self.reaped.load(Ordering::SeqCst) {
            return Err(format!(
                "service `{name}` process group could not be verified as terminated"
            ));
        }
        Ok(())
    }

    async fn wait_done(&self, timeout: Duration) -> bool {
        let mut rx = self.done_rx.clone();
        tokio::time::timeout(timeout, async {
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .is_ok()
    }
}

type InstanceKey = (String, String);

/// Node-local supervisor for `[[services]]` instances of one project.
pub struct ServiceManager {
    project_id: String,
    preview_origin: RwLock<Option<String>>,
    instances: Mutex<HashMap<InstanceKey, Arc<ServiceInstance>>>,
    /// Extra environment variable names never inherited by services (e.g. `--auth-token-env`).
    credential_env: RwLock<Vec<String>>,
    /// Worktrees being removed (refcounted); starts are refused while a guard is alive.
    closing: Mutex<HashMap<String, usize>>,
    shutting_down: AtomicBool,
}

impl ServiceManager {
    pub fn new(project_id: impl Into<String>) -> Self {
        Self {
            project_id: project_id.into(),
            preview_origin: RwLock::new(None),
            instances: Mutex::new(HashMap::new()),
            credential_env: RwLock::new(Vec::new()),
            closing: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
        }
    }

    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    /// Sets the externally reachable preview origin (`None` disables previews).
    pub fn set_preview_origin(&self, origin: Option<String>) {
        *self.preview_origin.write().unwrap() =
            origin.map(|o| o.trim().trim_end_matches('/').to_string());
    }

    pub fn preview_origin(&self) -> Option<String> {
        self.preview_origin.read().unwrap().clone()
    }

    /// Registers additional credential-bearing environment variable names (e.g. the
    /// `--auth-token-env` variable) that supervised processes must never inherit.
    pub fn add_credential_env_names<I: IntoIterator<Item = String>>(&self, names: I) {
        let mut list = self.credential_env.write().unwrap();
        for n in names {
            let n = n.trim().to_string();
            if !n.is_empty() && !list.contains(&n) {
                list.push(n);
            }
        }
    }

    fn fill_preview(&self, view: &mut ServiceInstanceView) {
        view.project_id = self.project_id.clone();
        view.preview_path = preview_path(&self.project_id, &view.worktree, &view.name);
        view.preview_origin = self.preview_origin();
        view.preview_url = view
            .preview_origin
            .as_ref()
            .map(|o| format!("{o}{}", view.preview_path));
    }

    fn get(&self, worktree: &str, name: &str) -> Option<Arc<ServiceInstance>> {
        self.instances
            .lock()
            .unwrap()
            .get(&(worktree.to_string(), name.to_string()))
            .cloned()
    }

    pub fn instance_view(&self, worktree: &str, name: &str) -> Option<ServiceInstanceView> {
        self.get(worktree, name).map(|i| i.snapshot())
    }

    /// Current instances (optionally for one worktree), oldest first.
    pub fn instances(&self, worktree: Option<&str>, active_only: bool) -> Vec<ServiceInstanceView> {
        let map = self.instances.lock().unwrap();
        let mut out: Vec<ServiceInstanceView> = map
            .iter()
            .filter(|((wt, _), _)| worktree.is_none_or(|w| w == wt))
            .map(|(_, i)| i.snapshot())
            .filter(|v| !active_only || v.status.is_active())
            .collect();
        out.sort_by_key(|v| v.started_at);
        out
    }

    /// Loopback address of an active instance.
    pub fn target(&self, worktree: &str, name: &str) -> Option<SocketAddr> {
        let inst = self.get(worktree, name)?;
        let view = inst.view.lock().unwrap();
        if !view.status.is_active() {
            return None;
        }
        view.local_port
            .map(|p| SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, p)))
    }

    pub fn logs(
        &self,
        worktree: &str,
        name: &str,
        since: Option<u64>,
        limit: usize,
    ) -> Option<ServiceLogChunk> {
        let inst = self.get(worktree, name)?;
        let view = inst.snapshot();
        let (first_seq, next_seq, truncated, lines) = inst.log.lock().unwrap().chunk(since, limit);
        Some(ServiceLogChunk {
            project_id: self.project_id.clone(),
            worktree: view.worktree,
            name: view.name,
            instance_id: Some(view.instance_id),
            first_seq,
            next_seq,
            truncated,
            lines,
        })
    }

    fn is_closing(&self, worktree: &str) -> bool {
        self.closing.lock().unwrap().contains_key(worktree)
    }

    /// Stops every instance and waits for their process groups to exit. Further starts are
    /// refused. Used for per-project unload and daemon shutdown.
    pub async fn shutdown_all(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let all: Vec<Arc<ServiceInstance>> =
            self.instances.lock().unwrap().values().cloned().collect();
        for inst in &all {
            inst.stop_tx.send_replace(true);
        }
        for inst in &all {
            if let Err(err) = inst.wait_stopped(STOP_WAIT_TIMEOUT).await {
                let v = inst.snapshot();
                tracing::warn!(worktree = %v.worktree, service = %v.name, error = %err, "service cleanup incomplete during shutdown");
            }
        }
    }
}

impl PreviewTargetResolver for ServiceManager {
    fn resolve(&self, project_id: &str, slug: &str, service: &str) -> Option<SocketAddr> {
        if project_id != self.project_id {
            return None;
        }
        self.target(slug, service)
    }
}

fn broadcast_instance(state: &AppState, view: &ServiceInstanceView) {
    state.broadcast_json(&json!({
        "type": "service_updated",
        "project_id": view.project_id,
        "instance": view,
    }));
}

/// True when `path` is still a git checkout (a worktree's `.git` file or a repo's `.git` dir).
fn worktree_checkout_exists(path: &Path) -> bool {
    path.is_dir() && path.join(".git").exists()
}

/// True for ephemeral cold-review snapshots that must never host services.
pub fn is_scratch_worktree(slug: &str) -> bool {
    args0_acp::worktree::is_scratch_slug(slug)
}

/// Resolves the service's working directory and verifies — after following symlinks — that
/// it is a directory inside the worktree (SEC-5).
fn resolve_service_cwd(worktree_path: &Path, spec: &ServiceSpec) -> Result<PathBuf> {
    let root = worktree_path.canonicalize().map_err(|e| {
        anyhow::anyhow!("failed resolving worktree {}: {e}", worktree_path.display())
    })?;
    let Some(rel) = spec.safe_cwd()? else {
        return Ok(root);
    };
    let canon = root.join(&rel).canonicalize().map_err(|_| {
        anyhow::anyhow!("service working directory `{rel}` does not exist in the worktree")
    })?;
    if !canon.starts_with(&root) {
        bail!(
            "service working directory `{rel}` resolves outside the worktree ({})",
            canon.display()
        );
    }
    if !canon.is_dir() {
        bail!("service working directory `{rel}` is not a directory");
    }
    Ok(canon)
}

/// Reserves an OS-assigned ephemeral loopback port.
fn allocate_loopback_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    Ok(listener.local_addr()?.port())
}

fn service_env(
    state: &AppState,
    spec: &ServiceSpec,
    worktree: &str,
    worktree_path: &Path,
    port: u16,
    preview_path: &str,
    preview_url: Option<&str>,
) -> HashMap<String, String> {
    let cfg = state.config_snapshot();
    let mut env = expand_service_env(
        &cfg.worktree.env,
        &state.project_root,
        &state.data_dir,
        worktree_path,
        worktree,
        port,
    );
    env.extend(expand_service_env(
        &spec.env,
        &state.project_root,
        &state.data_dir,
        worktree_path,
        worktree,
        port,
    ));
    env.insert("PORT".into(), port.to_string());
    env.insert("HOST".into(), "127.0.0.1".into());
    env.insert("BROWSER".into(), "none".into());
    env.insert("ARGS0_SERVICE".into(), spec.name.clone());
    env.insert("ARGS0_WORKTREE".into(), worktree.to_string());
    env.insert(
        "ARGS0_WORKTREE_PATH".into(),
        worktree_path.to_string_lossy().into_owned(),
    );
    env.insert("ARGS0_PROJECT_ID".into(), state.services.project_id().to_string());
    env.insert("ARGS0_PREVIEW_PATH".into(), preview_path.to_string());
    if let Some(url) = preview_url {
        env.insert("ARGS0_PREVIEW_URL".into(), url.to_string());
    }
    env
}

/// Removes workbench credentials from the environment a child would inherit from the daemon:
/// fixed names, names registered via [`ServiceManager::add_credential_env_names`] (the
/// `--auth-token-env` variable), and any inherited variable whose value is the API token.
/// Variables explicitly configured in `explicit` are left to the caller's `envs()`.
pub fn scrub_inherited_credentials(
    cmd: &mut Command,
    state: &AppState,
    explicit: &HashMap<String, String>,
) {
    let token = state.api_token().trim();
    let mut names: Vec<String> = SCRUBBED_ENV.iter().map(|s| s.to_string()).collect();
    names.extend(state.services.credential_env.read().unwrap().iter().cloned());
    if !token.is_empty() {
        for (k, v) in std::env::vars_os() {
            if v.to_str().is_some_and(|v| v.trim() == token) {
                names.push(k.to_string_lossy().into_owned());
            }
        }
    }
    for name in names {
        let explicit_value = explicit.get(&name);
        // An explicitly configured value is kept unless it is itself the API token.
        if explicit_value.is_none_or(|v| !token.is_empty() && v.trim() == token) {
            cmd.env_remove(&name);
        }
    }
}

/// Checks that `spec` is still the configured definition of its service (so a stale spec
/// captured before an awaited stop or a concurrent config update can't be started).
fn ensure_current_spec(state: &AppState, spec: &ServiceSpec) -> Result<()> {
    let cfg = state.config_snapshot();
    match cfg.find_service(&spec.name) {
        Some(current) if current == spec => Ok(()),
        Some(_) => bail!(
            "service `{}` definition changed while starting; retry with the current configuration",
            spec.name
        ),
        None => bail!("service `{}` is no longer configured", spec.name),
    }
}

/// Starts `spec` in `worktree`. Idempotent: an already starting/ready instance is returned
/// unchanged. Fails for scratch, closing or removed worktrees and during shutdown.
pub fn start_service(
    state: &AppState,
    worktree: &str,
    worktree_path: PathBuf,
    spec: &ServiceSpec,
    triggered_by: &str,
) -> Result<ServiceInstanceView> {
    let worktree = worktree.trim();
    if worktree.is_empty() {
        bail!("worktree cannot be empty");
    }
    if is_scratch_worktree(worktree) {
        bail!("services cannot run in ephemeral scratch worktree `{worktree}`");
    }
    let mgr = &state.services;
    let key = (worktree.to_string(), spec.name.clone());
    let cwd = resolve_service_cwd(&worktree_path, spec)?;
    let health = match spec.safe_health_path()? {
        Some(p) => format!("http {p}"),
        None => "tcp".to_string(),
    };

    let (inst, view, stop_rx, done_tx, port) = {
        // Registry lock held across the closing check + insert: `forget_worktree` marks the
        // worktree closing *before* collecting instances, so an instance registered here is
        // either refused or seen (and stopped) by an in-flight cleanup.
        let mut map = mgr.instances.lock().unwrap();
        if mgr.shutting_down.load(Ordering::SeqCst) {
            bail!("args0 is shutting down; services cannot be started");
        }
        if mgr.is_closing(worktree) {
            bail!("worktree `{worktree}` is being removed; services cannot be started");
        }
        if !worktree_checkout_exists(&worktree_path) {
            bail!("worktree `{worktree}` no longer exists; services cannot be started");
        }
        // Revalidated under the registry lock: a config update publishes first and then
        // stops unconfigured instances under this lock, so either this check sees the new
        // config or the registered instance is seen (and stopped) by that sweep.
        ensure_current_spec(state, spec)?;
        if let Some(existing) = map.get(&key) {
            let stopping = *existing.stop_tx.borrow();
            let done = *existing.done_rx.borrow();
            if existing.is_active() && !stopping {
                return Ok(existing.snapshot());
            }
            if !done {
                bail!("service `{}` is still stopping; try again shortly", spec.name);
            }
            if !existing.reaped.load(Ordering::SeqCst) {
                bail!(
                    "service `{}` previous process group could not be verified as terminated; refusing replacement start",
                    spec.name
                );
            }
        }
        let port = allocate_loopback_port()?;
        let mut view = ServiceInstanceView {
            project_id: String::new(),
            worktree: worktree.to_string(),
            name: spec.name.clone(),
            instance_id: Uuid::new_v4().simple().to_string(),
            status: ServiceStatus::Starting,
            cmd: spec.cmd.clone(),
            pid: None,
            local_port: Some(port),
            preview_origin: None,
            preview_path: String::new(),
            preview_url: None,
            health: health.clone(),
            started_at: now_ms(),
            ready_at: None,
            stopped_at: None,
            exit_code: None,
            error: None,
            triggered_by: triggered_by.to_string(),
        };
        mgr.fill_preview(&mut view);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);
        let inst = Arc::new(ServiceInstance {
            view: Mutex::new(view.clone()),
            log: Mutex::new(ServiceLog::default()),
            stop_tx,
            done_rx,
            reaped: AtomicBool::new(false),
        });
        map.insert(key, Arc::clone(&inst));
        (inst, view, stop_rx, done_tx, port)
    };

    broadcast_instance(state, &view);
    let env = service_env(
        state,
        spec,
        worktree,
        &worktree_path,
        port,
        &view.preview_path,
        view.preview_url.as_deref(),
    );
    let st = state.clone();
    let spec = spec.clone();
    tokio::spawn(async move {
        supervise(&st, &inst, &spec, cwd, env, port, stop_rx).await;
        let _ = done_tx.send(true);
    });
    Ok(view)
}

/// Stops an instance and waits (bounded) for its process group to exit.
pub async fn stop_service(
    state: &AppState,
    worktree: &str,
    name: &str,
) -> Option<ServiceInstanceView> {
    let inst = state.services.get(worktree, name)?;
    inst.stop_tx.send_replace(true);
    if let Err(err) = inst.wait_stopped(STOP_WAIT_TIMEOUT).await {
        tracing::warn!(worktree, service = name, error = %err, "service stop incomplete");
    }
    Some(inst.snapshot())
}

/// Stops (if running) and starts a fresh instance on a new port. The definition is resolved
/// from the *current* config after the stop completes, so a service removed or redefined
/// meanwhile is never resurrected from a stale spec.
pub async fn restart_service(
    state: &AppState,
    worktree: &str,
    worktree_path: PathBuf,
    name: &str,
    triggered_by: &str,
) -> Result<ServiceInstanceView> {
    let canonical = state
        .config_snapshot()
        .find_service(name)
        .map(|s| s.name.clone())
        .unwrap_or_else(|| name.to_string());
    if let Some(existing) = state.services.get(worktree, &canonical) {
        existing.stop_tx.send_replace(true);
        if let Err(err) = existing.wait_stopped(STOP_WAIT_TIMEOUT).await {
            tracing::warn!(
                worktree,
                service = %canonical,
                error = %err,
                "service restart aborted: previous instance not verified terminated"
            );
            bail!("cannot restart service `{canonical}`: {err}");
        }
    }
    let Some(spec) = state.config_snapshot().find_service(&canonical).cloned() else {
        bail!("service `{canonical}` is no longer configured");
    };
    start_service(state, worktree, worktree_path, &spec, triggered_by)
}

/// Configured services joined with their current instances in `worktree`.
pub fn worktree_services_view(state: &AppState, worktree: &str) -> WorktreeServicesView {
    let cfg = state.config_snapshot();
    let mgr = &state.services;
    let preview_origin = mgr.preview_origin();
    WorktreeServicesView {
        project_id: mgr.project_id().to_string(),
        worktree: worktree.to_string(),
        preview_enabled: preview_origin.is_some(),
        preview_origin,
        services: cfg
            .services
            .iter()
            .map(|spec| ServiceView {
                spec: spec.clone(),
                instance: mgr.instance_view(worktree, &spec.name),
            })
            .collect(),
    }
}

/// Stops instances whose service is no longer configured (after a config update).
pub fn stop_unconfigured(state: &AppState) {
    let cfg = state.config_snapshot();
    let orphans: Vec<ServiceInstanceView> = state
        .services
        .instances(None, true)
        .into_iter()
        .filter(|v| cfg.find_service(&v.name).is_none_or(|s| s.name != v.name))
        .collect();
    for v in orphans {
        let st = state.clone();
        tokio::spawn(async move {
            stop_service(&st, &v.worktree, &v.name).await;
        });
    }
}

/// Keeps a worktree closed to new service starts until dropped.
#[must_use = "hold the guard until the worktree directory has been removed"]
pub struct ServicesClosingGuard {
    manager: Arc<ServiceManager>,
    worktree: String,
}

impl Drop for ServicesClosingGuard {
    fn drop(&mut self) {
        let mut closing = self.manager.closing.lock().unwrap();
        if let Some(n) = closing.get_mut(&self.worktree) {
            *n -= 1;
            if *n == 0 {
                closing.remove(&self.worktree);
            }
        }
    }
}

/// Refuses new starts for `worktree`, stops its services, and waits (bounded) until every
/// instance's process group is verified gone. Returns the closing guard plus an error when
/// any instance could not be stopped or reaped, in which case callers must not remove the
/// worktree directory.
pub async fn forget_worktree(
    state: &AppState,
    worktree: &str,
) -> (ServicesClosingGuard, std::result::Result<(), String>) {
    let worktree = worktree.trim().to_string();
    *state
        .services
        .closing
        .lock()
        .unwrap()
        .entry(worktree.clone())
        .or_insert(0) += 1;
    let guard = ServicesClosingGuard {
        manager: Arc::clone(&state.services),
        worktree: worktree.clone(),
    };
    let insts: Vec<Arc<ServiceInstance>> = {
        let map = state.services.instances.lock().unwrap();
        map.iter()
            .filter(|((wt, _), _)| *wt == worktree)
            .map(|(_, i)| Arc::clone(i))
            .collect()
    };
    for inst in &insts {
        inst.stop_tx.send_replace(true);
    }
    let mut errors = Vec::new();
    for inst in &insts {
        if let Err(err) = inst.wait_stopped(STOP_WAIT_TIMEOUT).await {
            tracing::warn!(worktree = %worktree, error = %err, "service cleanup incomplete");
            errors.push(err);
        }
    }
    // Forget cleanly stopped instances; keep anything still active, finishing, or unreaped visible.
    state
        .services
        .instances
        .lock()
        .unwrap()
        .retain(|(wt, _), i| {
            *wt != worktree
                || i.is_active()
                || !*i.done_rx.borrow()
                || !i.reaped.load(Ordering::SeqCst)
        });
    let result = if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    };
    (guard, result)
}

/// Guards returned by [`close_worktree`]; hold until the worktree directory is removed.
#[must_use = "hold the guard until the worktree directory has been removed"]
pub struct WorktreeClosing {
    _services: ServicesClosingGuard,
    _checks: crate::checks::WorktreeClosingGuard,
    services_result: std::result::Result<(), String>,
}

impl WorktreeClosing {
    /// `Err` when a service of the worktree could not be verifiably stopped; the worktree
    /// directory must then not be removed.
    pub fn services_stopped(&self) -> std::result::Result<(), &str> {
        self.services_result.as_ref().map(|_| ()).map_err(String::as_str)
    }

    /// Like [`Self::services_stopped`], logging and returning `false` on failure.
    pub fn ready_for_removal(&self, worktree: &str) -> bool {
        match self.services_stopped() {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(worktree, error = err, "not removing worktree: services still running");
                false
            }
        }
    }
}

/// Closes a worktree to all runtime activity before removal: stops its services (so no dev
/// server keeps files open or ports bound) and cancels/forgets its checks.
pub async fn close_worktree(state: &AppState, worktree: &str) -> WorktreeClosing {
    let (services, services_result) = forget_worktree(state, worktree).await;
    let checks = crate::checks::forget_worktree(state, worktree).await;
    WorktreeClosing {
        _services: services,
        _checks: checks,
        services_result,
    }
}

fn spawn_reader<R>(
    mut reader: R,
    inst: Arc<ServiceInstance>,
    pending: Arc<Mutex<PendingLines>>,
) -> tokio::task::JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buf = vec![0u8; READ_CHUNK_BYTES];
        let mut asm = LineAssembler::default();
        let emit = |line: String| {
            inst.log.lock().unwrap().push(line.clone());
            pending.lock().unwrap().push(line);
        };
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    for line in asm.push(&buf[..n]) {
                        emit(line);
                    }
                }
            }
        }
        if let Some(line) = asm.finish() {
            emit(line);
        }
    })
}

fn flush_pending(state: &AppState, inst: &ServiceInstance, pending: &Mutex<PendingLines>) {
    let lines = pending.lock().unwrap().take(MAX_LINES_PER_FLUSH);
    if lines.is_empty() {
        return;
    }
    let view = inst.snapshot();
    let next_seq = inst.log.lock().unwrap().next_seq();
    state.broadcast_json(&json!({
        "type": "service_log",
        "project_id": view.project_id,
        "worktree": view.worktree,
        "name": view.name,
        "instance_id": view.instance_id,
        "next_seq": next_seq,
        "lines": lines,
    }));
}

/// Sends `sig` to process group `pgid`. `Ok(true)` = delivered, `Ok(false)` = no such group.
#[cfg(unix)]
fn signal_group(pgid: u32, sig: libc::c_int) -> std::io::Result<bool> {
    let Ok(pgid) = libc::pid_t::try_from(pgid) else {
        return Err(std::io::Error::other("invalid process group id"));
    };
    if pgid <= 1 {
        return Err(std::io::Error::other("refusing to signal process group <= 1"));
    }
    // SAFETY: killpg has no memory-safety preconditions; pgid > 1 is a group we created.
    if unsafe { libc::killpg(pgid, sig) } == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(err)
    }
}

/// Polls until no process of group `pgid` exists (true) or `timeout` elapses (false).
#[cfg(unix)]
pub(crate) async fn wait_group_gone(pgid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if matches!(signal_group(pgid, 0), Ok(false)) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// SIGKILLs the whole group and verifies it is gone.
#[cfg(unix)]
async fn reap_group(pgid: u32) -> std::result::Result<(), String> {
    signal_group(pgid, libc::SIGKILL)
        .map_err(|e| format!("failed to signal process group {pgid}: {e}"))?;
    if wait_group_gone(pgid, GROUP_EXIT_TIMEOUT).await {
        Ok(())
    } else {
        Err(format!(
            "process group {pgid} still has live processes {}s after SIGKILL",
            GROUP_EXIT_TIMEOUT.as_secs()
        ))
    }
}

/// Probes readiness: HTTP `GET health_path` (any status < 400) or a TCP connect.
async fn probe_ready(port: u16, health_path: Option<&str>) -> bool {
    let attempt = async {
        let mut stream = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .ok()?;
        let Some(path) = health_path else {
            return Some(true);
        };
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: args0-health\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.ok()?;
        let mut buf = [0u8; 64];
        let mut got = 0;
        while got < 12 {
            let n = stream.read(&mut buf[got..]).await.ok()?;
            if n == 0 {
                break;
            }
            got += n;
        }
        let head = String::from_utf8_lossy(&buf[..got]);
        let code: u16 = head.split_whitespace().nth(1)?.parse().ok()?;
        Some(head.starts_with("HTTP/") && (200..400).contains(&code))
    };
    matches!(tokio::time::timeout(PROBE_TIMEOUT, attempt).await, Ok(Some(true)))
}

fn update_view(state: &AppState, inst: &ServiceInstance, f: impl FnOnce(&mut ServiceInstanceView)) {
    let view = {
        let mut v = inst.view.lock().unwrap();
        f(&mut v);
        v.clone()
    };
    broadcast_instance(state, &view);
}

async fn supervise(
    state: &AppState,
    inst: &Arc<ServiceInstance>,
    spec: &ServiceSpec,
    cwd: PathBuf,
    env: HashMap<String, String>,
    port: u16,
    mut stop_rx: watch::Receiver<bool>,
) {
    let fail = |msg: String| {
        update_view(state, inst, |v| {
            v.status = ServiceStatus::Failed;
            v.stopped_at = Some(now_ms());
            v.error = Some(msg);
        });
    };
    if *stop_rx.borrow() {
        inst.reaped.store(true, Ordering::SeqCst);
        update_view(state, inst, |v| {
            v.status = ServiceStatus::Stopped;
            v.stopped_at = Some(now_ms());
        });
        return;
    }
    let health_path = spec.safe_health_path().ok().flatten();
    inst.log
        .lock()
        .unwrap()
        .push(format!("$ {}  (PORT={port})", spec.cmd));

    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(&spec.cmd)
        .current_dir(&cwd)
        .envs(&env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    scrub_inherited_credentials(&mut cmd, state, &env);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            inst.reaped.store(true, Ordering::SeqCst);
            return fail(format!("failed to spawn service: {err}"));
        }
    };
    // Captured now: `Child::id()` returns None once the child has been reaped.
    let pgid = child.id();
    update_view(state, inst, |v| v.pid = pgid);

    let pending: Arc<Mutex<PendingLines>> = Arc::new(Mutex::new(PendingLines::default()));
    let mut readers = Vec::new();
    if let Some(out) = child.stdout.take() {
        readers.push(spawn_reader(out, Arc::clone(inst), Arc::clone(&pending)));
    }
    if let Some(err) = child.stderr.take() {
        readers.push(spawn_reader(err, Arc::clone(inst), Arc::clone(&pending)));
    }

    enum Outcome {
        Exited(std::io::Result<std::process::ExitStatus>),
        StopRequested,
        NotReady,
    }

    let started = Instant::now();
    let ready_timeout = Duration::from_secs(spec.effective_ready_timeout_secs());
    let mut ready = false;
    let mut flush_tick = tokio::time::interval(LOG_FLUSH_INTERVAL);
    flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut probe_tick = tokio::time::interval(PROBE_INTERVAL);
    probe_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let outcome = loop {
        tokio::select! {
            status = child.wait() => break Outcome::Exited(status),
            changed = stop_rx.changed() => {
                if changed.is_err() || *stop_rx.borrow() {
                    break Outcome::StopRequested;
                }
            }
            _ = probe_tick.tick(), if !ready => {
                if probe_ready(port, health_path.as_deref()).await {
                    ready = true;
                    update_view(state, inst, |v| {
                        v.status = ServiceStatus::Ready;
                        v.ready_at = Some(now_ms());
                    });
                } else if started.elapsed() >= ready_timeout {
                    break Outcome::NotReady;
                }
            }
            _ = flush_tick.tick() => flush_pending(state, inst, &pending),
        }
    };

    #[derive(Clone, Copy)]
    enum End {
        Exited,
        Stopped,
        NotReady,
    }
    let (end, exit) = match outcome {
        Outcome::Exited(status) => (End::Exited, Some(status)),
        Outcome::StopRequested | Outcome::NotReady => {
            let end = if matches!(outcome, Outcome::StopRequested) {
                End::Stopped
            } else {
                End::NotReady
            };
            // Polite SIGTERM to the whole group first so dev servers can clean up, then KILL.
            #[cfg(unix)]
            if let Some(pid) = pgid {
                if let Err(err) = signal_group(pid, libc::SIGTERM) {
                    tracing::warn!(pgid = pid, error = %err, "failed to SIGTERM service process group");
                }
            }
            let status = match tokio::time::timeout(STOP_GRACE, child.wait()).await {
                Ok(status) => Some(status),
                Err(_) => {
                    let _ = child.kill().await;
                    child.wait().await.ok().map(Ok)
                }
            };
            (end, status)
        }
    };
    // Always reap the rest of the process group (watchers, workers, `&` jobs) and verify
    // that nothing survived before reporting the instance as finished.
    #[allow(unused_mut)]
    let mut cleanup_error: Option<String> = None;
    #[cfg(unix)]
    if let Some(pid) = pgid {
        if let Err(err) = reap_group(pid).await {
            tracing::warn!(pgid = pid, error = %err, "service process group cleanup failed");
            cleanup_error = Some(err);
        }
    }
    inst.reaped.store(cleanup_error.is_none(), Ordering::SeqCst);
    for mut r in readers {
        if tokio::time::timeout(READER_DRAIN_TIMEOUT, &mut r).await.is_err() {
            r.abort();
        }
    }
    flush_pending(state, inst, &pending);

    let exit_code = exit.as_ref().and_then(|s| s.as_ref().ok()).and_then(|s| s.code());
    update_view(state, inst, |v| {
        if let Some(err) = cleanup_error.take() {
            // Surface cleanup failure; it outranks the normal terminal status.
            v.status = ServiceStatus::Failed;
            v.stopped_at = Some(now_ms());
            v.exit_code = exit_code;
            v.error = Some(err);
            return;
        }
        v.stopped_at = Some(now_ms());
        v.exit_code = exit_code;
        match end {
            End::Stopped => {
                v.status = ServiceStatus::Stopped;
            }
            End::NotReady => {
                v.status = ServiceStatus::Failed;
                v.error = Some(format!(
                    "not ready after {}s ({} probe on port {port})",
                    ready_timeout.as_secs(),
                    v.health
                ));
            }
            End::Exited => {
                v.status = ServiceStatus::Failed;
                v.error = Some(match exit_code {
                    Some(code) => format!("service exited unexpectedly (exit {code})"),
                    None => "service terminated by signal".to_string(),
                });
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_ring_buffer_is_bounded_and_sequenced() {
        let mut log = ServiceLog::default();
        for i in 0..(LOG_MAX_LINES + 10) {
            log.push(format!("l{i}"));
        }
        assert_eq!(log.lines.len(), LOG_MAX_LINES);
        assert_eq!(log.first_seq, 10);
        let (first, next, truncated, lines) = log.chunk(None, 3);
        assert_eq!((first, next), (LOG_MAX_LINES as u64 + 7, LOG_MAX_LINES as u64 + 10));
        assert!(truncated);
        assert_eq!(lines.last().unwrap(), &format!("l{}", LOG_MAX_LINES + 9));
        // Resuming from an evicted seq reports truncation; from `next` returns nothing.
        let (first, _, truncated, _) = log.chunk(Some(0), MAX_LOG_REQUEST_LINES);
        assert!(truncated);
        assert!(first >= 10);
        let (_, _, truncated, lines) = log.chunk(Some(next), 10);
        assert!(!truncated && lines.is_empty());
        let (first, _, truncated, lines) = log.chunk(Some(next - 2), 10);
        assert_eq!(first, next - 2);
        assert!(!truncated);
        assert_eq!(lines.len(), 2);

        let mut big = ServiceLog::default();
        for _ in 0..200 {
            big.push("x".repeat(4096));
        }
        assert!(big.bytes <= LOG_MAX_BYTES);
    }

    #[test]
    fn pending_lines_bounded() {
        let mut p = PendingLines::default();
        for i in 0..(MAX_PENDING_LINES + 5) {
            p.push(format!("{i}"));
        }
        let out = p.take(10);
        assert_eq!(out.len(), 11);
        assert!(out[0].contains("lines not streamed"));
        assert!(p.take(10).is_empty());
    }

    #[test]
    fn resolver_requires_matching_project_and_active_instance() {
        let mgr = ServiceManager::new("proj-0123456789ab");
        mgr.set_preview_origin(Some("http://127.0.0.1:7422/".into()));
        assert_eq!(mgr.preview_origin().as_deref(), Some("http://127.0.0.1:7422"));
        let mut view = ServiceInstanceView {
            project_id: String::new(),
            worktree: "thread-a".into(),
            name: "web".into(),
            instance_id: "i".into(),
            status: ServiceStatus::Ready,
            cmd: "x".into(),
            pid: None,
            local_port: Some(40123),
            preview_origin: None,
            preview_path: String::new(),
            preview_url: None,
            health: "tcp".into(),
            started_at: 0,
            ready_at: None,
            stopped_at: None,
            exit_code: None,
            error: None,
            triggered_by: "user".into(),
        };
        mgr.fill_preview(&mut view);
        assert_eq!(
            view.preview_url.as_deref(),
            Some("http://127.0.0.1:7422/preview/proj-0123456789ab/thread-a/web/")
        );
        let (_stop_tx, _) = watch::channel(false);
        let (_done_tx, done_rx) = watch::channel(false);
        mgr.instances.lock().unwrap().insert(
            ("thread-a".into(), "web".into()),
            Arc::new(ServiceInstance {
                view: Mutex::new(view.clone()),
                log: Mutex::new(ServiceLog::default()),
                stop_tx: _stop_tx,
                done_rx,
                reaped: AtomicBool::new(false),
            }),
        );
        let addr = mgr.resolve("proj-0123456789ab", "thread-a", "web").unwrap();
        assert_eq!(addr.port(), 40123);
        assert!(addr.ip().is_loopback());
        assert!(mgr.resolve("other-0123456789ab", "thread-a", "web").is_none());
        assert!(mgr.resolve("proj-0123456789ab", "thread-b", "web").is_none());
        assert!(mgr.resolve("proj-0123456789ab", "thread-a", "api").is_none());
        mgr.get("thread-a", "web").unwrap().view.lock().unwrap().status = ServiceStatus::Stopped;
        assert!(mgr.resolve("proj-0123456789ab", "thread-a", "web").is_none());
    }

    struct Fixture {
        root: PathBuf,
        state: AppState,
        wt: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn fixture() -> Fixture {
        use args0_acp::worktree::WorktreeManager;
        use args0_core::config::ProjectConfig;
        use args0_store::blobs::BlobStore;
        use args0_store::db::Store;
        let root = std::env::temp_dir().join(format!("args0-svc-{}", Uuid::new_v4().simple()));
        let repo = root.join("repo");
        let data = root.join("data");
        let wt = data.join("worktrees").join("thread-a");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(wt.join("sub")).unwrap();
        // A worktree checkout is recognized by its `.git` entry.
        std::fs::write(wt.join(".git"), "gitdir: /dev/null\n").unwrap();
        let cfg = ProjectConfig::default_for_project(&repo);
        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo, cfg, store, blobs, worktrees);
        Fixture { root, state, wt }
    }

    /// Registers `spec` in the live config (replacing a same-named one) and starts it.
    fn configure(state: &AppState, spec: &ServiceSpec) {
        let mut cfg = state.config.write().unwrap();
        cfg.services.retain(|s| s.name != spec.name);
        cfg.services.push(spec.clone());
    }

    fn start(f: &Fixture, worktree: &str, spec: &ServiceSpec) -> Result<ServiceInstanceView> {
        configure(&f.state, spec);
        start_service(&f.state, worktree, f.wt.clone(), spec, "user")
    }

    async fn wait_status(
        state: &AppState,
        name: &str,
        want: ServiceStatus,
        timeout: Duration,
    ) -> ServiceInstanceView {
        let deadline = Instant::now() + timeout;
        loop {
            let v = state.services.instance_view("thread-a", name).unwrap();
            if v.status == want {
                return v;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {want:?}: {v:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn pid_alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn crashing_service_fails_with_exit_code_and_logs() {
        let f = fixture();
        let spec = ServiceSpec::new("crash", "printf '\\033[31mboom\\033[0m\\n'; echo \"port=$PORT\"; exit 3");
        let v = start(&f, "thread-a", &spec).unwrap();
        assert_eq!(v.status, ServiceStatus::Starting);
        let port = v.local_port.unwrap();
        let done = wait_status(&f.state, "crash", ServiceStatus::Failed, Duration::from_secs(10)).await;
        assert_eq!(done.exit_code, Some(3));
        assert!(done.error.unwrap().contains("exit 3"));
        let logs = f.state.services.logs("thread-a", "crash", None, 100).unwrap();
        assert!(logs.lines.iter().any(|l| l == "boom"), "{:?}", logs.lines);
        assert!(logs.lines.iter().any(|l| *l == format!("port={port}")));
        assert!(f.state.services.target("thread-a", "crash").is_none());
    }

    #[tokio::test]
    async fn not_ready_service_times_out_and_is_reaped() {
        let f = fixture();
        let mut spec = ServiceSpec::new("slow", "sleep 300");
        spec.ready_timeout_secs = Some(1);
        start(&f, "thread-a", &spec).unwrap();
        let pid = loop {
            if let Some(p) = f.state.services.instance_view("thread-a", "slow").unwrap().pid {
                break p;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let done = wait_status(&f.state, "slow", ServiceStatus::Failed, Duration::from_secs(15)).await;
        assert!(done.error.unwrap().contains("not ready"));
        assert!(!pid_alive(pid));
    }

    #[tokio::test]
    async fn stop_reaps_background_children_in_the_process_group() {
        let f = fixture();
        let spec = ServiceSpec::new("bg", "sleep 300 & echo $! > bg.pid; sleep 300");
        start(&f, "thread-a", &spec).unwrap();
        let pid_file = f.wt.join("bg.pid");
        let deadline = Instant::now() + Duration::from_secs(10);
        let bg: u32 = loop {
            if let Some(p) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                break p;
            }
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(pid_alive(bg));
        // Idempotent start returns the same instance.
        let first = f.state.services.instance_view("thread-a", "bg").unwrap();
        let again = start(&f, "thread-a", &spec).unwrap();
        assert_eq!(first.instance_id, again.instance_id);
        let stopped = stop_service(&f.state, "thread-a", "bg").await.unwrap();
        assert_eq!(stopped.status, ServiceStatus::Stopped);
        assert!(!pid_alive(bg), "background child survived stop");
    }

    #[tokio::test]
    async fn closing_scratch_and_escaping_worktrees_are_refused() {
        let f = fixture();
        let spec = ServiceSpec::new("svc", "sleep 300");
        let scratch = args0_acp::worktree::scratch_worktree_slug("conv", "Reviewer");
        for persistent in ["scratch-deadbeef", "scratch-db607c2a3e8c0dba"] {
            start(&f, persistent, &spec).unwrap();
            stop_service(&f.state, persistent, "svc").await.unwrap();
        }
        let err = start(&f, &scratch, &spec).unwrap_err();
        assert!(err.to_string().contains("scratch"));

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(std::env::temp_dir(), f.wt.join("escape")).unwrap();
            let mut esc = ServiceSpec::new("esc", "true");
            esc.cwd = Some("escape".into());
            let err = start(&f, "thread-a", &esc).unwrap_err();
            assert!(err.to_string().contains("outside the worktree"), "{err}");
        }
        let mut sub = ServiceSpec::new("sub", "sleep 300");
        sub.cwd = Some("sub".into());
        start(&f, "thread-a", &sub).unwrap();
        start(&f, "thread-a", &spec).unwrap();

        let guard = forget_worktree(&f.state, "thread-a").await;
        assert!(f.state.services.instances(Some("thread-a"), false).is_empty());
        let err = start(&f, "thread-a", &spec).unwrap_err();
        assert!(err.to_string().contains("being removed"));
        drop(guard);
        start(&f, "thread-a", &spec).unwrap();

        f.state.services.shutdown_all().await;
        assert!(f.state.services.instances(None, true).is_empty());
        let err = start(&f, "thread-a", &spec).unwrap_err();
        assert!(err.to_string().contains("shutting down"));

        let fresh = fixture();
        std::fs::remove_file(fresh.wt.join(".git")).unwrap();
        let err = start(&fresh, "thread-a", &spec).unwrap_err();
        assert!(err.to_string().contains("no longer exists"));
    }

    #[tokio::test]
    async fn stale_specs_are_never_started_and_restart_uses_current_config() {
        let f = fixture();
        let spec = ServiceSpec::new("svc", "sleep 300");
        // Not configured at all.
        let err = start_service(&f.state, "thread-a", f.wt.clone(), &spec, "user").unwrap_err();
        assert!(err.to_string().contains("no longer configured"), "{err}");
        // Configured with a different definition.
        configure(&f.state, &ServiceSpec::new("svc", "sleep 301"));
        let err = start_service(&f.state, "thread-a", f.wt.clone(), &spec, "user").unwrap_err();
        assert!(err.to_string().contains("definition changed"), "{err}");

        // Restart resolves the definition after stopping: a service removed while the old
        // instance was stopping is not resurrected.
        start(&f, "thread-a", &spec).unwrap();
        f.state.config.write().unwrap().services.clear();
        let err = restart_service(&f.state, "thread-a", f.wt.clone(), "svc", "user")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no longer configured"), "{err}");
        let v = f.state.services.instance_view("thread-a", "svc").unwrap();
        assert_eq!(v.status, ServiceStatus::Stopped);

        // Redefined meanwhile: restart starts the *current* command.
        let new_spec = ServiceSpec::new("svc", "sleep 302");
        start(&f, "thread-a", &spec).unwrap();
        configure(&f.state, &new_spec);
        let v = restart_service(&f.state, "thread-a", f.wt.clone(), "SVC", "user")
            .await
            .unwrap();
        assert_eq!(v.cmd, "sleep 302");
        stop_service(&f.state, "thread-a", "svc").await;
    }

    #[tokio::test]
    async fn services_never_inherit_workbench_credentials() {
        let f = fixture();
        let suffix = Uuid::new_v4().simple().to_string()[..8].to_ascii_uppercase();
        let by_name = format!("ARGS0_TEST_CUSTOM_TOKEN_ENV_{suffix}");
        let by_value = format!("ARGS0_TEST_UNRELATED_NAME_{suffix}");
        // Simulates `--auth-token-env <custom>` plus the token stashed under another name.
        std::env::set_var(&by_name, "custom-env-secret");
        std::env::set_var(&by_value, f.state.api_token());
        f.state.services.add_credential_env_names([by_name.clone()]);
        let spec = ServiceSpec::new(
            "envdump",
            format!("echo \"a=${{{by_name}:-unset}}\"; echo \"b=${{{by_value}:-unset}}\"; exit 1"),
        );
        start(&f, "thread-a", &spec).unwrap();
        wait_status(&f.state, "envdump", ServiceStatus::Failed, Duration::from_secs(10)).await;
        let lines = f.state.services.logs("thread-a", "envdump", None, 100).unwrap().lines;
        std::env::remove_var(&by_name);
        std::env::remove_var(&by_value);
        assert!(lines.contains(&"a=unset".to_string()), "{lines:?}");
        assert!(lines.contains(&"b=unset".to_string()), "{lines:?}");
        assert!(!lines.iter().any(|l| l.contains(f.state.api_token())));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn group_liveness_is_verified_not_assumed() {
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd.spawn().unwrap();
        let pgid = child.id();
        assert!(!wait_group_gone(pgid, Duration::from_millis(150)).await);
        assert!(signal_group(1, 0).is_err(), "pgid 1 must never be signalled");
        // Like the supervisor, keep reaping the direct child so it doesn't linger as a zombie.
        let waiter = tokio::task::spawn_blocking(move || child.wait());
        reap_group(pgid).await.unwrap();
        waiter.await.unwrap().unwrap();
        assert!(!signal_group(pgid, 0).unwrap());
    }

    #[tokio::test]
    async fn unreaped_instances_block_worktree_removal() {
        let f = fixture();
        let spec = ServiceSpec::new("svc", "true");
        let (stop_tx, _) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(true);
        let mut view = start(&f, "thread-a", &spec).unwrap();
        wait_status(&f.state, "svc", ServiceStatus::Failed, Duration::from_secs(10)).await;
        // Simulate a supervisor that finished but could not verify its group was gone.
        view.status = ServiceStatus::Failed;
        f.state.services.instances.lock().unwrap().insert(
            ("thread-a".into(), "svc".into()),
            Arc::new(ServiceInstance {
                view: Mutex::new(view),
                log: Mutex::new(ServiceLog::default()),
                stop_tx,
                done_rx,
                reaped: AtomicBool::new(false),
            }),
        );
        drop(done_tx);
        let closing = close_worktree(&f.state, "thread-a").await;
        let err = closing.services_stopped().unwrap_err();
        assert!(err.contains("could not be verified"), "{err}");
        assert!(!closing.ready_for_removal("thread-a"));
        // The unreaped instance stays visible.
        assert!(f.state.services.instance_view("thread-a", "svc").is_some());
        drop(closing);

        // Starting or restarting must not overwrite the unreaped instance or clear the removal guard.
        let orig_id = f
            .state
            .services
            .instance_view("thread-a", "svc")
            .unwrap()
            .instance_id;
        let err = start_service(&f.state, "thread-a", f.wt.clone(), &spec, "user").unwrap_err();
        assert!(err.to_string().contains("could not be verified"), "{err}");
        let err = restart_service(&f.state, "thread-a", f.wt.clone(), "svc", "user")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("could not be verified"), "{err}");
        assert_eq!(
            f.state
                .services
                .instance_view("thread-a", "svc")
                .unwrap()
                .instance_id,
            orig_id
        );
        let closing = close_worktree(&f.state, "thread-a").await;
        assert!(closing.services_stopped().is_err());
        assert!(!closing.ready_for_removal("thread-a"));
        drop(closing);

        // An active instance that is already stopping must also refuse new starts.
        let (stop_tx, _) = watch::channel(true);
        let (done_tx, done_rx) = watch::channel(false);
        let mut stopping_view = f.state.services.instance_view("thread-a", "svc").unwrap();
        stopping_view.status = ServiceStatus::Ready;
        f.state.services.instances.lock().unwrap().insert(
            ("thread-a".into(), "svc".into()),
            Arc::new(ServiceInstance {
                view: Mutex::new(stopping_view),
                log: Mutex::new(ServiceLog::default()),
                stop_tx,
                done_rx,
                reaped: AtomicBool::new(false),
            }),
        );
        let err = start_service(&f.state, "thread-a", f.wt.clone(), &spec, "user").unwrap_err();
        assert!(err.to_string().contains("still stopping"), "{err}");
        drop(done_tx);

        // A cleanly stopped worktree is ready for removal.
        f.state.services.instances.lock().unwrap().clear();
        start(&f, "thread-a", &ServiceSpec::new("ok", "sleep 300")).unwrap();
        let closing = close_worktree(&f.state, "thread-a").await;
        assert!(closing.services_stopped().is_ok());
    }

    #[test]
    fn scratch_worktrees_are_recognized() {
        assert!(is_scratch_worktree(&args0_acp::worktree::scratch_worktree_slug("conv", "Reviewer")));
        assert!(!is_scratch_worktree("scratch-0123abcd"));
        assert!(!is_scratch_worktree("scratch-db607c2a3e8c0dba"));
        assert!(!is_scratch_worktree("thread-scratch"));
        // Persistent role-scoped worktree of conversation `scratch-foo` may host services.
        assert!(!is_scratch_worktree("scratch-foo-coder"));
    }
}
