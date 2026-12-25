//! Multi-project daemon: one `args0 serve` per machine hosting several projects behind a single
//! authenticated workbench origin.
//!
//! * Daemon routes (`/api/health`, `/api/auth/status`, `/api/pair/*`, `/api/ws-ticket`,
//!   `/api/projects*`, `/api/devices*`) are served here.
//! * `/api/p/{project_id}/ws` and `/api/p/{project_id}/{*rest}` are dispatched to that
//!   project's unchanged [`api::project_router`] (`404` for unknown ids, SEC-5); legacy `/ws`
//!   and `/api/*` go to the default project.
//! * [`auth_gate`] enforces default-deny auth whenever the daemon is bound off-loopback,
//!   `--require-auth` is set, or a request looks remote (SEC-1), and attaches the verified
//!   [`AuthPrincipal`] (plus a revocation signal for device WebSockets, SEC-4) as request
//!   extensions for the project routers.

use crate::api;
use crate::state::AppState;
use anyhow::{bail, Context, Result};
use args0_acp::client::probe_availability;
use args0_acp::worktree::WorktreeManager;
use args0_core::config::{
    args0_data_base, args0_user_config_path, expand_tilde, external_data_dir, ProjectConfig,
    UserConfig,
};
use args0_core::models::WorkspaceProfile;
use args0_server::auth::{
    read_private_file, write_private_file, AuthManager, AuthPrincipal, PairError, WsRevoke,
};
use args0_server::http_security::request_looks_remote;
use args0_server::preview::PreviewTargetResolver;
use args0_store::blobs::BlobStore;
use args0_store::db::Store;
use axum::extract::connect_info::ConnectInfo;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Component, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tower::ServiceExt;
use tracing::{info, warn};

/// One loaded project.
pub struct ProjectEntry {
    pub id: String,
    pub root: PathBuf,
    pub state: AppState,
    pub router: Router,
    backup_scheduler: tokio::task::JoinHandle<()>,
    analysis_scheduler: tokio::task::JoinHandle<()>,
}

/// Static daemon configuration.
pub struct DaemonConfig {
    pub auth: Arc<AuthManager>,
    pub allowed_origins: Arc<Vec<String>>,
    /// Auth is required for every request (non-loopback bind or `--require-auth`).
    pub require_auth_always: bool,
    pub preview_origin: Option<String>,
    /// `projects.toml`; `None` disables persistence.
    pub registry_path: Option<PathBuf>,
    /// `--auth-token-env` names scrubbed from supervised service environments.
    pub credential_env_names: Vec<String>,
    /// Idle-gated restart into a newly installed binary (`None` in tests).
    pub self_update: Option<Arc<crate::self_update::SelfUpdater>>,
}

/// What would be lost if the daemon restarted now.
#[derive(Debug, Default, Clone, Serialize)]
pub struct Activity {
    /// Work that blocks an idle restart.
    pub busy: Vec<String>,
    /// Informational (restarted or reaped without losing work).
    pub notes: Vec<String>,
}

impl Activity {
    pub fn is_idle(&self) -> bool {
        self.busy.is_empty()
    }
}

struct Inner {
    cfg: DaemonConfig,
    projects: RwLock<HashMap<String, Arc<ProjectEntry>>>,
    default_project_id: RwLock<Option<String>>,
    /// Serializes project add/remove so concurrent loads of one root can't race.
    mutate: tokio::sync::Mutex<()>,
    /// Static PWA (served for non-API paths).
    web: Router,
}

#[derive(Clone)]
pub struct DaemonState(Arc<Inner>);

