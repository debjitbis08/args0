use crate::dispatch::spawn_dispatch;
use crate::state::AppState;
use args0_acp::client::{
    binary_exists, detect_native_cli, probe_provider_catalog, resolve_effective_command,
    AcpAvailability, PermissionDecision, ProviderCatalog,
};
use args0_acp::registry::{
    agent_supported_on_platform, fetch_registry, has_cached_install, install_registry_agent,
    registry_id_to_provider_key, RegistryAgent, RegistryAgentView, RegistryIndex,
};
use args0_acp::worktree::{DiffFileStat, WorktreeInfo};
use args0_core::config::{external_data_dir, AcpCommandSpec, AcpConfig};
use args0_core::models::{AcpProvider, Message, MessageKind, Role, SessionMode};
use args0_core::parser::parse_tokens;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::sync::broadcast;
use tower_http::cors::CorsLayer;

const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const TEST_TIMEOUT: Duration = Duration::from_secs(30);
const INSTALL_PROBE_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Serialize)]
struct HealthResponse {
    ok: bool,
    version: &'static str,
    web_embedded: bool,
    project: String,
    data_dir: String,
    acp: AcpAvailability,
}

#[derive(Deserialize)]
struct SearchParams {
    q: String,
}

#[derive(Deserialize)]
struct DiffsQuery {
    conversation_id: Option<String>,
}

#[derive(Serialize)]
pub struct RolesResponse {
    pub default_role: String,
    pub roles: Vec<Role>,
    pub config_path: String,
}

#[derive(Deserialize)]
pub struct UpdateRolesRequest {
    pub roles: Vec<Role>,
    #[serde(default)]
    pub default_role: Option<String>,
}

#[derive(Deserialize)]
pub struct ProbeRequest {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub config_overrides: HashMap<String, Value>,
}

#[derive(Serialize)]
pub struct ConfiguredAgentView {
    pub provider: String,
    pub display_name: String,
    pub is_builtin: bool,
    pub command: AcpCommandSpec,
    pub available: bool,
    pub native_cli_detected: Option<String>,
    pub catalog: ProviderCatalog,
}

#[derive(Serialize)]
pub struct AgentsOverviewResponse {
    pub auto_approve_permissions: bool,
    pub config_path: String,
    pub agents: Vec<ConfiguredAgentView>,
}

#[derive(Deserialize)]
pub struct UpdateAgentRequest {
    pub provider: String,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub auto_approve_permissions: Option<bool>,
}

#[derive(Deserialize)]
pub struct TestAgentRequest {
    pub provider: String,
}

#[derive(Deserialize, Default)]
pub struct RegistryQuery {
    #[serde(default)]
    pub refresh: bool,
}

#[derive(Serialize)]
pub struct RegistryResponse {
    pub from_network: bool,
    pub warning: Option<String>,
    pub agents: Vec<RegistryAgentView>,
}

#[derive(Deserialize)]
pub struct InstallRegistryRequest {
    pub agent_id: String,
}

#[derive(Serialize)]
pub struct InstallRegistryResponse {
    pub provider_key: String,
    pub catalog: ProviderCatalog,
}

#[derive(Serialize)]
pub struct DiffSummaryItem {
    pub id: i64,
    pub conversation_id: String,
    pub role: Option<String>,
    pub created_at: i64,
    pub diff_blob: String,
    pub worktree: Option<String>,
    pub base_commit: Option<String>,
    pub files: Vec<DiffFileStat>,
    pub additions: u64,
    pub deletions: u64,
}

