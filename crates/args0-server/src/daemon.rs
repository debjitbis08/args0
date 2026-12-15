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
use args0_core::config::{args0_data_base, expand_tilde, external_data_dir, ProjectConfig};
use args0_core::models::WorkspaceProfile;
use args0_server::auth::{
    read_private_file, write_private_file, AuthManager, AuthPrincipal, PairError, WsRevoke,
};
use args0_server::http_security::request_looks_remote;
use args0_server::preview::PreviewTargetResolver;
use args0_store::blobs::BlobStore;
use args0_store::db::Store;
use axum::extract::connect_info::ConnectInfo;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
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
        let config = ProjectConfig::load_or_default(&project_root)?;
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
        state
            .services
            .set_preview_origin(cfg.preview_origin.clone());
        state
            .services
            .add_credential_env_names(cfg.credential_env_names.clone());
        let backup_scheduler = state.backups.spawn_scheduler(state.clone(), None);
        crate::spawn_startup_catalog_probe(state.clone());
        let router = api::project_router(state.clone());
        Ok(ProjectEntry {
            id,
            root: project_root,
            state,
            router,
            backup_scheduler,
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
        entry.state.services.shutdown_all().await;
        if let Some(reg) = &self.0.cfg.registry_path {
            if let Err(err) = update_registry(reg, |list| list.retain(|p| p.path != entry.root)) {
                warn!(error = %err, "failed updating projects registry");
            }
        }
        info!(project_id = %id, "Unloaded project");
        Ok(Some(()))
    }

    /// Stops every project's supervised services.
    pub async fn shutdown_all(&self) {
        let entries: Vec<_> = self.0.projects.read().unwrap().values().cloned().collect();
        for e in entries {
            e.state.services.shutdown_all().await;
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
        || path == "/api/ws-ticket";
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
        .route("/api/projects/{project_id}", delete(remove_project))
        .route("/api/devices", get(list_devices))
        .route("/api/devices/{id}", delete(revoke_device))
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
}