#[derive(Serialize)]
struct ProjectView {
    id: String,
    name: String,
    root: String,
    default: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct RegistryFile {
    #[serde(default)]
    projects: Vec<RegistryEntry>,
}

#[derive(Clone, Serialize, Deserialize)]
struct RegistryEntry {
    path: PathBuf,
    added_at: i64,
}

/// Paths of projects persisted in `projects.toml`.
pub fn load_registry(path: &std::path::Path) -> Result<Vec<PathBuf>> {
    Ok(read_registry(path)?
        .projects
        .into_iter()
        .map(|p| p.path)
        .collect())
}

fn read_registry(path: &std::path::Path) -> Result<RegistryFile> {
    match read_private_file(path)? {
        Some(raw) => {
            toml::from_str(&raw).with_context(|| format!("failed parsing {}", path.display()))
        }
        None => Ok(RegistryFile::default()),
    }
}

fn update_registry(path: &std::path::Path, f: impl FnOnce(&mut Vec<RegistryEntry>)) -> Result<()> {
    let mut reg = read_registry(path)?;
    f(&mut reg.projects);
    write_private_file(path, &toml::to_string_pretty(&reg)?)
}

/// Finds project roots (directories containing `.args0/config.toml`) 1–2 levels below `root`.
pub fn discover_projects(root: &std::path::Path) -> Vec<PathBuf> {
    fn is_project(p: &std::path::Path) -> bool {
        p.join(".args0").join("config.toml").is_file()
    }
    fn subdirs(p: &std::path::Path) -> Vec<PathBuf> {
        let Ok(rd) = std::fs::read_dir(p) else {
            return Vec::new();
        };
        let mut out: Vec<PathBuf> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter(|e| {
                let n = e.file_name();
                let n = n.to_string_lossy();
                !n.starts_with('.') && n != "node_modules" && n != "target"
            })
            .map(|e| e.path())
            .collect();
        out.sort();
        out
    }
    let mut found = Vec::new();
    for d1 in subdirs(root) {
        if is_project(&d1) {
            found.push(d1);
            continue;
        }
        found.extend(subdirs(&d1).into_iter().filter(|d2| is_project(d2)));
    }
    found
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonConfigReloadProjectResult {
    pub id: String,
    pub root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<crate::state::ConfigReloadReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonConfigReloadReport {
    pub user_config_path: String,
    pub self_update_changed: bool,
    pub projects: Vec<DaemonConfigReloadProjectResult>,
}

impl DaemonState {
    pub fn new(cfg: DaemonConfig, web: Router) -> Self {
        Self(Arc::new(Inner {
            cfg,
            projects: RwLock::new(HashMap::new()),
            default_project_id: RwLock::new(None),
            mutate: tokio::sync::Mutex::new(()),
            web,
        }))
    }

    pub fn auth(&self) -> &Arc<AuthManager> {
        &self.0.cfg.auth
    }

    pub fn project(&self, id: &str) -> Option<Arc<ProjectEntry>> {
        self.0.projects.read().unwrap().get(id).cloned()
    }

    fn default_project(&self) -> Option<Arc<ProjectEntry>> {
        let id = self.0.default_project_id.read().unwrap().clone()?;
        self.project(&id)
    }

    fn browse_snapshot(&self) -> (Option<PathBuf>, HashMap<PathBuf, String>) {
        let default_root = self.default_project().map(|e| e.root.clone());
        let loaded_roots = self
            .0
            .projects
            .read()
            .unwrap()
            .values()
            .map(|e| (e.root.clone(), e.id.clone()))
            .collect();
        (default_root, loaded_roots)
    }

    pub fn project_count(&self) -> usize {
        self.0.projects.read().unwrap().len()
    }

    fn auth_required(&self, headers: &HeaderMap) -> bool {
        self.0.cfg.require_auth_always || request_looks_remote(headers)
    }

    /// Loads (or returns the already loaded) project at `root`. `persist` records it in
    /// `projects.toml`.
    pub async fn add_project(&self, root: PathBuf, persist: bool) -> Result<Arc<ProjectEntry>> {
        let _guard = self.0.mutate.lock().await;
        let root = expand_tilde(&root);
        let root = root
            .canonicalize()
            .with_context(|| format!("project directory {} not found", root.display()))?;
        if !root.is_dir() {
            bail!("{} is not a directory", root.display());
        }
        let id = args0_core::config::project_id(&root);
        let entry = match self.project(&id) {
            Some(e) => e,
            None => {
                let entry = Arc::new(self.load_project(id.clone(), root.clone())?);
                self.0
                    .projects
                    .write()
                    .unwrap()
                    .insert(id.clone(), Arc::clone(&entry));
                let mut def = self.0.default_project_id.write().unwrap();
                if def.is_none() {
                    *def = Some(id.clone());
                }
                info!(project_id = %id, root = %root.display(), "Loaded project");
                entry
            }
        };
        if persist {
            if let Some(reg) = &self.0.cfg.registry_path {
                update_registry(reg, |list| {
                    if !list.iter().any(|p| p.path == root) {
                        list.push(RegistryEntry {
                            path: root.clone(),
                            added_at: chrono::Utc::now().timestamp(),
                        });
                    }
                })?;
            }
        }
        Ok(entry)
    }

    fn load_project(&self, id: String, project_root: PathBuf) -> Result<ProjectEntry> {
        let cfg = &self.0.cfg;
        let config = ProjectConfig::load_layered(&project_root)?;
        let data_dir = external_data_dir(&project_root);
        let store = Store::open(data_dir.join("state.db"))?;
        if config.profile == Some(WorkspaceProfile::Dev) {
            if let Ok(Some(main_conv)) = store.get_conversation("main") {
                let has_messages = store
                    .list_messages(Some("main"), 1)
                    .map(|m| !m.is_empty())
                    .unwrap_or(true);
                if !has_messages && main_conv.title == "Main Research Stream" {
                    let _ = store.update_conversation("main", Some("Main Thread"), None);
                }
            }
        }
        let blobs = BlobStore::open(data_dir.join("blobs"))?;
        let worktrees = WorktreeManager::new(&project_root, data_dir.join("worktrees"));
        let acp_status = probe_availability(&config.acp);
        info!(
            project = %config.project_name,
            data_dir = %data_dir.display(),
            agy = acp_status.agy,
            claude_code = acp_status.claude_code,
            codex = acp_status.codex,
            "Starting project"
        );
        let state = AppState::new_with_security(
            project_root.clone(),
            config,
            store,
            blobs,
            worktrees,
            cfg.auth.admin_token().to_string(),
            cfg.allowed_origins.as_ref().clone(),
        );
        // Recover check runs left active by a previous process (after binding, so a second
        // `serve` failing on a port conflict can't clobber a live hub's checks).
        match state.store.fail_interrupted_check_runs() {
            Ok(0) => {}
            Ok(n) => info!(count = n, "Marked interrupted check runs as errors"),
            Err(err) => warn!(error = %err, "failed recovering interrupted check runs"),
        }
        crate::checks::deliver_lost_job_followups(&state);
        state
            .services
            .set_preview_origin(cfg.preview_origin.clone());
        state
            .services
            .add_credential_env_names(cfg.credential_env_names.clone());
        let backup_scheduler = state.backups.spawn_scheduler(state.clone(), None);
        let analysis_scheduler = state.repo_analysis.spawn_scheduler(state.clone());
        crate::spawn_startup_catalog_probe(state.clone());
        {
            let gc_state = state.clone();
            tokio::spawn(async move {
                loop {
                    let cfg = gc_state.config_snapshot().attachments;
                    let interval_secs = match (cfg.sweep_interval_secs, cfg.gc_interval_secs) {
                        (0, 0) => 3600,
                        (0, g) => g,
                        (s, 0) => s,
                        (s, g) => s.min(g),
                    };
                    tokio::time::sleep(std::time::Duration::from_secs(interval_secs.max(60))).await;
                    if cfg.sweep_interval_secs > 0 {
                        if let Err(err) = gc_state.sweep_staged_attachments() {
                            warn!(error = %err, "background staged attachment sweep failed");
                        }
                    }
                    if cfg.gc_interval_secs > 0 {
                        let empty = std::collections::HashSet::new();
                        if let Err(err) = gc_state.run_attachment_gc(&empty) {
                            warn!(error = %err, "background attachment blob GC failed");
                        }
                    }
                }
            });
        }
        let router = api::project_router(state.clone());
        Ok(ProjectEntry {
            id,
            root: project_root,
            state,
            router,
            backup_scheduler,
            analysis_scheduler,
        })
    }

    /// Unloads a project (stopping its services). Refuses to remove the last project.
    pub async fn remove_project(&self, id: &str) -> Result<Option<()>, &'static str> {
        let _guard = self.0.mutate.lock().await;
        let entry = {
            let mut projects = self.0.projects.write().unwrap();
            if !projects.contains_key(id) {
                return Ok(None);
            }
            if projects.len() == 1 {
                return Err("cannot remove the last loaded project");
            }
            let entry = projects.remove(id).expect("checked above");
            let mut def = self.0.default_project_id.write().unwrap();
            if def.as_deref() == Some(id) {
                let mut ids: Vec<&String> = projects.keys().collect();
                ids.sort();
                *def = ids.first().map(|s| s.to_string());
            }
            entry
        };
        entry.backup_scheduler.abort();
        entry.analysis_scheduler.abort();
        entry.state.repo_analysis.drain().await;
        entry.state.services.shutdown_all().await;
        if let Some(reg) = &self.0.cfg.registry_path {
            if let Err(err) = update_registry(reg, |list| list.retain(|p| p.path != entry.root)) {
                warn!(error = %err, "failed updating projects registry");
            }
        }
        info!(project_id = %id, "Unloaded project");
        Ok(Some(()))
    }

    /// Daemon-wide busy/idle snapshot used to gate self-restarts.
    pub fn activity(&self) -> Activity {
        let entries: Vec<_> = self.0.projects.read().unwrap().values().cloned().collect();
        let mut out = Activity::default();
        for e in entries {
            let st = &e.state;
            let name = st.config_snapshot().project_name;
            let mut add = |n: usize, what: &str| {
                if n > 0 {
                    out.busy.push(format!("{n} {what} in {name}"));
                }
            };
            add(st.active_runs.lock().unwrap().len(), "active run(s)");
            let (turns, queued, claims) = st.thread_queue.activity_counts();
            add(turns, "thread(s) mid-turn");
            add(queued, "queued message(s)");
            add(claims, "message(s) being delivered");
            add(st.checks.active_runs(None).len(), "check/job run(s)");
            add(st.pending_permissions.lock().unwrap().len(), "pending permission prompt(s)");
            add(st.pending_questions.lock().unwrap().len(), "pending question(s)");
            add(st.pending_delegations.lock().unwrap().len(), "pending delegation(s)");
            add(usize::from(st.kernel.summary_snapshot().0), "running Python kernel");
            let services = st.services.instances(None, true).len();
            if services > 0 {
                out.notes.push(format!(
                    "{services} preview service(s) in {name} will be stopped by a restart"
                ));
            }
        }
        out
    }

    /// Directories a deployed binary must never live in (projects, worktrees, data dirs).
    pub fn self_update_forbidden_roots(&self) -> Vec<PathBuf> {
        let mut roots = vec![args0_data_base()];
        for e in self.0.projects.read().unwrap().values() {
            roots.push(e.root.clone());
            roots.push(e.state.data_dir.clone());
        }
        roots
    }

    /// Stops every project's supervised services.
    pub async fn shutdown_all(&self) {
        let entries: Vec<_> = self.0.projects.read().unwrap().values().cloned().collect();
        for e in &entries {
            e.backup_scheduler.abort();
            e.analysis_scheduler.abort();
        }
        for e in entries {
            e.state.repo_analysis.drain().await;
            e.state.services.shutdown_all().await;
        }
    }

    /// Reloads the user-level `config.toml` (including `[self_update]`) and every loaded
    /// project's `.args0/config.toml`.
    pub async fn reload_all_configs(&self) -> DaemonConfigReloadReport {
        let user_config_path = args0_user_config_path();
        self.reload_all_configs_with(&user_config_path).await
    }

    pub(crate) async fn reload_all_configs_with(
        &self,
        user_config_path: &std::path::Path,
    ) -> DaemonConfigReloadReport {
        let user_cfg = UserConfig::load_from_path(user_config_path);
        let self_update_changed = self
            .0
            .cfg
            .self_update
            .as_ref()
            .is_some_and(|u| u.update_config(user_cfg.self_update));

        let mut entries: Vec<_> = self.0.projects.read().unwrap().values().cloned().collect();
        entries.sort_by(|a, b| a.id.cmp(&b.id));

        let mut projects = Vec::with_capacity(entries.len());
        for entry in entries {
            let root = entry.root.to_string_lossy().into_owned();
            match entry
                .state
                .reload_config_with(user_config_path, &entry.state.agents_dir)
                .await
            {
                Ok(report) => projects.push(DaemonConfigReloadProjectResult {
                    id: entry.id.clone(),
                    root,
                    report: Some(report),
                    error: None,
                }),
                Err(err) => projects.push(DaemonConfigReloadProjectResult {
                    id: entry.id.clone(),
                    root,
                    report: None,
                    error: Some(format!("{err:#}")),
                }),
            }
        }

        DaemonConfigReloadReport {
            user_config_path: user_config_path.to_string_lossy().into_owned(),
            self_update_changed,
            projects,
        }
    }

    fn project_views(&self) -> Vec<ProjectView> {
        let def = self.0.default_project_id.read().unwrap().clone();
        let mut out: Vec<ProjectView> = self
            .0
            .projects
            .read()
            .unwrap()
            .values()
            .map(|e| ProjectView {
                id: e.id.clone(),
                name: e.state.config_snapshot().project_name,
                root: e.root.to_string_lossy().into_owned(),
                default: def.as_deref() == Some(e.id.as_str()),
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        out
    }
}

impl PreviewTargetResolver for DaemonState {
    fn resolve(&self, project_id: &str, slug: &str, service: &str) -> Option<SocketAddr> {
        self.project(project_id)?
            .state
            .services
            .resolve(project_id, slug, service)
    }
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer realm=\"args0\"")],
        "authentication required",
    )
        .into_response()
}

fn is_api_path(path: &str) -> bool {
    path == "/ws" || path == "/api" || path.starts_with("/api/")
}

/// `/ws` or `/api/p/{project_id}/ws`.
fn is_ws_path(path: &str) -> bool {
    if path == "/ws" {
        return true;
    }
    let mut parts = path.trim_start_matches('/').split('/');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next(), parts.next()),
        (Some("api"), Some("p"), Some(id), Some("ws"), None) if !id.is_empty()
    )
}