#[derive(Serialize)]
pub struct MessageDiffResponse {
    pub message_id: i64,
    pub role: Option<String>,
    pub created_at: i64,
    pub diff_blob: String,
    pub worktree: Option<String>,
    pub base_commit: Option<String>,
    pub files: Vec<DiffFileStat>,
    pub additions: u64,
    pub deletions: u64,
    pub unified_diff: String,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientEvent {
    PostNote {
        conversation_id: String,
        content: String,
    },
    Dispatch {
        conversation_id: String,
        content: String,
        #[serde(default)]
        mode: Option<SessionMode>,
    },
    CancelRun {
        run_id: String,
    },
    RespondPermission {
        request_id: String,
        #[serde(default)]
        option_id: Option<String>,
        #[serde(default)]
        cancel: bool,
    },
    ResetSession {
        conversation_id: String,
        role: String,
    },
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/search", get(search))
        .route("/api/blobs/{hash}", get(get_blob))
        .route("/api/diffs", get(list_diffs))
        .route("/api/messages/{id}/diff", get(get_message_diff))
        .route("/api/worktrees", get(list_worktrees))
        .route("/api/roles", get(get_roles).put(update_roles))
        .route("/api/acp/catalogs", get(list_catalogs))
        .route("/api/acp/probe", post(probe_catalogs))
        .route("/api/acp/agents", get(get_agents).put(update_agent))
        .route("/api/acp/agents/{provider}", delete(delete_agent))
        .route("/api/acp/test", post(test_agent))
        .route("/api/acp/registry", get(get_registry))
        .route("/api/acp/registry/install", post(install_registry))
        .route("/ws", get(ws_handler))
        .layer(CorsLayer::permissive())
        .with_state(state)
}

async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    let cfg = state.config_snapshot();
    Json(HealthResponse {
        ok: true,
        version: env!("CARGO_PKG_VERSION"),
        web_embedded: crate::web_assets::has_embedded_web(),
        project: cfg.project_name,
        data_dir: external_data_dir(&state.project_root)
            .to_string_lossy()
            .into_owned(),
        acp: state.acp_availability(),
    })
}

async fn search(
    State(state): State<AppState>,
    Query(params): Query<SearchParams>,
) -> Json<Vec<Message>> {
    let hits = state
        .store
        .search_messages(&params.q, 50)
        .unwrap_or_default();
    Json(hits)
}

async fn get_roles(State(state): State<AppState>) -> Json<RolesResponse> {
    let cfg = state.config_snapshot();
    Json(RolesResponse {
        default_role: cfg.default_role,
        roles: cfg.roles,
        config_path: state
            .project_root
            .join(".args0")
            .join("config.toml")
            .to_string_lossy()
            .into_owned(),
    })
}

async fn update_roles(
    State(state): State<AppState>,
    Json(req): Json<UpdateRolesRequest>,
) -> impl IntoResponse {
    if req.roles.is_empty() {
        return (StatusCode::BAD_REQUEST, "roles list cannot be empty").into_response();
    }

    let mut normalized = Vec::with_capacity(req.roles.len());
    let mut seen = HashSet::new();
    for mut role in req.roles {
        let trimmed = role.name.trim().to_string();
        if trimmed.is_empty() {
            return (StatusCode::BAD_REQUEST, "role name cannot be empty").into_response();
        }
        let lower = trimmed.to_ascii_lowercase();
        if !seen.insert(lower) {
            return (
                StatusCode::BAD_REQUEST,
                format!("duplicate role name `{trimmed}`"),
            )
                .into_response();
        }
        role.name = trimmed;
        role.model = normalize_opt_str(role.model);
        role.thinking_level = normalize_opt_str(role.thinking_level);
        role.agent_mode = normalize_opt_str(role.agent_mode);
        normalized.push(role);
    }

    let (cfg_to_save, reset_names) = {
        let mut cfg = state.config.write().unwrap();
        let old_roles = cfg.roles.clone();
        let mut to_reset = Vec::new();
        for old in &old_roles {
            let new_match = normalized
                .iter()
                .find(|r| r.name.eq_ignore_ascii_case(&old.name));
            match new_match {
                None => to_reset.push(old.name.clone()),
                Some(new_r) if new_r != old => to_reset.push(old.name.clone()),
                _ => {}
            }
        }
        for new_r in &normalized {
            if !old_roles
                .iter()
                .any(|old| old.name.eq_ignore_ascii_case(&new_r.name))
            {
                to_reset.push(new_r.name.clone());
            }
        }

        let requested_default = req
            .default_role
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|wanted| {
                normalized
                    .iter()
                    .find(|r| r.name.eq_ignore_ascii_case(wanted))
                    .map(|r| r.name.clone())
            });
        let kept_default = normalized
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case(&cfg.default_role))
            .map(|r| r.name.clone());
        let next_default = requested_default
            .or(kept_default)
            .unwrap_or_else(|| normalized[0].name.clone());

        cfg.roles = normalized;
        cfg.default_role = next_default;
        (cfg.clone(), to_reset)
    };

    let config_path = match cfg_to_save.save(&state.project_root) {
        Ok(p) => p,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed saving config.toml: {err}"),
            )
                .into_response();
        }
    };

    for role_name in reset_names {
        state.sessions.reset_all_sessions_for_role(&role_name).await;
        let _ = state.store.delete_agent_sessions_for_role(&role_name);
    }

    state.broadcast_json(&serde_json::json!({
        "type": "roles_updated",
        "roles": cfg_to_save.roles,
        "default_role": cfg_to_save.default_role,
    }));

    Json(RolesResponse {
        default_role: cfg_to_save.default_role,
        roles: cfg_to_save.roles,
        config_path: config_path.to_string_lossy().into_owned(),
    })
    .into_response()
}