fn query_param<'a>(uri: &'a Uri, key: &str) -> Option<&'a str> {
    uri.query()?.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then_some(v)
    })
}

/// Default-deny auth gate (SEC-1) + principal/revocation extensions (SEC-3, SEC-4).
async fn auth_gate(
    State(d): State<DaemonState>,
    mut req: Request,
    next: axum::middleware::Next,
) -> Response {
    let path = req.uri().path().to_string();
    if !is_api_path(&path) {
        return next.run(req).await; // static PWA assets
    }
    let method = req.method().clone();
    let is_public = (method == Method::GET
        && (path == "/api/health" || path == "/api/auth/status"))
        || (method == Method::POST && path == "/api/pair/exchange");
    let always_protected = path == "/api/devices"
        || path.starts_with("/api/devices/")
        || path == "/api/pair/start"
        || path == "/api/ws-ticket"
        || path == "/api/system/update"
        || path == "/api/system/config/reload";
    let is_ws = is_ws_path(&path);

    let mut principal = api::extract_api_token(req.headers())
        .filter(|t| !t.is_empty())
        .and_then(|t| d.auth().authenticate(Some(t)));
    if principal.is_none() && is_ws {
        if let Some(ticket) = query_param(req.uri(), "ticket") {
            match d.auth().consume_ws_ticket(ticket) {
                Some(p) => principal = Some(p),
                None => return unauthorized(),
            }
        }
    }
    if principal.is_none() && !is_public && (always_protected || d.auth_required(req.headers())) {
        return unauthorized();
    }
    if let Some(p) = principal {
        if is_ws {
            if let Some(rx) = d.auth().register_ws(&p) {
                req.extensions_mut().insert(WsRevoke(rx));
            }
        }
        req.extensions_mut().insert(p);
    }
    next.run(req).await
}

async fn origin_gate(
    State(d): State<DaemonState>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    if !is_api_path(req.uri().path()) {
        return next.run(req).await;
    }
    api::check_trusted_origin(&d.0.cfg.allowed_origins, req, next).await
}

/// Daemon router (API + project dispatch + static PWA fallback). Add the `Host` allowlist and
/// workbench header layers on top.
pub fn daemon_router(d: DaemonState) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/auth/status", get(auth_status))
        .route("/api/pair/exchange", post(pair_exchange))
        .route("/api/pair/start", post(pair_start))
        .route("/api/ws-ticket", post(ws_ticket))
        .route("/api/projects", get(list_projects).post(add_project))
        .route("/api/projects/browse", get(browse_directories))
        .route("/api/projects/{project_id}", delete(remove_project))
        .route("/api/devices", get(list_devices))
        .route("/api/devices/{id}", delete(revoke_device))
        .route("/api/system/update", get(self_update_status).post(self_update_request))
        .route("/api/system/config/reload", post(system_config_reload))
        .fallback(dispatch)
        .layer(axum::middleware::from_fn_with_state(d.clone(), auth_gate))
        .layer(axum::middleware::from_fn_with_state(d.clone(), origin_gate))
        .with_state(d)
}

/// Routes `/api/p/{id}/...` to that project, legacy `/api/...` + `/ws` to the default project,
/// and everything else to the static PWA.
async fn dispatch(State(d): State<DaemonState>, mut req: Request) -> Response {
    let path = req.uri().path().to_string();
    if !is_api_path(&path) {
        return match d.0.web.clone().oneshot(req).await {
            Ok(r) => r,
            Err(never) => match never {},
        };
    }
    let entry = if let Some(rest) = path.strip_prefix("/api/p/") {
        let (id, tail) = rest.split_once('/').unwrap_or((rest, ""));
        let Some(entry) = d.project(id) else {
            return (StatusCode::NOT_FOUND, "unknown project").into_response();
        };
        if tail.is_empty() {
            return (StatusCode::NOT_FOUND, "not found").into_response();
        }
        let new_path = if tail == "ws" {
            "/ws".to_string()
        } else {
            format!("/api/{tail}")
        };
        let pq = match req.uri().query() {
            Some(q) => format!("{new_path}?{q}"),
            None => new_path,
        };
        match pq.parse::<Uri>() {
            Ok(uri) => *req.uri_mut() = uri,
            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
        }
        entry
    } else {
        match d.default_project() {
            Some(e) => e,
            None => return (StatusCode::NOT_FOUND, "no project loaded").into_response(),
        }
    };
    match entry.router.clone().oneshot(req).await {
        Ok(r) => r,
        Err(never) => match never {},
    }
}

async fn health(State(d): State<DaemonState>, req: Request) -> Response {
    let authed = req.extensions().get::<AuthPrincipal>().is_some();
    let required = d.auth_required(req.headers());
    if required && !authed {
        // SEC-1: no host paths, project names or ACP probes for unauthenticated callers.
        return Json(json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "web_embedded": crate::web_assets::has_embedded_web(),
            "auth_required": true,
            "multi_project": true,
        }))
        .into_response();
    }
    match d.default_project() {
        Some(e) => match e.router.clone().oneshot(req).await {
            Ok(r) => r,
            Err(never) => match never {},
        },
        None => Json(json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "web_embedded": crate::web_assets::has_embedded_web(),
            "auth_required": required,
            "multi_project": true,
        }))
        .into_response(),
    }
}

async fn auth_status(
    State(d): State<DaemonState>,
    headers: HeaderMap,
    principal: Option<Extension<AuthPrincipal>>,
) -> Json<serde_json::Value> {
    let required = d.auth_required(&headers);
    let principal = principal.map(|Extension(p)| p);
    let mut out = json!({
        "auth_required": required,
        "authenticated": principal.is_some(),
        "principal": principal,
        "multi_project": true,
    });
    if principal.is_some() || !required {
        out["default_project_id"] = json!(d.0.default_project_id.read().unwrap().clone());
    }
    Json(out)
}

#[derive(Deserialize)]
struct PairExchangeRequest {
    code: String,
    #[serde(default, alias = "name")]
    device_name: Option<String>,
}

async fn pair_exchange(
    State(d): State<DaemonState>,
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(body): Json<PairExchangeRequest>,
) -> Response {
    // Peer address only: forwarding headers are client-controlled and never trusted here.
    let ip = connect
        .map(|Extension(ConnectInfo(a))| a.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    match d
        .auth()
        .exchange_pairing_code(&body.code, body.device_name.as_deref().unwrap_or(""), ip)
    {
        Ok(paired) => {
            info!(device_id = %paired.device_id, name = %paired.name, "Paired new device");
            Json(paired).into_response()
        }
        Err(PairError::RateLimited) => {
            (StatusCode::TOO_MANY_REQUESTS, "too many pairing attempts").into_response()
        }
        Err(PairError::InvalidCode) => {
            (StatusCode::UNAUTHORIZED, "invalid or expired pairing code").into_response()
        }
        Err(PairError::Storage(err)) => {
            warn!(error = %err, "failed persisting paired device");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to persist device",
            )
                .into_response()
        }
    }
}

#[derive(Deserialize, Default)]
struct PairStartRequest {
    #[serde(default)]
    ttl_secs: Option<u64>,
}

async fn pair_start(
    State(d): State<DaemonState>,
    body: Option<Json<PairStartRequest>>,
) -> Response {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let code = d
        .auth()
        .create_pairing_code(body.ttl_secs.map(Duration::from_secs));
    Json(code).into_response()
}

async fn ws_ticket(
    State(d): State<DaemonState>,
    principal: Option<Extension<AuthPrincipal>>,
) -> Response {
    let Some(Extension(p)) = principal else {
        return unauthorized();
    };
    let ticket = d.auth().mint_ws_ticket(p);
    Json(json!({
        "ticket": ticket,
        "expires_in": args0_server::auth::WS_TICKET_TTL.as_secs(),
    }))
    .into_response()
}

async fn list_projects(State(d): State<DaemonState>) -> Json<Vec<ProjectView>> {
    Json(d.project_views())
}

const MAX_BROWSE_SCAN_RAW: usize = 10_000;
const MAX_BROWSE_ENTRIES: usize = 500;