async fn list_catalogs(State(state): State<AppState>) -> Json<Vec<ProviderCatalog>> {
    Json(state.snapshot_catalogs())
}

async fn probe_catalogs(
    State(state): State<AppState>,
    Json(req): Json<ProbeRequest>,
) -> impl IntoResponse {
    let cfg = state.config_snapshot();
    let targets = match req.provider.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => match resolve_provider_spec(&cfg.acp, name) {
            Some(spec) => vec![(name.to_string(), spec)],
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    format!("Unknown ACP provider `{name}`"),
                )
                    .into_response();
            }
        },
        None => collect_configured_providers(&cfg.acp),
    };

    let persist_base = req.config_overrides.is_empty();
    if persist_base {
        let mut map = state.provider_catalogs.lock().unwrap();
        for (name, spec) in &targets {
            let entry = map
                .entry(name.clone())
                .or_insert_with(|| ProviderCatalog::unprobed(name, &spec.program, true));
            entry.probing = true;
        }
    }

    let mut handles = Vec::with_capacity(targets.len());
    for (name, spec) in targets {
        let cwd = state.project_root.clone();
        let overrides = req.config_overrides.clone();
        handles.push(tokio::spawn(async move {
            probe_provider_catalog(&name, &spec, &cwd, &overrides, PROBE_TIMEOUT).await
        }));
    }

    let mut results = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(cat) = h.await {
            if persist_base {
                state.set_catalog(cat.clone());
                state.broadcast_json(&serde_json::json!({
                    "type": "provider_catalog",
                    "catalog": cat,
                }));
            }
            results.push(cat);
        }
    }

    Json(results).into_response()
}

async fn get_agents(State(state): State<AppState>) -> Json<AgentsOverviewResponse> {
    let cfg = state.config_snapshot();
    let catalogs_map = state.provider_catalogs.lock().unwrap().clone();
    let mut agents = Vec::new();

    for (key, spec) in collect_configured_providers(&cfg.acp) {
        let available = binary_exists(&spec.program);
        let catalog = catalogs_map
            .get(&key)
            .cloned()
            .unwrap_or_else(|| ProviderCatalog::unprobed(&key, &spec.program, available));
        agents.push(ConfiguredAgentView {
            display_name: provider_display_name(&key),
            is_builtin: is_builtin_provider(&key),
            native_cli_detected: detect_native_cli(&key),
            available,
            command: spec,
            catalog,
            provider: key,
        });
    }

    Json(AgentsOverviewResponse {
        auto_approve_permissions: cfg.acp.auto_approve_permissions,
        config_path: state
            .project_root
            .join(".args0")
            .join("config.toml")
            .to_string_lossy()
            .into_owned(),
        agents,
    })
}

async fn update_agent(
    State(state): State<AppState>,
    Json(req): Json<UpdateAgentRequest>,
) -> impl IntoResponse {
    let provider = req.provider.trim().to_string();
    let program = req.program.trim().to_string();
    if provider.is_empty() || program.is_empty() {
        return (StatusCode::BAD_REQUEST, "provider and program cannot be empty").into_response();
    }
    if provider.contains('/') || provider.chars().any(char::is_whitespace) {
        return (
            StatusCode::BAD_REQUEST,
            "provider name cannot contain spaces or slashes",
        )
            .into_response();
    }

    let spec = AcpCommandSpec {
        program: program.clone(),
        args: req
            .args
            .into_iter()
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
            .collect(),
        env: req.env,
    };

    let cfg_to_save = {
        let mut cfg = state.config.write().unwrap();
        set_provider_spec(&mut cfg.acp, &provider, spec.clone());
        if let Some(auto) = req.auto_approve_permissions {
            cfg.acp.auto_approve_permissions = auto;
        }
        cfg.clone()
    };

    if let Err(err) = cfg_to_save.save(&state.project_root) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed saving config.toml: {err}"),
        )
            .into_response();
    }

    let effective = resolve_provider_spec(&cfg_to_save.acp, &provider).unwrap_or(spec);
    let available = binary_exists(&effective.program);
    let catalog = ProviderCatalog::unprobed(&provider, &effective.program, available);
    state.set_catalog(catalog.clone());
    state.sessions.reset_all_sessions().await;

    state.broadcast_json(&serde_json::json!({
        "type": "acp_updated",
        "acp": state.acp_availability(),
        "catalog": catalog,
    }));

    Json(ConfiguredAgentView {
        display_name: provider_display_name(&provider),
        is_builtin: is_builtin_provider(&provider),
        native_cli_detected: detect_native_cli(&provider),
        available,
        command: effective,
        catalog,
        provider,
    })
    .into_response()
}

async fn delete_agent(
    State(state): State<AppState>,
    Path(provider): Path<String>,
) -> impl IntoResponse {
    if is_builtin_provider(&provider) {
        return (StatusCode::BAD_REQUEST, "Built-in agents cannot be deleted").into_response();
    }
    let cfg_to_save = {
        let mut cfg = state.config.write().unwrap();
        if cfg.acp.custom.remove(&provider).is_none() {
            return (StatusCode::NOT_FOUND, "Custom agent not found").into_response();
        }
        cfg.clone()
    };

    if let Err(err) = cfg_to_save.save(&state.project_root) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed saving config.toml: {err}"),
        )
            .into_response();
    }

    state.remove_catalog(&provider);
    state.sessions.reset_all_sessions().await;
    state.broadcast_json(&serde_json::json!({
        "type": "acp_updated",
        "acp": state.acp_availability(),
        "removed_provider": provider,
    }));

    StatusCode::NO_CONTENT.into_response()
}

async fn test_agent(
    State(state): State<AppState>,
    Json(req): Json<TestAgentRequest>,
) -> impl IntoResponse {
    let provider = req.provider.trim().to_string();
    let cfg = state.config_snapshot();
    let Some(spec) = resolve_provider_spec(&cfg.acp, &provider) else {
        return (
            StatusCode::BAD_REQUEST,
            format!("Unknown ACP provider `{provider}`"),
        )
            .into_response();
    };

    {
        let mut map = state.provider_catalogs.lock().unwrap();
        let entry = map
            .entry(provider.clone())
            .or_insert_with(|| ProviderCatalog::unprobed(&provider, &spec.program, true));
        entry.probing = true;
    }

    let cat = probe_provider_catalog(
        &provider,
        &spec,
        &state.project_root,
        &HashMap::new(),
        TEST_TIMEOUT,
    )
    .await;
    state.set_catalog(cat.clone());
    state.broadcast_json(&serde_json::json!({
        "type": "acp_updated",
        "acp": state.acp_availability(),
        "catalog": cat,
    }));

    Json(cat).into_response()
}