#[derive(Deserialize)]
struct BrowseDirsQuery {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    show_hidden: bool,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
struct BrowseBreadcrumb {
    name: String,
    path: String,
}

#[derive(Serialize, Debug)]
struct BrowseDirEntry {
    name: String,
    path: String,
    is_git_repo: bool,
    is_args0_project: bool,
    is_loaded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    loaded_project_id: Option<String>,
    is_symlink: bool,
}

#[derive(Serialize, Debug)]
struct BrowseDirsResponse {
    path: String,
    parent: Option<String>,
    home: Option<String>,
    breadcrumbs: Vec<BrowseBreadcrumb>,
    is_git_repo: bool,
    is_args0_project: bool,
    is_loaded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    loaded_project_id: Option<String>,
    entries: Vec<BrowseDirEntry>,
    hidden_count: usize,
    truncated: bool,
}

fn resolve_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .and_then(|p| p.canonicalize().ok())
        .filter(|p| p.is_dir())
}

fn build_breadcrumbs(path: &std::path::Path) -> Vec<BrowseBreadcrumb> {
    let mut crumbs = Vec::new();
    let mut acc = PathBuf::new();
    let mut pending_prefix: Option<String> = None;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => {
                acc.push(p.as_os_str());
                pending_prefix = Some(p.as_os_str().to_string_lossy().into_owned());
            }
            Component::RootDir => {
                acc.push(Component::RootDir.as_os_str());
                let name = match pending_prefix.take() {
                    Some(prefix) => format!("{prefix}{}", std::path::MAIN_SEPARATOR),
                    None => "/".to_string(),
                };
                crumbs.push(BrowseBreadcrumb {
                    name,
                    path: acc.to_string_lossy().into_owned(),
                });
            }
            Component::Normal(seg) => {
                if let Some(prefix) = pending_prefix.take() {
                    crumbs.push(BrowseBreadcrumb {
                        name: prefix,
                        path: acc.to_string_lossy().into_owned(),
                    });
                }
                acc.push(seg);
                crumbs.push(BrowseBreadcrumb {
                    name: seg.to_string_lossy().into_owned(),
                    path: acc.to_string_lossy().into_owned(),
                });
            }
            Component::CurDir | Component::ParentDir => {}
        }
    }
    if let Some(prefix) = pending_prefix.take() {
        crumbs.push(BrowseBreadcrumb {
            name: prefix,
            path: acc.to_string_lossy().into_owned(),
        });
    }
    crumbs
}

fn browse_directories_sync(
    requested: Option<&str>,
    default_project_root: Option<&std::path::Path>,
    loaded_roots: &HashMap<PathBuf, String>,
    show_hidden: bool,
    max_entries: usize,
) -> Result<BrowseDirsResponse, (StatusCode, String)> {
    let requested_trimmed = requested.map(str::trim).filter(|s| !s.is_empty());
    if let Some(raw) = requested_trimmed {
        if raw.contains('\0') {
            return Err((StatusCode::BAD_REQUEST, "invalid path".into()));
        }
    }
    let home = resolve_home_dir();
    let target = match requested_trimmed {
        Some(raw) => expand_tilde(std::path::Path::new(raw)),
        None => default_project_root
            .and_then(|r| r.parent().map(PathBuf::from))
            .filter(|p| p.is_dir())
            .or_else(|| home.clone())
            .or_else(|| std::env::current_dir().ok().filter(|p| p.is_dir()))
            .unwrap_or_else(|| PathBuf::from("/")),
    };

    let canonical = target.canonicalize().map_err(|err| {
        let status = match err.kind() {
            std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
            std::io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
            _ => StatusCode::BAD_REQUEST,
        };
        let msg = match err.kind() {
            std::io::ErrorKind::NotFound => format!("Directory not found: {}", target.display()),
            std::io::ErrorKind::PermissionDenied => {
                format!("Permission denied: {}", target.display())
            }
            _ => format!("Invalid directory {}: {err}", target.display()),
        };
        (status, msg)
    })?;

    if !canonical.is_dir() {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("Not a directory: {}", canonical.display()),
        ));
    }

    let rd = std::fs::read_dir(&canonical).map_err(|err| {
        let status = match err.kind() {
            std::io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
            std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
            _ => StatusCode::BAD_REQUEST,
        };
        let msg = match err.kind() {
            std::io::ErrorKind::PermissionDenied => {
                format!("Permission denied: {}", canonical.display())
            }
            std::io::ErrorKind::NotFound => {
                format!("Directory not found: {}", canonical.display())
            }
            _ => format!("Failed reading directory {}: {err}", canonical.display()),
        };
        (status, msg)
    })?;

    let mut raw_dirs: Vec<(String, PathBuf, bool)> = Vec::new();
    let mut hidden_count = 0usize;
    let mut scan_truncated = false;
    let mut scanned = 0usize;

    for entry_res in rd {
        if scanned >= MAX_BROWSE_SCAN_RAW {
            scan_truncated = true;
            break;
        }
        scanned += 1;
        let Ok(entry) = entry_res else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let entry_path = entry.path();
        let is_symlink = ft.is_symlink();
        let is_dir = if ft.is_dir() {
            true
        } else if is_symlink {
            std::fs::metadata(&entry_path).is_ok_and(|m| m.is_dir())
        } else {
            false
        };
        if !is_dir {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            hidden_count += 1;
            if !show_hidden {
                continue;
            }
        }
        raw_dirs.push((name, entry_path, is_symlink));
    }

    raw_dirs.sort_by(|a, b| {
        a.0.to_ascii_lowercase()
            .cmp(&b.0.to_ascii_lowercase())
            .then_with(|| a.0.cmp(&b.0))
    });

    let truncated = scan_truncated || raw_dirs.len() > max_entries;
    if raw_dirs.len() > max_entries {
        raw_dirs.truncate(max_entries);
    }

    let entries: Vec<BrowseDirEntry> = raw_dirs
        .into_iter()
        .map(|(name, entry_path, is_symlink)| {
            let is_git_repo = entry_path.join(".git").exists();
            let is_args0_project = entry_path.join(".args0").join("config.toml").is_file();
            let lookup_path = if is_symlink {
                entry_path
                    .canonicalize()
                    .unwrap_or_else(|_| entry_path.clone())
            } else {
                entry_path.clone()
            };
            let loaded_project_id = loaded_roots.get(&lookup_path).cloned();
            BrowseDirEntry {
                name,
                path: entry_path.to_string_lossy().into_owned(),
                is_git_repo,
                is_args0_project,
                is_loaded: loaded_project_id.is_some(),
                loaded_project_id,
                is_symlink,
            }
        })
        .collect();

    let current_loaded_id = loaded_roots.get(&canonical).cloned();
    let parent = canonical
        .parent()
        .map(|p| p.to_string_lossy().into_owned());
    let breadcrumbs = build_breadcrumbs(&canonical);

    Ok(BrowseDirsResponse {
        path: canonical.to_string_lossy().into_owned(),
        parent,
        home: home.map(|p| p.to_string_lossy().into_owned()),
        breadcrumbs,
        is_git_repo: canonical.join(".git").exists(),
        is_args0_project: canonical.join(".args0").join("config.toml").is_file(),
        is_loaded: current_loaded_id.is_some(),
        loaded_project_id: current_loaded_id,
        entries,
        hidden_count,
        truncated,
    })
}