async fn get_registry(
    State(state): State<AppState>,
    Query(query): Query<RegistryQuery>,
) -> Json<RegistryResponse> {
    let (index, from_network, warning) = load_or_fetch_registry(&state, query.refresh).await;
    let cfg = state.config_snapshot();
    let catalogs = state.provider_catalogs.lock().unwrap().clone();
    let agents_dir = &state.agents_dir;

    let agents = index
        .agents
        .iter()
        .map(|a| {
            let provider_key = registry_id_to_provider_key(&a.id);
            let spec_available = resolve_provider_spec(&cfg.acp, &provider_key)
                .is_some_and(|s| binary_exists(&s.program));
            let installed = has_cached_install(a, agents_dir) || spec_available;
            let connected = catalogs
                .get(&provider_key)
                .is_some_and(|c| c.probed && c.available && c.error.is_none());
            RegistryAgentView {
                id: a.id.clone(),
                provider_key,
                name: a.name.clone(),
                version: a.version.clone(),
                description: a.description.clone(),
                repository: a.repository.clone(),
                supported_on_platform: agent_supported_on_platform(a),
                installed,
                connected,
            }
        })
        .collect();

    Json(RegistryResponse {
        from_network,
        warning,
        agents,
    })
}

async fn install_registry(
    State(state): State<AppState>,
    Json(req): Json<InstallRegistryRequest>,
) -> impl IntoResponse {
    let agent = find_registry_agent(&state, &req.agent_id).await;
    let Some(agent) = agent else {
        return (
            StatusCode::NOT_FOUND,
            format!("Registry agent `{}` not found", req.agent_id),
        )
            .into_response();
    };

    let spec = match install_registry_agent(&agent, &state.agents_dir).await {
        Ok(s) => s,
        Err(err) => {
            return (StatusCode::BAD_REQUEST, err.to_string()).into_response();
        }
    };

    let provider_key = registry_id_to_provider_key(&agent.id);
    let cfg_to_save = {
        let mut cfg = state.config.write().unwrap();
        set_provider_spec(&mut cfg.acp, &provider_key, spec.clone());
        cfg.clone()
    };

    if let Err(err) = cfg_to_save.save(&state.project_root) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed saving config.toml: {err}"),
        )
            .into_response();
    }

    let cat = probe_provider_catalog(
        &provider_key,
        &spec,
        &state.project_root,
        &HashMap::new(),
        INSTALL_PROBE_TIMEOUT,
    )
    .await;
    state.set_catalog(cat.clone());
    state.sessions.reset_all_sessions().await;
    state.broadcast_json(&serde_json::json!({
        "type": "acp_updated",
        "acp": state.acp_availability(),
        "catalog": cat,
    }));

    Json(InstallRegistryResponse {
        provider_key,
        catalog: cat,
    })
    .into_response()
}

async fn load_or_fetch_registry(
    state: &AppState,
    force_refresh: bool,
) -> (RegistryIndex, bool, Option<String>) {
    if !force_refresh {
        if let Some(cached) = state.registry_cache.lock().unwrap().clone() {
            return cached;
        }
    }
    let fetched = fetch_registry(&state.registry_url, &state.agents_dir).await;
    *state.registry_cache.lock().unwrap() = Some(fetched.clone());
    fetched
}

async fn find_registry_agent(state: &AppState, agent_id: &str) -> Option<RegistryAgent> {
    let (idx, _, _) = load_or_fetch_registry(state, false).await;
    if let Some(found) = idx
        .agents
        .into_iter()
        .find(|a| a.id.eq_ignore_ascii_case(agent_id))
    {
        return Some(found);
    }
    let (idx_fresh, _, _) = load_or_fetch_registry(state, true).await;
    idx_fresh
        .agents
        .into_iter()
        .find(|a| a.id.eq_ignore_ascii_case(agent_id))
}

fn set_provider_spec(acp: &mut AcpConfig, provider: &str, spec: AcpCommandSpec) {
    match provider {
        "agy" => acp.agy = spec,
        "claude-code" => acp.claude_code = spec,
        "codex" => acp.codex = spec,
        other => {
            acp.custom.insert(other.to_string(), spec);
        }
    }
}

fn is_builtin_provider(provider: &str) -> bool {
    matches!(provider, "agy" | "claude-code" | "codex")
}