async fn browse_directories(
    State(d): State<DaemonState>,
    Query(query): Query<BrowseDirsQuery>,
) -> Response {
    let (default_root, loaded_roots) = d.browse_snapshot();
    let requested = query.path;
    let show_hidden = query.show_hidden;
    let res = tokio::task::spawn_blocking(move || {
        browse_directories_sync(
            requested.as_deref(),
            default_root.as_deref(),
            &loaded_roots,
            show_hidden,
            MAX_BROWSE_ENTRIES,
        )
    })
    .await;
    match res {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err((status, msg))) => (status, msg).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("browse task failed: {err}"),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct AddProjectRequest {
    path: String,
}

async fn add_project(
    State(d): State<DaemonState>,
    Json(body): Json<AddProjectRequest>,
) -> Response {
    let path = body.path.trim();
    if path.is_empty() {
        return (StatusCode::BAD_REQUEST, "path is required").into_response();
    }
    match d.add_project(PathBuf::from(path), true).await {
        Ok(e) => {
            let view = d.project_views().into_iter().find(|v| v.id == e.id);
            (StatusCode::CREATED, Json(view)).into_response()
        }
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn remove_project(State(d): State<DaemonState>, Path(id): Path<String>) -> Response {
    match d.remove_project(&id).await {
        Ok(Some(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "unknown project").into_response(),
        Err(msg) => (StatusCode::CONFLICT, msg).into_response(),
    }
}

async fn list_devices(State(d): State<DaemonState>) -> Response {
    Json(d.auth().list_devices()).into_response()
}

async fn revoke_device(State(d): State<DaemonState>, Path(id): Path<String>) -> Response {
    match d.auth().revoke_device(&id) {
        Ok(true) => {
            info!(device_id = %id, "Revoked device");
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => (StatusCode::NOT_FOUND, "unknown device").into_response(),
        Err(err) => {
            warn!(error = %err, "failed revoking device");
            (StatusCode::INTERNAL_SERVER_ERROR, "failed to revoke device").into_response()
        }
    }
}

#[derive(Deserialize, Default)]
struct SelfUpdateRequest {
    /// Restart without waiting for idle.
    #[serde(default)]
    now: bool,
}

async fn self_update_status(State(d): State<DaemonState>) -> Response {
    match d.0.cfg.self_update.clone() {
        Some(u) => Json(u.status(&d)).into_response(),
        None => (StatusCode::NOT_FOUND, "self-update not available").into_response(),
    }
}

/// `args0 reload`: admin token only (paired devices can read status but not restart the host).
async fn self_update_request(
    State(d): State<DaemonState>,
    principal: Option<Extension<AuthPrincipal>>,
    body: Option<Json<SelfUpdateRequest>>,
) -> Response {
    if !matches!(principal.as_deref(), Some(AuthPrincipal::AdminToken)) {
        return (StatusCode::FORBIDDEN, "reload requires the admin token").into_response();
    }
    let Some(u) = d.0.cfg.self_update.clone() else {
        return (StatusCode::NOT_FOUND, "self-update not available").into_response();
    };
    let now = body.map(|Json(b)| b.now).unwrap_or(false);
    match u.request(&d, now).await {
        Ok(view) => Json(view).into_response(),
        Err(reason) => (StatusCode::CONFLICT, Json(json!({ "error": reason }))).into_response(),
    }
}

/// `args0 reload --config`: admin token only; reloads user config + every loaded project.
async fn system_config_reload(
    State(d): State<DaemonState>,
    principal: Option<Extension<AuthPrincipal>>,
) -> Response {
    if !matches!(principal.as_deref(), Some(AuthPrincipal::AdminToken)) {
        return (
            StatusCode::FORBIDDEN,
            "system config reload requires the admin token",
        )
            .into_response();
    }
    let report = d.reload_all_configs().await;
    Json(report).into_response()
}

/// `args0 reload --config`: asks the running daemon to reload user & project config files.
pub async fn cli_reload_config(url: Option<String>) -> Result<()> {
    let url = resolve_daemon_url(url)?;
    let token = resolve_cli_token()?;
    let (code, body) =
        daemon_request(&url, "POST", "/api/system/config/reload", &token, None).await?;
    if !(200..300).contains(&code) {
        let v: serde_json::Value = serde_json::from_str(&body).unwrap_or(json!({ "raw": body }));
        let msg = v["error"].as_str().map(str::to_string).unwrap_or(body);
        bail!("daemon at {url} refused ({code}): {msg}");
    }
    let report: DaemonConfigReloadReport =
        serde_json::from_str(&body).context("invalid reload response from daemon")?;
    println!("daemon:      {url}");
    println!("user_config: {}", report.user_config_path);
    if report.self_update_changed {
        println!("self_update: reloaded");
    }
    let mut failed = 0usize;
    for proj in &report.projects {
        if let Some(ref r) = proj.report {
            let summary = if r.changed_sections.is_empty() {
                "no changes".to_string()
            } else {
                r.changed_sections.join(", ")
            };
            println!("project {}: {} ({summary})", proj.id, r.project);
        } else if let Some(ref err) = proj.error {
            failed += 1;
            eprintln!("project {} ({}): ERROR: {err}", proj.id, proj.root);
        }
    }
    if failed > 0 {
        bail!("{failed} project(s) failed to reload config");
    }
    Ok(())
}

/// `args0 reload [--now] [--status]`: asks the running daemon to pick up a newly installed
/// binary (or just prints self-update status).
pub async fn cli_reload(url: Option<String>, now: bool, status_only: bool) -> Result<()> {
    let url = resolve_daemon_url(url)?;
    let token = resolve_cli_token()?;
    let (code, body) = if status_only {
        daemon_request(&url, "GET", "/api/system/update", &token, None).await?
    } else {
        let payload = json!({ "now": now }).to_string();
        daemon_request(&url, "POST", "/api/system/update", &token, Some(&payload)).await?
    };
    let v: serde_json::Value = serde_json::from_str(&body).unwrap_or(json!({ "raw": body }));
    if !(200..300).contains(&code) {
        let msg = v["error"].as_str().map(str::to_string).unwrap_or(body);
        bail!("daemon at {url} refused ({code}): {msg}");
    }
    let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
    println!("daemon:   {url} ({})", s("current_version"));
    println!("binary:   {}", s("exe"));
    println!("mode:     {}", s("mode"));
    if let Some(p) = v["pending"].as_object() {
        let hash = p.get("sha256").and_then(|x| x.as_str()).unwrap_or("?");
        println!(
            "pending:  {} (sha256 {})",
            p.get("version").and_then(|x| x.as_str()).unwrap_or("?"),
            &hash[..hash.len().min(12)]
        );
    }
    if let Some(r) = v["rejected"].as_str() {
        println!("rejected: {r}");
    }
    println!("state:    {}", s("state"));
    for b in v["busy"].as_array().into_iter().flatten() {
        println!("busy:     {}", b.as_str().unwrap_or_default());
    }
    for n in v["notes"].as_array().into_iter().flatten() {
        println!("note:     {}", n.as_str().unwrap_or_default());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Daemon files + CLI helpers (`args0 pair`, `args0 device ...`)
// ---------------------------------------------------------------------------

pub fn daemon_addr_path() -> PathBuf {
    args0_data_base().join("daemon.addr")
}

pub fn devices_path() -> PathBuf {
    args0_data_base().join("devices.toml")
}

pub fn registry_path() -> PathBuf {
    args0_data_base().join("projects.toml")
}

/// Removes `daemon.addr` when dropped (graceful shutdown).
pub struct DaemonAddrGuard(PathBuf);

impl DaemonAddrGuard {
    pub fn write(url: &str) -> Result<Self> {
        let path = daemon_addr_path();
        write_private_file(&path, &format!("{url}\n"))?;
        Ok(Self(path))
    }
}

impl Drop for DaemonAddrGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn resolve_daemon_url(url: Option<String>) -> Result<String> {
    if let Some(u) = url.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        return Ok(u);
    }
    let path = daemon_addr_path();
    let raw = std::fs::read_to_string(&path).with_context(|| {
        format!(
            "no running daemon found ({} missing); start `args0 serve` or pass --url",
            path.display()
        )
    })?;
    Ok(raw.trim().to_string())
}

fn resolve_cli_token() -> Result<String> {
    if let Some(tok) = std::env::var("ARGS0_API_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return Ok(tok);
    }
    let path = args0_data_base().join("api.token");
    read_private_file(&path)?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .with_context(|| {
            format!(
                "no admin token: set ARGS0_API_TOKEN or create {}",
                path.display()
            )
        })
}

/// Minimal HTTP/1.1 request against the local daemon (`http://` only).
async fn daemon_request(
    url: &str,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&str>,
) -> Result<(u16, String)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let host_port = url
        .trim()
        .strip_prefix("http://")
        .context("daemon URL must start with http://")?
        .trim_end_matches('/');
    let mut stream = tokio::net::TcpStream::connect(host_port)
        .await
        .with_context(|| format!("failed connecting to daemon at {url}"))?;
    let body = body.unwrap_or("");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("malformed HTTP response from daemon")?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(500);
    let chunked = head.lines().any(|l| {
        l.to_ascii_lowercase().starts_with("transfer-encoding:")
            && l.to_ascii_lowercase().contains("chunked")
    });
    let body = if chunked {
        crate::mcp::decode_http_chunked(&raw[split + 4..])?
    } else {
        raw[split + 4..].to_vec()
    };
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

/// `args0 pair`: mints a pairing code on the running daemon.
pub async fn cli_pair(url: Option<String>, ttl: u64) -> Result<()> {
    let url = resolve_daemon_url(url)?;
    let token = resolve_cli_token()?;
    let body = json!({ "ttl_secs": ttl }).to_string();
    let (status, resp) =
        daemon_request(&url, "POST", "/api/pair/start", &token, Some(&body)).await?;
    if status != 200 {
        bail!("daemon returned {status}: {resp}");
    }
    let v: serde_json::Value = serde_json::from_str(&resp)?;
    let code = v["code"].as_str().unwrap_or_default();
    let ttl = v["ttl_secs"].as_u64().unwrap_or(ttl);
    println!("Pairing code: {code}");
    println!("Expires in {ttl}s and works once.");
    println!("Open the workbench on the new device and enter the code (or append #pair={code} to its URL).");
    Ok(())
}

/// `args0 device list`.
pub async fn cli_device_list(url: Option<String>) -> Result<()> {
    let devices: Vec<args0_server::auth::DeviceView> = match daemon_cli_target(url).await? {
        Some((url, token)) => {
            let (status, resp) = daemon_request(&url, "GET", "/api/devices", &token, None).await?;
            if status != 200 {
                bail!("daemon returned {status}: {resp}");
            }
            serde_json::from_str(&resp)?
        }
        None => AuthManager::new("", Some(devices_path()))?.list_devices(),
    };
    if devices.is_empty() {
        println!("No paired devices.");
    }
    for d in devices {
        let last = d
            .last_used_at
            .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
            .map(|t| t.to_rfc3339())
            .unwrap_or_else(|| "never".into());
        let created = chrono::DateTime::from_timestamp(d.created_at, 0)
            .map(|t| t.to_rfc3339())
            .unwrap_or_default();
        println!(
            "{}\t{}\tcreated {}\tlast used {}",
            d.id, d.name, created, last
        );
    }
    Ok(())
}

/// `args0 device revoke <id>`.
pub async fn cli_device_revoke(id: String, url: Option<String>) -> Result<()> {
    match daemon_cli_target(url).await? {
        Some((url, token)) => {
            let path = format!("/api/devices/{id}");
            let (status, resp) = daemon_request(&url, "DELETE", &path, &token, None).await?;
            match status {
                204 => println!("Revoked {id}"),
                404 => bail!("unknown device {id}"),
                _ => bail!("daemon returned {status}: {resp}"),
            }
        }
        None => {
            if !AuthManager::new("", Some(devices_path()))?.revoke_device(&id)? {
                bail!("unknown device {id}");
            }
            println!("Revoked {id} (daemon not running; updated devices.toml)");
        }
    }
    Ok(())
}

/// Running-daemon URL + admin token, or `None` (fall back to `devices.toml`) when no daemon
/// is reachable and no explicit `--url` was given.
async fn daemon_cli_target(url: Option<String>) -> Result<Option<(String, String)>> {
    let explicit = url.is_some();
    let url = match resolve_daemon_url(url) {
        Ok(u) => u,
        Err(_) => return Ok(None),
    };
    let reachable = match url.strip_prefix("http://") {
        Some(hp) => tokio::net::TcpStream::connect(hp.trim_end_matches('/'))
            .await
            .is_ok(),
        None => false,
    };
    if !reachable {
        if explicit {
            bail!("daemon at {url} is not reachable");
        }
        return Ok(None);
    }
    Ok(Some((url, resolve_cli_token()?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_path_detection() {
        assert!(is_ws_path("/ws"));
        assert!(is_ws_path("/api/p/proj-0123456789ab/ws"));
        assert!(!is_ws_path("/api/p//ws"));
        assert!(!is_ws_path("/api/p/x/ws/more"));
        assert!(!is_ws_path("/api/ws"));
    }

    #[test]
    fn discovers_projects_one_and_two_levels_deep() {
        let root =
            std::env::temp_dir().join(format!("args0-discover-{}", uuid::Uuid::new_v4().simple()));
        for p in [
            "a",
            "group/b",
            "group/c/deep",
            ".hidden/x",
            "node_modules/y",
        ] {
            std::fs::create_dir_all(root.join(p).join(".args0")).unwrap();
            std::fs::write(root.join(p).join(".args0/config.toml"), "").unwrap();
        }
        std::fs::create_dir_all(root.join("plain")).unwrap();
        let found: Vec<String> = discover_projects(&root)
            .into_iter()
            .map(|p| {
                p.strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(found, vec!["a".to_string(), "group/b".to_string()]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn builds_breadcrumbs_for_root_and_nested_paths() {
        assert_eq!(
            build_breadcrumbs(std::path::Path::new("/")),
            vec![BrowseBreadcrumb {
                name: "/".into(),
                path: "/".into(),
            }]
        );
        assert_eq!(
            build_breadcrumbs(std::path::Path::new("/home/alice/repos")),
            vec![
                BrowseBreadcrumb {
                    name: "/".into(),
                    path: "/".into(),
                },
                BrowseBreadcrumb {
                    name: "home".into(),
                    path: "/home".into(),
                },
                BrowseBreadcrumb {
                    name: "alice".into(),
                    path: "/home/alice".into(),
                },
                BrowseBreadcrumb {
                    name: "repos".into(),
                    path: "/home/alice/repos".into(),
                },
            ]
        );
    }

    #[test]
    fn browse_directories_filters_sorts_marks_and_truncates() {
        let root =
            std::env::temp_dir().join(format!("args0-browse-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();

        // Plain files should be skipped.
        std::fs::write(root.join("notes.txt"), "hello").unwrap();

        // Visible subdirectories with mixed case and markers.
        let beta = root.join("beta");
        std::fs::create_dir_all(beta.join(".args0")).unwrap();
        std::fs::write(beta.join(".args0/config.toml"), "project_name = \"beta\"\n").unwrap();

        let alpha = root.join("Alpha");
        std::fs::create_dir_all(alpha.join(".git")).unwrap();

        // Worktree-style .git file marker.
        let gamma = root.join("gamma");
        std::fs::create_dir_all(&gamma).unwrap();
        std::fs::write(gamma.join(".git"), "gitdir: ../.git/worktrees/gamma\n").unwrap();

        // Hidden directory.
        let hidden = root.join(".hidden-proj");
        std::fs::create_dir_all(&hidden).unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&beta, root.join("link-to-beta")).unwrap();
            std::os::unix::fs::symlink(root.join("notes.txt"), root.join("link-to-file")).unwrap();
            std::os::unix::fs::symlink(root.join("missing-target"), root.join("broken-link"))
                .unwrap();
        }

        let mut loaded = HashMap::new();
        loaded.insert(beta.clone(), "beta-0123456789ab".to_string());

        // Default path falls back to default_project_root.parent().
        let default_resp = browse_directories_sync(
            None,
            Some(&alpha),
            &loaded,
            false,
            MAX_BROWSE_ENTRIES,
        )
        .unwrap();
        assert_eq!(default_resp.path, root.to_string_lossy());
        assert_eq!(default_resp.hidden_count, 1);
        assert!(!default_resp.truncated);

        let names: Vec<&str> = default_resp
            .entries
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        #[cfg(unix)]
        assert_eq!(names, vec!["Alpha", "beta", "gamma", "link-to-beta"]);
        #[cfg(not(unix))]
        assert_eq!(names, vec!["Alpha", "beta", "gamma"]);

        let alpha_entry = default_resp
            .entries
            .iter()
            .find(|e| e.name == "Alpha")
            .unwrap();
        assert!(alpha_entry.is_git_repo);
        assert!(!alpha_entry.is_args0_project);
        assert!(!alpha_entry.is_loaded);

        let beta_entry = default_resp
            .entries
            .iter()
            .find(|e| e.name == "beta")
            .unwrap();
        assert!(!beta_entry.is_git_repo);
        assert!(beta_entry.is_args0_project);
        assert!(beta_entry.is_loaded);
        assert_eq!(
            beta_entry.loaded_project_id.as_deref(),
            Some("beta-0123456789ab")
        );

        let gamma_entry = default_resp
            .entries
            .iter()
            .find(|e| e.name == "gamma")
            .unwrap();
        assert!(gamma_entry.is_git_repo);

        #[cfg(unix)]
        {
            let link_entry = default_resp
                .entries
                .iter()
                .find(|e| e.name == "link-to-beta")
                .unwrap();
            assert!(link_entry.is_symlink);
            assert!(link_entry.is_args0_project);
            assert!(link_entry.is_loaded);
            assert_eq!(
                link_entry.loaded_project_id.as_deref(),
                Some("beta-0123456789ab")
            );
        }

        // show_hidden=true includes dot-directories.
        let hidden_resp = browse_directories_sync(
            Some(root.to_str().unwrap()),
            None,
            &loaded,
            true,
            MAX_BROWSE_ENTRIES,
        )
        .unwrap();
        assert_eq!(hidden_resp.hidden_count, 1);
        assert!(hidden_resp.entries.iter().any(|e| e.name == ".hidden-proj"));

        // Truncation at max_entries.
        let trunc_resp =
            browse_directories_sync(Some(root.to_str().unwrap()), None, &loaded, false, 2)
                .unwrap();
        assert!(trunc_resp.truncated);
        assert_eq!(trunc_resp.entries.len(), 2);

        // Error cases: missing dir -> 404, file -> 400, null byte -> 400.
        let missing = root.join("does-not-exist");
        let err_missing = browse_directories_sync(
            Some(missing.to_str().unwrap()),
            None,
            &loaded,
            false,
            MAX_BROWSE_ENTRIES,
        )
        .unwrap_err();
        assert_eq!(err_missing.0, StatusCode::NOT_FOUND);

        let file_path = root.join("notes.txt");
        let err_file = browse_directories_sync(
            Some(file_path.to_str().unwrap()),
            None,
            &loaded,
            false,
            MAX_BROWSE_ENTRIES,
        )
        .unwrap_err();
        assert_eq!(err_file.0, StatusCode::BAD_REQUEST);

        let err_null = browse_directories_sync(
            Some("bad\0path"),
            None,
            &loaded,
            false,
            MAX_BROWSE_ENTRIES,
        )
        .unwrap_err();
        assert_eq!(err_null.0, StatusCode::BAD_REQUEST);

        let _ = std::fs::remove_dir_all(&root);
    }
}