fn provider_display_name(provider: &str) -> String {
    match provider {
        "agy" => "Antigravity".into(),
        "claude-code" => "Claude Code".into(),
        "codex" => "Codex".into(),
        other => other.to_string(),
    }
}

pub fn collect_configured_providers(acp: &AcpConfig) -> Vec<(String, AcpCommandSpec)> {
    let claude_spec =
        resolve_effective_command(acp, &AcpProvider::ClaudeCode).unwrap_or_else(|| acp.claude_code.clone());
    let mut out = vec![
        ("agy".to_string(), acp.agy.clone()),
        ("claude-code".to_string(), claude_spec),
        ("codex".to_string(), acp.codex.clone()),
    ];
    let mut custom_keys: Vec<&String> = acp.custom.keys().collect();
    custom_keys.sort();
    for k in custom_keys {
        if let Some(spec) = acp.custom.get(k) {
            out.push((k.clone(), spec.clone()));
        }
    }
    out
}

pub fn resolve_provider_spec(acp: &AcpConfig, provider_name: &str) -> Option<AcpCommandSpec> {
    match provider_name {
        "agy" => Some(acp.agy.clone()),
        "claude-code" => resolve_effective_command(acp, &AcpProvider::ClaudeCode),
        "codex" => Some(acp.codex.clone()),
        other => acp.custom.get(other).cloned(),
    }
}

fn normalize_opt_str(val: Option<String>) -> Option<String> {
    val.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

async fn get_blob(State(state): State<AppState>, Path(hash): Path<String>) -> impl IntoResponse {
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return (StatusCode::BAD_REQUEST, "invalid blob hash").into_response();
    }
    match state.blobs.get(&hash) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                text,
            )
                .into_response()
        }
        Err(_) => (StatusCode::NOT_FOUND, "blob not found").into_response(),
    }
}

async fn list_diffs(
    State(state): State<AppState>,
    Query(query): Query<DiffsQuery>,
) -> Json<Vec<DiffSummaryItem>> {
    let msgs = state
        .store
        .list_messages_with_diffs(query.conversation_id.as_deref(), 100)
        .unwrap_or_default();
    let items = msgs
        .into_iter()
        .filter_map(|m| {
            let diff_blob = m.diff_blob.clone()?;
            let (worktree, base_commit, files, additions, deletions) = extract_diff_meta(&m);
            Some(DiffSummaryItem {
                id: m.id,
                conversation_id: m.conversation_id,
                role: m.role,
                created_at: m.created_at,
                diff_blob,
                worktree,
                base_commit,
                files,
                additions,
                deletions,
            })
        })
        .collect();
    Json(items)
}

async fn get_message_diff(State(state): State<AppState>, Path(id): Path<i64>) -> impl IntoResponse {
    let Ok(Some(msg)) = state.store.get_message(id) else {
        return (StatusCode::NOT_FOUND, "message not found").into_response();
    };
    let Some(ref diff_blob) = msg.diff_blob else {
        return (StatusCode::NOT_FOUND, "message has no diff").into_response();
    };
    let Ok(bytes) = state.blobs.get(diff_blob) else {
        return (StatusCode::NOT_FOUND, "diff blob missing").into_response();
    };
    let unified_diff = String::from_utf8_lossy(&bytes).into_owned();
    let (worktree, base_commit, files, additions, deletions) = extract_diff_meta(&msg);

    Json(MessageDiffResponse {
        message_id: msg.id,
        role: msg.role,
        created_at: msg.created_at,
        diff_blob: diff_blob.clone(),
        worktree,
        base_commit,
        files,
        additions,
        deletions,
        unified_diff,
    })
    .into_response()
}

async fn list_worktrees(State(state): State<AppState>) -> Json<Vec<WorktreeInfo>> {
    let wts = state.worktrees.list_worktrees().await.unwrap_or_default();
    Json(wts)
}

fn extract_diff_meta(
    msg: &Message,
) -> (
    Option<String>,
    Option<String>,
    Vec<DiffFileStat>,
    u64,
    u64,
) {
    let worktree = msg
        .meta
        .get("worktree")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let base_commit = msg
        .meta
        .get("base_commit")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let files = msg
        .meta
        .get("diff_files")
        .and_then(|v| serde_json::from_value::<Vec<DiffFileStat>>(v.clone()).ok())
        .unwrap_or_default();
    let additions = msg
        .meta
        .get("diff_additions")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let deletions = msg
        .meta
        .get("diff_deletions")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    (worktree, base_commit, files, additions, deletions)
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<AppState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: AppState) {
    let cfg = state.config_snapshot();
    let snapshot = serde_json::json!({
        "type": "snapshot",
        "project": cfg.project_name,
        "git_policy": cfg.git_policy,
        "default_role": cfg.default_role,
        "config_path": state.project_root.join(".args0").join("config.toml").to_string_lossy(),
        "roles": cfg.roles,
        "acp": state.acp_availability(),
        "provider_catalogs": state.snapshot_catalogs(),
        "conversations": state.store.list_conversations().unwrap_or_default(),
        "messages": state.store.list_messages(None, 200).unwrap_or_default(),
        "active_runs": state.snapshot_active_runs(),
        "pending_permissions": state.snapshot_pending_permissions(),
    });
    if socket
        .send(WsMessage::Text(snapshot.to_string().into()))
        .await
        .is_err()
    {
        return;
    }

    let mut rx = state.tx.subscribe();
    loop {
        tokio::select! {
            recv = rx.recv() => {
                match recv {
                    Ok(broadcast_msg) => {
                        if socket.send(WsMessage::Text(broadcast_msg.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "WebSocket subscriber lagged behind stream");
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            Some(Ok(msg)) = socket.recv() => {
                if let WsMessage::Text(txt) = msg {
                    if let Ok(evt) = serde_json::from_str::<ClientEvent>(&txt) {
                        handle_client_event(evt, &state).await;
                    }
                } else if matches!(msg, WsMessage::Close(_)) {
                    break;
                }
            }
            else => break,
        }
    }
}

async fn handle_client_event(evt: ClientEvent, state: &AppState) {
    match evt {
        ClientEvent::PostNote {
            conversation_id,
            content,
        } => {
            let parsed = parse_tokens(&content);
            if let Ok(msg) = state.store.insert_message(
                &conversation_id,
                MessageKind::Note,
                None,
                &content,
                &parsed.refs,
                None,
                None,
                None,
                &HashMap::new(),
            ) {
                state.broadcast_json(&serde_json::json!({
                    "type": "message",
                    "message": msg,
                }));
            }
        }
        ClientEvent::Dispatch {
            conversation_id,
            content,
            mode,
        } => {
            spawn_dispatch(state.clone(), conversation_id, content, mode);
        }
        ClientEvent::CancelRun { run_id } => {
            let cancel_tx = state
                .active_runs
                .lock()
                .unwrap()
                .get(&run_id)
                .map(|r| r.cancel_tx.clone());
            if let Some(tx) = cancel_tx {
                let _ = tx.send(true);
            }
        }
        ClientEvent::RespondPermission {
            request_id,
            option_id,
            cancel,
        } => {
            let entry = state.pending_permissions.lock().unwrap().remove(&request_id);
            if let Some(entry) = entry {
                let run_id = entry.view.run_id.clone();
                let decision = if cancel {
                    PermissionDecision::Cancelled
                } else if let Some(oid) = option_id {
                    PermissionDecision::Selected { option_id: oid }
                } else {
                    PermissionDecision::Cancelled
                };
                let _ = entry.tx.send(decision);
                state.broadcast_json(&serde_json::json!({
                    "type": "permission_resolved",
                    "request_id": request_id,
                    "run_id": run_id,
                }));
            }
        }
        ClientEvent::ResetSession {
            conversation_id,
            role,
        } => {
            state.sessions.reset_session(&conversation_id, &role).await;
            let _ = state.store.delete_agent_session(&conversation_id, &role);
            state.broadcast_json(&serde_json::json!({
                "type": "session_reset",
                "conversation_id": conversation_id,
                "role": role,
            }));
        }
    }
}
