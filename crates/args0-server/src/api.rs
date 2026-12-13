use crate::backup::BackupStatusView;
use crate::dispatch::spawn_dispatch;
use crate::kernel::{
    CreateForkRequest, KernelExecRequest, KernelStartRequest, PromoteBindingsRequest,
    RecordCellRequest,
};
use crate::state::AppState;
use args0_acp::client::{
    binary_exists, detect_native_cli, probe_provider_catalog, resolve_effective_command,
    AcpAvailability, PermissionDecision, ProviderCatalog,
};
use args0_acp::files::{
    list_files, read_file_preview, read_file_raw, resolve_safe_path, FileContentResponse,
    FileListResponse,
};
use args0_acp::registry::{
    agent_supported_on_platform, fetch_registry, has_cached_install, install_registry_agent,
    registry_id_to_provider_key, RegistryAgent, RegistryAgentView, RegistryIndex,
};
use args0_acp::worktree::{
    CommitResult, DiffFileStat, PromoteMode, PromoteResult, WorktreeInfo, WorktreeStatusDetail,
};
use args0_core::config::{external_data_dir, AcpCommandSpec, AcpConfig};
use args0_core::models::{
    AcpProvider, ArtifactManifest, Conversation, Message, MessageKind, Role, SessionMode, Verdict,
    VerdictKind,
};
use args0_core::parser::parse_tokens;
use args0_store::artifacts::{ArtifactSummary, LinkMode};
use args0_store::backup::{
    delete_backup_file, list_backups, validate_backup_filename, verify_backup_file, BackupSnapshot,
};
use args0_store::db::{LedgerCounts, SearchFilter, SearchHit};
use args0_store::remote::RemoteTarget;
use axum::body::Body;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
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
    pub committed_sha: Option<String>,
    pub promoted_commit: Option<String>,
    pub verdict_summary: Option<VerdictKind>,
}

#[derive(Deserialize)]
struct MessagesQuery {
    conversation_id: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct CreateConversationRequest {
    #[serde(default)]
    id: Option<String>,
    title: String,
}

#[derive(Deserialize)]
struct RenameConversationRequest {
    title: String,
}

#[derive(Deserialize, Default)]
struct LedgerQuery {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    verdict: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default)]
    has_diff: Option<bool>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Serialize)]
struct LedgerResponse {
    hits: Vec<SearchHit>,
    counts: LedgerCounts,
}

fn default_conv_id() -> String {
    "main".to_string()
}

#[derive(Deserialize)]
struct CreateLedgerRequest {
    #[serde(default = "default_conv_id")]
    conversation_id: String,
    kind: MessageKind,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    title: Option<String>,
    content: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    refs: Vec<i64>,
    #[serde(default)]
    verdict: Option<Verdict>,
    #[serde(default)]
    meta: HashMap<String, Value>,
}

#[derive(Deserialize)]
struct UpdateLedgerRequest {
    #[serde(default)]
    kind: Option<MessageKind>,
    #[serde(default)]
    title: Option<String>,
    content: String,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    refs: Option<Vec<i64>>,
    #[serde(default)]
    verdict: Option<Verdict>,
    #[serde(default)]
    clear_verdict: bool,
    #[serde(default)]
    meta: Option<HashMap<String, Value>>,
}

#[derive(Deserialize)]
struct UpdateVerdictRequest {
    verdict: Option<Verdict>,
}

#[derive(Deserialize, Default)]
struct FilesListQuery {
    #[serde(default)]
    worktree: Option<String>,
    #[serde(default)]
    dir: Option<String>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct FilePathQuery {
    path: String,
    #[serde(default)]
    worktree: Option<String>,
}

#[derive(Serialize)]
struct WorktreeStatusResponse {
    #[serde(flatten)]
    detail: WorktreeStatusDetail,
    diff_message_ids: Vec<i64>,
    verdicts: Vec<Message>,
    has_confirmed_verdict: bool,
}

#[derive(Deserialize)]
struct CommitWorktreeRequest {
    message: String,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    allow_outside_allowed: bool,
    #[serde(default)]
    source_message_ids: Vec<i64>,
}

#[derive(Deserialize)]
struct PromoteWorktreeRequest {
    mode: PromoteMode,
    #[serde(default)]
    target_branch: Option<String>,
    #[serde(default)]
    message: String,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    allow_outside_allowed: bool,
    #[serde(default = "default_conv_id")]
    conversation_id: String,
    #[serde(default)]
    source_message_ids: Vec<i64>,
}

#[derive(Deserialize, Default)]
struct DiscardWorktreeRequest {
    #[serde(default)]
    reset_to_repo_head: bool,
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
        .route(
            "/api/conversations",
            get(list_conversations_api).post(create_conversation_api),
        )
        .route(
            "/api/conversations/{id}",
            patch(rename_conversation_api).delete(delete_conversation_api),
        )
        .route("/api/messages", get(list_messages_api))
        .route("/api/messages/{id}/diff", get(get_message_diff))
        .route("/api/messages/{id}/verdict", put(update_message_verdict))
        .route("/api/ledger", get(query_ledger).post(create_ledger_entry))
        .route(
            "/api/ledger/{id}",
            put(update_ledger_entry).delete(delete_ledger_entry),
        )
        .route("/api/files", get(get_files))
        .route("/api/files/content", get(get_file_content))
        .route("/api/files/raw", get(get_file_raw))
        .route("/api/blobs/{hash}", get(get_blob))
        .route("/api/diffs", get(list_diffs))
        .route("/api/worktrees", get(list_worktrees))
        .route("/api/worktrees/{slug}/status", get(get_worktree_status))
        .route("/api/worktrees/{slug}/commit", post(commit_worktree_api))
        .route("/api/worktrees/{slug}/promote", post(promote_worktree_api))
        .route("/api/worktrees/{slug}/discard", post(discard_worktree_api))
        .route("/api/roles", get(get_roles).put(update_roles))
        .route("/api/acp/catalogs", get(list_catalogs))
        .route("/api/acp/probe", post(probe_catalogs))
        .route("/api/acp/agents", get(get_agents).put(update_agent))
        .route("/api/acp/agents/{provider}", delete(delete_agent))
        .route("/api/acp/test", post(test_agent))
        .route("/api/acp/registry", get(get_registry))
        .route("/api/acp/registry/install", post(install_registry))
        .route("/api/kernel/status", get(kernel_status_api))
        .route("/api/kernel/start", post(kernel_start_api))
        .route("/api/kernel/restart", post(kernel_restart_api))
        .route("/api/kernel/stop", post(kernel_stop_api))
        .route("/api/kernel/exec", post(kernel_exec_api))
        .route("/api/kernel/forks", post(kernel_create_fork_api))
        .route("/api/kernel/forks/{fork_id}", delete(kernel_close_fork_api))
        .route(
            "/api/kernel/forks/{fork_id}/promote",
            post(kernel_promote_api),
        )
        .route("/api/kernel/inspect", get(kernel_inspect_api))
        .route(
            "/api/kernel/cells/{cell_id}/record",
            post(kernel_record_cell_api),
        )
        .route("/api/artifacts", get(list_artifacts_api))
        .route("/api/artifacts/config", put(update_artifacts_config_api))
        .route("/api/artifacts/seal", post(seal_artifact_api))
        .route("/api/artifacts/pull", post(pull_artifact_api))
        .route("/api/artifacts/gc", post(gc_artifacts_api))
        .route("/api/artifacts/{id}", get(get_artifact_api))
        .route("/api/artifacts/{id}/verify", post(verify_artifact_api))
        .route("/api/artifacts/{id}/link", post(link_artifact_api))
        .route("/api/artifacts/{id}/push", post(push_artifact_api))
        .route("/api/backups", get(list_backups_api))
        .route("/api/backups/run", post(run_backup_api))
        .route("/api/backups/verify", post(verify_backup_api))
        .route("/api/backups/config", put(update_backup_config_api))
        .route("/api/backups/{filename}", delete(delete_backup_api))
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
            let committed_sha = m
                .meta
                .get("committed_sha")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let promoted_commit = m
                .meta
                .get("promoted_commit")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let verdict_summary = state
                .store
                .find_verdicts_referencing(&[m.id], 1)
                .ok()
                .and_then(|v| v.into_iter().next())
                .and_then(|vm| vm.verdict.map(|v| v.verdict));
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
                committed_sha,
                promoted_commit,
                verdict_summary,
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

async fn list_conversations_api(State(state): State<AppState>) -> Json<Vec<Conversation>> {
    Json(state.store.list_conversations().unwrap_or_default())
}

async fn create_conversation_api(
    State(state): State<AppState>,
    Json(req): Json<CreateConversationRequest>,
) -> impl IntoResponse {
    match state
        .store
        .create_conversation(req.id.as_deref(), &req.title)
    {
        Ok(conv) => {
            let conversations = state.store.list_conversations().unwrap_or_default();
            state.broadcast_json(&serde_json::json!({
                "type": "conversations_updated",
                "conversations": conversations,
            }));
            (StatusCode::CREATED, Json(conv)).into_response()
        }
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn rename_conversation_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RenameConversationRequest>,
) -> impl IntoResponse {
    match state.store.rename_conversation(&id, &req.title) {
        Ok(Some(conv)) => {
            let conversations = state.store.list_conversations().unwrap_or_default();
            state.broadcast_json(&serde_json::json!({
                "type": "conversations_updated",
                "conversations": conversations,
            }));
            Json(conv).into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, "conversation not found").into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn delete_conversation_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.store.delete_conversation(&id) {
        Ok(true) => {
            let roles = state.config_snapshot().roles;
            for r in roles {
                state.sessions.reset_session(&id, &r.name).await;
            }
            let conversations = state.store.list_conversations().unwrap_or_default();
            state.broadcast_json(&serde_json::json!({
                "type": "conversations_updated",
                "conversations": conversations,
                "deleted_id": id,
            }));
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => (StatusCode::NOT_FOUND, "conversation not found").into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn list_messages_api(
    State(state): State<AppState>,
    Query(query): Query<MessagesQuery>,
) -> Json<Vec<Message>> {
    let limit = query.limit.unwrap_or(200).clamp(1, 500);
    let msgs = state
        .store
        .list_messages(query.conversation_id.as_deref(), limit)
        .unwrap_or_default();
    Json(msgs)
}

async fn query_ledger(
    State(state): State<AppState>,
    Query(query): Query<LedgerQuery>,
) -> impl IntoResponse {
    let kinds: Vec<String> = query
        .kind
        .as_deref()
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_lowercase)
                .collect()
        })
        .unwrap_or_default();

    let filter = SearchFilter {
        query: query.q.unwrap_or_default(),
        kinds,
        role: normalize_opt_str(query.role),
        verdict: normalize_opt_str(query.verdict),
        tag: normalize_opt_str(query.tag),
        conversation_id: normalize_opt_str(query.conversation_id),
        has_diff: query.has_diff,
        limit: query.limit.unwrap_or(100),
    };

    let conv_scope = filter.conversation_id.clone();
    let hits = match state.store.search_filtered(&filter) {
        Ok(h) => h,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("ledger query failed: {err}"),
            )
                .into_response();
        }
    };
    let counts = state
        .store
        .ledger_counts(conv_scope.as_deref())
        .unwrap_or_default();

    Json(LedgerResponse { hits, counts }).into_response()
}

async fn create_ledger_entry(
    State(state): State<AppState>,
    Json(req): Json<CreateLedgerRequest>,
) -> impl IntoResponse {
    if !matches!(
        req.kind,
        MessageKind::Record | MessageKind::Citation | MessageKind::Knowledge
    ) {
        return (
            StatusCode::BAD_REQUEST,
            "ledger entry kind must be record, citation, or knowledge",
        )
            .into_response();
    }
    let content = req.content.trim().to_string();
    if content.is_empty() {
        return (StatusCode::BAD_REQUEST, "content cannot be empty").into_response();
    }

    let mut refs = req.refs;
    for r in parse_tokens(&content).refs {
        if !refs.contains(&r) {
            refs.push(r);
        }
    }

    let mut meta = req.meta;
    if let Some(title) = normalize_opt_str(req.title) {
        meta.insert("title".into(), Value::String(title));
    }
    let tags = normalize_tags(&req.tags);
    if !tags.is_empty() {
        if let Ok(val) = serde_json::to_value(&tags) {
            meta.insert("tags".into(), val);
        }
    }

    let conv = normalize_opt_str(Some(req.conversation_id)).unwrap_or_else(default_conv_id);
    let role_opt = normalize_opt_str(req.role);

    match state.store.insert_message(
        &conv,
        req.kind,
        role_opt.as_deref(),
        &content,
        &refs,
        req.verdict.as_ref(),
        None,
        None,
        &meta,
    ) {
        Ok(msg) => {
            state.broadcast_json(&serde_json::json!({
                "type": "message",
                "message": msg,
            }));
            (StatusCode::CREATED, Json(msg)).into_response()
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn update_ledger_entry(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<UpdateLedgerRequest>,
) -> impl IntoResponse {
    let Ok(Some(existing)) = state.store.get_message(id) else {
        return (StatusCode::NOT_FOUND, "ledger entry not found").into_response();
    };

    if let Some(ref k) = req.kind {
        if !matches!(
            k,
            MessageKind::Record | MessageKind::Citation | MessageKind::Knowledge
        ) {
            return (
                StatusCode::BAD_REQUEST,
                "ledger entry kind must be record, citation, or knowledge",
            )
                .into_response();
        }
    }
    let content = req.content.trim().to_string();
    if content.is_empty() {
        return (StatusCode::BAD_REQUEST, "content cannot be empty").into_response();
    }

    let mut meta = req.meta.unwrap_or(existing.meta);
    if let Some(raw_title) = req.title {
        let trimmed = raw_title.trim();
        if trimmed.is_empty() {
            meta.remove("title");
        } else {
            meta.insert("title".into(), Value::String(trimmed.to_string()));
        }
    }
    if let Some(raw_tags) = req.tags {
        let tags = normalize_tags(&raw_tags);
        if tags.is_empty() {
            meta.remove("tags");
        } else if let Ok(val) = serde_json::to_value(&tags) {
            meta.insert("tags".into(), val);
        }
    }

    let mut refs = req.refs.unwrap_or(existing.refs);
    for r in parse_tokens(&content).refs {
        if !refs.contains(&r) {
            refs.push(r);
        }
    }

    let update_verdict = req.clear_verdict || req.verdict.is_some();
    let next_verdict = if req.clear_verdict {
        None
    } else {
        req.verdict
    };

    match state.store.update_message(
        id,
        req.kind,
        &content,
        &refs,
        next_verdict.as_ref(),
        update_verdict,
        &meta,
    ) {
        Ok(Some(updated)) => {
            state.broadcast_json(&serde_json::json!({
                "type": "message_updated",
                "message": updated,
            }));
            Json(updated).into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, "ledger entry not found").into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn delete_ledger_entry(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> impl IntoResponse {
    match state.store.delete_message(id) {
        Ok(true) => {
            state.broadcast_json(&serde_json::json!({
                "type": "message_deleted",
                "id": id,
            }));
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => (StatusCode::NOT_FOUND, "ledger entry not found").into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn update_message_verdict(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<UpdateVerdictRequest>,
) -> impl IntoResponse {
    let Ok(Some(existing)) = state.store.get_message(id) else {
        return (StatusCode::NOT_FOUND, "message not found").into_response();
    };
    let mut meta = existing.meta;
    if req.verdict.is_some() {
        meta.remove("verdict_missing");
    }

    match state.store.update_message(
        id,
        None,
        &existing.content,
        &existing.refs,
        req.verdict.as_ref(),
        true,
        &meta,
    ) {
        Ok(Some(updated)) => {
            state.broadcast_json(&serde_json::json!({
                "type": "message_updated",
                "message": updated,
            }));
            Json(updated).into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, "message not found").into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

fn normalize_tags(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for t in raw {
        let trimmed = t.trim();
        if !trimmed.is_empty() && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(trimmed)) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn resolve_files_root(
    state: &AppState,
    worktree: Option<&str>,
) -> Result<(PathBuf, String), (StatusCode, String)> {
    match worktree.map(str::trim).filter(|s| !s.is_empty() && *s != "repo") {
        None => Ok((state.project_root.clone(), "repo".to_string())),
        Some(slug) => match state.worktrees.resolve_worktree_path(slug) {
            Ok(path) => Ok((path, slug.to_string())),
            Err(err) => Err((StatusCode::NOT_FOUND, err.to_string())),
        },
    }
}

async fn get_files(
    State(state): State<AppState>,
    Query(query): Query<FilesListQuery>,
) -> impl IntoResponse {
    let (root, label) = match resolve_files_root(&state, query.worktree.as_deref()) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let res = tokio::task::spawn_blocking(move || {
        list_files(
            &root,
            &label,
            query.dir.as_deref(),
            query.q.as_deref(),
            query.limit.unwrap_or(0),
        )
    })
    .await;

    match res {
        Ok(Ok(list)) => Json::<FileListResponse>(list).into_response(),
        Ok(Err(err)) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn get_file_content(
    State(state): State<AppState>,
    Query(query): Query<FilePathQuery>,
) -> impl IntoResponse {
    let (root, _) = match resolve_files_root(&state, query.worktree.as_deref()) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let rel = query.path;
    let res = tokio::task::spawn_blocking(move || read_file_preview(&root, &rel, 0)).await;
    match res {
        Ok(Ok(content)) => Json::<FileContentResponse>(content).into_response(),
        Ok(Err(err)) => {
            let msg = err.to_string();
            let status = if msg.contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, msg).into_response()
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn get_file_raw(
    State(state): State<AppState>,
    Query(query): Query<FilePathQuery>,
) -> impl IntoResponse {
    let (root, _) = match resolve_files_root(&state, query.worktree.as_deref()) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let rel = query.path;
    let res = tokio::task::spawn_blocking(move || read_file_raw(&root, &rel, 0)).await;
    match res {
        Ok(Ok((bytes, mime))) => {
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime)
                .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
            if mime.contains("svg") || mime.contains("html") {
                builder = builder.header(header::CONTENT_SECURITY_POLICY, "sandbox");
            }
            builder
                .body(Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Ok(Err(err)) => {
            let msg = err.to_string();
            let status = if msg.contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, msg).into_response()
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn get_worktree_status(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    let cfg = state.config_snapshot();
    let detail = match state
        .worktrees
        .worktree_status(&slug, &cfg.allowed_paths, &cfg.ignore_paths)
        .await
    {
        Ok(d) => d,
        Err(err) => {
            let msg = err.to_string();
            let status = if msg.contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            return (status, msg).into_response();
        }
    };

    let diff_msgs = state
        .store
        .list_diff_messages_for_worktree(&slug, 100)
        .unwrap_or_default();
    let diff_message_ids: Vec<i64> = diff_msgs.iter().map(|m| m.id).collect();
    let verdicts = state
        .store
        .find_verdicts_referencing(&diff_message_ids, 20)
        .unwrap_or_default();
    let has_confirmed_verdict = verdicts.iter().any(|m| {
        m.verdict
            .as_ref()
            .is_some_and(|v| v.verdict == VerdictKind::Confirmed)
    });

    Json(WorktreeStatusResponse {
        detail,
        diff_message_ids,
        verdicts,
        has_confirmed_verdict,
    })
    .into_response()
}

async fn commit_worktree_api(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Json(req): Json<CommitWorktreeRequest>,
) -> impl IntoResponse {
    let cfg = state.config_snapshot();
    let res = state
        .worktrees
        .commit_worktree(
            &slug,
            &req.message,
            &req.files,
            req.branch.as_deref(),
            &cfg.allowed_paths,
            &cfg.ignore_paths,
            req.allow_outside_allowed,
        )
        .await;

    let committed = match res {
        Ok(c) => c,
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    };

    let source_ids = if req.source_message_ids.is_empty() {
        state
            .store
            .list_diff_messages_for_worktree(&slug, 50)
            .unwrap_or_default()
            .into_iter()
            .map(|m| m.id)
            .collect()
    } else {
        req.source_message_ids
    };

    let mut patch = HashMap::new();
    patch.insert(
        "committed_sha".into(),
        Value::String(committed.commit_sha.clone()),
    );
    patch.insert(
        "committed_short".into(),
        Value::String(committed.commit_short.clone()),
    );
    patch.insert(
        "committed_branch".into(),
        Value::String(committed.branch.clone()),
    );
    for id in source_ids {
        if let Ok(Some(updated)) = state.store.merge_message_meta(id, &patch) {
            state.broadcast_json(&serde_json::json!({
                "type": "message_updated",
                "message": updated,
            }));
        }
    }

    state.broadcast_json(&serde_json::json!({
        "type": "worktrees_updated",
    }));

    Json::<CommitResult>(committed).into_response()
}

async fn promote_worktree_api(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Json(req): Json<PromoteWorktreeRequest>,
) -> impl IntoResponse {
    let cfg = state.config_snapshot();
    let res = state
        .worktrees
        .promote_worktree(
            &slug,
            req.mode,
            req.target_branch.as_deref(),
            &req.message,
            &req.files,
            &cfg.allowed_paths,
            &cfg.ignore_paths,
            req.allow_outside_allowed,
        )
        .await;

    let promoted = match res {
        Ok(p) => p,
        Err(err) => {
            let msg = err.to_string();
            let status = if msg.starts_with("CONFLICT:") {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            return (status, msg).into_response();
        }
    };

    let source_ids = if req.source_message_ids.is_empty() {
        state
            .store
            .list_diff_messages_for_worktree(&slug, 50)
            .unwrap_or_default()
            .into_iter()
            .map(|m| m.id)
            .collect()
    } else {
        req.source_message_ids
    };

    let mode_str = if promoted.mode == PromoteMode::Head {
        "head"
    } else {
        "branch"
    };
    let mut patch = HashMap::new();
    patch.insert(
        "promoted_commit".into(),
        Value::String(promoted.commit_sha.clone()),
    );
    patch.insert(
        "promoted_short".into(),
        Value::String(promoted.commit_short.clone()),
    );
    patch.insert(
        "promoted_branch".into(),
        Value::String(promoted.target_branch.clone()),
    );
    patch.insert("promoted_mode".into(), Value::String(mode_str.into()));
    patch.insert("promoted_at".into(), Value::from(Utc::now().timestamp()));

    for id in &source_ids {
        if let Ok(Some(updated)) = state.store.merge_message_meta(*id, &patch) {
            state.broadcast_json(&serde_json::json!({
                "type": "message_updated",
                "message": updated,
            }));
        }
    }

    let mut audit_meta = HashMap::new();
    audit_meta.insert(
        "title".into(),
        Value::String(format!(
            "Promoted {slug} -> {} ({})",
            promoted.target_branch, promoted.commit_short
        )),
    );
    audit_meta.insert("tags".into(), serde_json::json!(["promote", mode_str]));
    audit_meta.insert("worktree".into(), Value::String(slug.clone()));
    audit_meta.insert(
        "promoted_commit".into(),
        Value::String(promoted.commit_sha.clone()),
    );
    audit_meta.insert(
        "promoted_branch".into(),
        Value::String(promoted.target_branch.clone()),
    );

    let files_summary = if promoted.files.is_empty() {
        "(clean ahead commits)".to_string()
    } else {
        promoted.files.join(", ")
    };
    let audit_content = format!(
        "Promoted worktree `{slug}` ({mode_str}) to `{}` at commit `{}`.\nFiles: {files_summary}",
        promoted.target_branch, promoted.commit_sha
    );
    let conv_id = normalize_opt_str(Some(req.conversation_id)).unwrap_or_else(default_conv_id);
    if let Ok(audit_msg) = state.store.insert_message(
        &conv_id,
        MessageKind::Record,
        None,
        &audit_content,
        &source_ids,
        None,
        None,
        None,
        &audit_meta,
    ) {
        state.broadcast_json(&serde_json::json!({
            "type": "message",
            "message": audit_msg,
        }));
    }

    state.broadcast_json(&serde_json::json!({
        "type": "worktrees_updated",
    }));

    Json::<PromoteResult>(promoted).into_response()
}

async fn discard_worktree_api(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    body: Option<Json<DiscardWorktreeRequest>>,
) -> impl IntoResponse {
    let reset_to_repo_head = body.map(|b| b.0.reset_to_repo_head).unwrap_or(false);
    match state
        .worktrees
        .discard_worktree(&slug, reset_to_repo_head)
        .await
    {
        Ok(()) => {
            state.broadcast_json(&serde_json::json!({
                "type": "worktrees_updated",
            }));
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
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
    let (kernel_running, kernel_forks_count) = state.kernel.summary_snapshot();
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
        "messages": state.store.list_messages(Some("main"), 200).unwrap_or_default(),
        "active_runs": state.snapshot_active_runs(),
        "pending_permissions": state.snapshot_pending_permissions(),
        "kernel_running": kernel_running,
        "kernel_forks_count": kernel_forks_count,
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

// ---------------------------------------------------------------------------
// M3: Python COW Kernel API
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct KernelInspectQuery {
    name: String,
    #[serde(default)]
    fork_id: Option<String>,
}

async fn kernel_status_api(State(state): State<AppState>) -> impl IntoResponse {
    Json(state.kernel.status(&state).await)
}

async fn kernel_start_api(
    State(state): State<AppState>,
    body: Option<Json<KernelStartRequest>>,
) -> impl IntoResponse {
    let req = body.map(|b| b.0).unwrap_or(KernelStartRequest {
        python_bin: None,
        worktree: None,
    });
    match state.kernel.start(&state, req.python_bin, req.worktree).await {
        Ok(status) => Json(status).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn kernel_restart_api(
    State(state): State<AppState>,
    body: Option<Json<KernelStartRequest>>,
) -> impl IntoResponse {
    let req = body.map(|b| b.0).unwrap_or(KernelStartRequest {
        python_bin: None,
        worktree: None,
    });
    match state
        .kernel
        .restart(&state, req.python_bin, req.worktree)
        .await
    {
        Ok(status) => Json(status).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn kernel_stop_api(State(state): State<AppState>) -> impl IntoResponse {
    Json(state.kernel.stop(&state).await)
}

async fn kernel_exec_api(
    State(state): State<AppState>,
    Json(req): Json<KernelExecRequest>,
) -> impl IntoResponse {
    match state.kernel.exec(&state, req).await {
        Ok(res) => Json(res).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn kernel_create_fork_api(
    State(state): State<AppState>,
    body: Option<Json<CreateForkRequest>>,
) -> impl IntoResponse {
    let label = body.and_then(|b| b.0.label);
    match state.kernel.create_fork(&state, label).await {
        Ok(fork) => (StatusCode::CREATED, Json(fork)).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn kernel_close_fork_api(
    State(state): State<AppState>,
    Path(fork_id): Path<String>,
) -> impl IntoResponse {
    match state.kernel.close_fork(&state, &fork_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn kernel_promote_api(
    State(state): State<AppState>,
    Path(fork_id): Path<String>,
    Json(req): Json<PromoteBindingsRequest>,
) -> impl IntoResponse {
    match state
        .kernel
        .promote_bindings(
            &state,
            &fork_id,
            req.names,
            req.record_message,
            req.conversation_id,
        )
        .await
    {
        Ok(res) => Json(res).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn kernel_inspect_api(
    State(state): State<AppState>,
    Query(query): Query<KernelInspectQuery>,
) -> impl IntoResponse {
    match state
        .kernel
        .inspect_binding(query.fork_id.as_deref(), &query.name)
        .await
    {
        Ok(detail) => Json(detail).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn kernel_record_cell_api(
    State(state): State<AppState>,
    Path(cell_id): Path<String>,
    body: Option<Json<RecordCellRequest>>,
) -> impl IntoResponse {
    let conv_id = body
        .map(|b| b.0.conversation_id)
        .unwrap_or_else(default_conv_id);
    match state
        .kernel
        .record_history_cell(&state, &cell_id, &conv_id)
        .await
    {
        Ok(msg) => Json(msg).into_response(),
        Err(err) => {
            let msg = err.to_string();
            let status = if msg.contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, msg).into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// M3: Sealed Artifacts CAS API
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ArtifactsOverviewResponse {
    cas_dir: String,
    remote: Option<String>,
    object_count: usize,
    object_bytes: u64,
    artifacts: Vec<ArtifactSummary>,
}

#[derive(Deserialize)]
struct SealArtifactRequest {
    name: String,
    dir: String,
    #[serde(default)]
    worktree: Option<String>,
    #[serde(default)]
    manifest_out: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    record_message: bool,
    #[serde(default = "default_conv_id")]
    conversation_id: String,
}

#[derive(Deserialize, Default)]
struct VerifyArtifactRequest {
    #[serde(default)]
    dir: Option<String>,
    #[serde(default)]
    worktree: Option<String>,
    #[serde(default)]
    strict: bool,
}

#[derive(Deserialize)]
struct LinkArtifactRequest {
    dest: String,
    #[serde(default)]
    worktree: Option<String>,
    #[serde(default)]
    mode: Option<LinkMode>,
}

#[derive(Deserialize, Default)]
struct PushArtifactRequest {
    #[serde(default)]
    remote: Option<String>,
}

#[derive(Deserialize, Default)]
struct PullArtifactRequest {
    #[serde(default)]
    name_or_root: Option<String>,
    #[serde(default)]
    manifest_path: Option<String>,
    #[serde(default)]
    worktree: Option<String>,
    #[serde(default)]
    remote: Option<String>,
    #[serde(default)]
    record_message: bool,
    #[serde(default = "default_conv_id")]
    conversation_id: String,
}

#[derive(Deserialize)]
struct UpdateArtifactsConfigRequest {
    #[serde(default)]
    cas_dir: Option<String>,
    #[serde(default)]
    remote: Option<String>,
}

fn resolve_new_safe_path(root: &std::path::Path, rel_path: &str) -> anyhow::Result<PathBuf> {
    use std::path::Component;
    let trimmed = rel_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        anyhow::bail!("destination path cannot be empty");
    }
    let rel = std::path::Path::new(trimmed);
    if rel.is_absolute() {
        anyhow::bail!("absolute paths are not allowed");
    }
    let mut clean_parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s == ".git" {
                    anyhow::bail!("access to .git is not allowed");
                }
                clean_parts.push(seg.to_os_string());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                anyhow::bail!("path traversal is not allowed");
            }
        }
    }
    if clean_parts.is_empty() {
        anyhow::bail!("destination path cannot be empty");
    }

    let root_canon = root.canonicalize()?;
    let mut cur = root_canon.clone();
    for part in &clean_parts {
        cur.push(part);
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                if let Ok(target) = cur.canonicalize() {
                    if !target.starts_with(&root_canon) {
                        anyhow::bail!("path escapes project boundary via symlink");
                    }
                } else {
                    anyhow::bail!("unsafe symlink in destination path");
                }
            }
        }
    }
    Ok(cur)
}

fn detect_git_head(dir: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.is_empty() {
        None
    } else {
        Some(sha)
    }
}

fn build_artifacts_overview(state: &AppState) -> anyhow::Result<ArtifactsOverviewResponse> {
    let cfg = state.config_snapshot();
    let cas = state.artifact_cas()?;
    let artifacts = cas.list_manifests()?;
    let (object_count, object_bytes) = cas.cas_stats()?;
    Ok(ArtifactsOverviewResponse {
        cas_dir: cas.root().to_string_lossy().into_owned(),
        remote: cfg.artifacts.remote,
        object_count,
        object_bytes,
        artifacts,
    })
}

fn record_artifact_message(
    state: &AppState,
    conv_id: &str,
    action: &str,
    manifest: &ArtifactManifest,
) {
    let mut meta = HashMap::new();
    meta.insert("artifact_name".into(), Value::String(manifest.name.clone()));
    meta.insert(
        "sha256_root".into(),
        Value::String(manifest.sha256_root.clone()),
    );
    meta.insert("file_count".into(), Value::from(manifest.files.len()));
    meta.insert("total_bytes".into(), Value::from(manifest.total_bytes));
    if let Some(ref gc) = manifest.git_commit {
        meta.insert("git_commit".into(), Value::String(gc.clone()));
    }
    meta.insert(
        "title".into(),
        Value::String(format!("{action}: {}", manifest.name)),
    );
    meta.insert("tags".into(), serde_json::json!(["artifact", "sealed"]));

    let short_root = &manifest.sha256_root[..manifest.sha256_root.len().min(12)];
    let content = format!(
        "{action} `{}`\n- sha256_root: `{}` ({})\n- files: {} ({} bytes){}",
        manifest.name,
        manifest.sha256_root,
        short_root,
        manifest.files.len(),
        manifest.total_bytes,
        manifest
            .command
            .as_deref()
            .map(|c| format!("\n- command: `{c}`"))
            .unwrap_or_default()
    );
    if let Ok(msg) = state.store.insert_message(
        conv_id,
        MessageKind::Artifact,
        None,
        &content,
        &[],
        None,
        None,
        None,
        &meta,
    ) {
        state.broadcast_json(&serde_json::json!({
            "type": "message",
            "message": msg,
        }));
    }
}

async fn list_artifacts_api(State(state): State<AppState>) -> impl IntoResponse {
    let st = state.clone();
    match tokio::task::spawn_blocking(move || build_artifacts_overview(&st)).await {
        Ok(Ok(overview)) => Json(overview).into_response(),
        Ok(Err(err)) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn get_artifact_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let Ok(cas) = state.artifact_cas() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "failed opening CAS").into_response();
    };
    match cas.resolve_manifest(&id) {
        Ok(m) => Json::<ArtifactManifest>(m).into_response(),
        Err(err) => (StatusCode::NOT_FOUND, err.to_string()).into_response(),
    }
}

async fn seal_artifact_api(
    State(state): State<AppState>,
    Json(req): Json<SealArtifactRequest>,
) -> impl IntoResponse {
    let (root, _) = match resolve_files_root(&state, req.worktree.as_deref()) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let clean_dir = req.dir.trim();
    let src_dir = if clean_dir == "." {
        match root.canonicalize() {
            Ok(p) => p,
            Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
        }
    } else {
        match resolve_safe_path(&root, clean_dir) {
            Ok(p) => p,
            Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
        }
    };
    if !src_dir.is_dir() {
        return (
            StatusCode::BAD_REQUEST,
            format!("not a directory: {}", req.dir),
        )
            .into_response();
    }

    let manifest_out_abs = match normalize_opt_str(req.manifest_out) {
        Some(rel_out) => match resolve_new_safe_path(&root, &rel_out) {
            Ok(p) => Some(p),
            Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
        },
        None => None,
    };

    let cas = match state.artifact_cas() {
        Ok(c) => c,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };

    let name = req.name;
    let cmd = normalize_opt_str(req.command);
    let root_for_git = root.clone();

    let res = tokio::task::spawn_blocking(move || {
        let git_commit = detect_git_head(&root_for_git);
        cas.seal(
            &name,
            &src_dir,
            git_commit,
            None,
            cmd,
            manifest_out_abs.as_deref(),
        )
    })
    .await;

    match res {
        Ok(Ok(manifest)) => {
            if req.record_message {
                let conv = normalize_opt_str(Some(req.conversation_id))
                    .unwrap_or_else(default_conv_id);
                record_artifact_message(&state, &conv, "Sealed artifact", &manifest);
            }
            state.broadcast_json(&serde_json::json!({
                "type": "artifacts_updated",
                "name": manifest.name,
                "sha256_root": manifest.sha256_root,
            }));
            (StatusCode::CREATED, Json(manifest)).into_response()
        }
        Ok(Err(err)) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn verify_artifact_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<VerifyArtifactRequest>>,
) -> impl IntoResponse {
    let req = body.map(|b| b.0).unwrap_or_default();
    let cas = match state.artifact_cas() {
        Ok(c) => c,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };

    let dir_target = match normalize_opt_str(req.dir) {
        Some(rel_dir) => {
            let (root, _) = match resolve_files_root(&state, req.worktree.as_deref()) {
                Ok(r) => r,
                Err(e) => return e.into_response(),
            };
            let resolved = if rel_dir == "." {
                match root.canonicalize() {
                    Ok(p) => p,
                    Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
                }
            } else {
                match resolve_safe_path(&root, &rel_dir) {
                    Ok(p) => p,
                    Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
                }
            };
            Some(resolved)
        }
        None => None,
    };

    let strict = req.strict;
    let res = tokio::task::spawn_blocking(move || match dir_target {
        Some(dir) => {
            let manifest = cas.resolve_manifest(&id)?;
            cas.verify_dir(&dir, &manifest, strict)
        }
        None => cas.verify_cas(&id),
    })
    .await;

    match res {
        Ok(Ok(report)) => Json(report).into_response(),
        Ok(Err(err)) => {
            let msg = err.to_string();
            let status = if msg.contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, msg).into_response()
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn link_artifact_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<LinkArtifactRequest>,
) -> impl IntoResponse {
    let (root, _) = match resolve_files_root(&state, req.worktree.as_deref()) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let dest = match resolve_new_safe_path(&root, &req.dest) {
        Ok(p) => p,
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    };
    let cas = match state.artifact_cas() {
        Ok(c) => c,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };
    let mode = req.mode.unwrap_or_default();
    let res = tokio::task::spawn_blocking(move || cas.link_into(&id, &dest, mode)).await;
    match res {
        Ok(Ok(link_res)) => Json(link_res).into_response(),
        Ok(Err(err)) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn push_artifact_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<PushArtifactRequest>>,
) -> impl IntoResponse {
    let cfg = state.config_snapshot();
    let remote = body
        .and_then(|b| normalize_opt_str(b.0.remote))
        .or(cfg.artifacts.remote);
    let Some(remote_uri) = remote else {
        return (
            StatusCode::BAD_REQUEST,
            "no remote specified (pass `remote` or set `[artifacts].remote` in config)",
        )
            .into_response();
    };
    let cas = match state.artifact_cas() {
        Ok(c) => c,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };
    let res = tokio::task::spawn_blocking(move || cas.push(&id, &remote_uri)).await;
    match res {
        Ok(Ok(rep)) => Json(rep).into_response(),
        Ok(Err(err)) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn pull_artifact_api(
    State(state): State<AppState>,
    Json(req): Json<PullArtifactRequest>,
) -> impl IntoResponse {
    let cfg = state.config_snapshot();
    let remote = normalize_opt_str(req.remote).or(cfg.artifacts.remote);
    let Some(remote_uri) = remote else {
        return (
            StatusCode::BAD_REQUEST,
            "no remote specified (pass `remote` or set `[artifacts].remote` in config)",
        )
            .into_response();
    };
    let manifest_abs = match normalize_opt_str(req.manifest_path) {
        Some(rel) => {
            let (root, _) = match resolve_files_root(&state, req.worktree.as_deref()) {
                Ok(r) => r,
                Err(e) => return e.into_response(),
            };
            match resolve_safe_path(&root, &rel) {
                Ok(p) => Some(p),
                Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
            }
        }
        None => None,
    };
    let name_or_root = normalize_opt_str(req.name_or_root);
    if name_or_root.is_none() && manifest_abs.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            "specify `name_or_root` or `manifest_path` to pull",
        )
            .into_response();
    }

    let cas = match state.artifact_cas() {
        Ok(c) => c,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };
    let cas_lookup = cas.clone();
    let res = tokio::task::spawn_blocking(move || {
        cas.pull(name_or_root.as_deref(), &remote_uri, manifest_abs.as_deref())
    })
    .await;

    match res {
        Ok(Ok(rep)) => {
            if req.record_message {
                if let Ok(manifest) = cas_lookup.resolve_manifest(&rep.sha256_root) {
                    let conv = normalize_opt_str(Some(req.conversation_id))
                        .unwrap_or_else(default_conv_id);
                    record_artifact_message(&state, &conv, "Pulled sealed artifact", &manifest);
                }
            }
            state.broadcast_json(&serde_json::json!({
                "type": "artifacts_updated",
                "name": rep.name,
                "sha256_root": rep.sha256_root,
            }));
            Json(rep).into_response()
        }
        Ok(Err(err)) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn update_artifacts_config_api(
    State(state): State<AppState>,
    Json(req): Json<UpdateArtifactsConfigRequest>,
) -> impl IntoResponse {
    let remote = normalize_opt_str(req.remote);
    if let Some(ref r) = remote {
        if let Err(err) = RemoteTarget::parse(r) {
            return (StatusCode::BAD_REQUEST, err.to_string()).into_response();
        }
    }
    let cas_dir = normalize_opt_str(req.cas_dir).map(PathBuf::from);
    let cfg_to_save = {
        let mut cfg = state.config.write().unwrap();
        cfg.artifacts.cas_dir = cas_dir;
        cfg.artifacts.remote = remote;
        cfg.clone()
    };
    if let Err(err) = cfg_to_save.save(&state.project_root) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed saving config.toml: {err}"),
        )
            .into_response();
    }
    state.broadcast_json(&serde_json::json!({
        "type": "artifacts_updated",
    }));
    match build_artifacts_overview(&state) {
        Ok(overview) => Json(overview).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn gc_artifacts_api(State(state): State<AppState>) -> impl IntoResponse {
    let cas = match state.artifact_cas() {
        Ok(c) => c,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };
    match tokio::task::spawn_blocking(move || cas.gc()).await {
        Ok(Ok(rep)) => {
            state.broadcast_json(&serde_json::json!({
                "type": "artifacts_updated",
            }));
            Json(rep).into_response()
        }
        Ok(Err(err)) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

// ---------------------------------------------------------------------------
// M3: Scheduled Hot Backups API
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct BackupsOverviewResponse {
    status: BackupStatusView,
    snapshots: Vec<BackupSnapshot>,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
struct RunBackupRequest {
    #[serde(default = "default_true")]
    push_remote: bool,
}

#[derive(Deserialize)]
struct VerifyBackupRequest {
    filename: String,
}

#[derive(Deserialize)]
struct UpdateBackupConfigRequest {
    #[serde(default)]
    target_dir: Option<String>,
    interval_hours: u64,
    keep_snapshots: usize,
    #[serde(default)]
    remote: Option<String>,
}

async fn list_backups_api(State(state): State<AppState>) -> impl IntoResponse {
    let status = state.backups.status(&state);
    let target_dir = state.backup_target_dir();
    let snapshots = tokio::task::spawn_blocking(move || list_backups(&target_dir))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    Json(BackupsOverviewResponse { status, snapshots })
}

async fn run_backup_api(
    State(state): State<AppState>,
    body: Option<Json<RunBackupRequest>>,
) -> impl IntoResponse {
    let push_remote = body.map(|b| b.0.push_remote).unwrap_or(true);
    match state.backups.trigger_now(&state, push_remote).await {
        Ok(res) => Json(res).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn verify_backup_api(
    State(state): State<AppState>,
    Json(req): Json<VerifyBackupRequest>,
) -> impl IntoResponse {
    if let Err(err) = validate_backup_filename(&req.filename) {
        return (StatusCode::BAD_REQUEST, err.to_string()).into_response();
    }
    let path = state.backup_target_dir().join(req.filename.trim());
    if !path.is_file() {
        return (StatusCode::NOT_FOUND, "backup snapshot not found").into_response();
    }
    match tokio::task::spawn_blocking(move || verify_backup_file(&path)).await {
        Ok(Ok(report)) => Json(report).into_response(),
        Ok(Err(err)) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn delete_backup_api(
    State(state): State<AppState>,
    Path(filename): Path<String>,
) -> impl IntoResponse {
    if let Err(err) = validate_backup_filename(&filename) {
        return (StatusCode::BAD_REQUEST, err.to_string()).into_response();
    }
    let target_dir = state.backup_target_dir();
    match delete_backup_file(&target_dir, &filename) {
        Ok(true) => {
            state.broadcast_json(&serde_json::json!({
                "type": "backup_updated",
                "status": state.backups.status(&state),
            }));
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => (StatusCode::NOT_FOUND, "backup snapshot not found").into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn update_backup_config_api(
    State(state): State<AppState>,
    Json(req): Json<UpdateBackupConfigRequest>,
) -> impl IntoResponse {
    let remote = normalize_opt_str(req.remote);
    if let Some(ref r) = remote {
        if let Err(err) = RemoteTarget::parse(r) {
            return (StatusCode::BAD_REQUEST, err.to_string()).into_response();
        }
    }
    let target_dir = normalize_opt_str(req.target_dir).map(PathBuf::from);
    let cfg_to_save = {
        let mut cfg = state.config.write().unwrap();
        cfg.backup.target_dir = target_dir;
        cfg.backup.interval_hours = req.interval_hours;
        cfg.backup.keep_snapshots = req.keep_snapshots;
        cfg.backup.remote = remote;
        cfg.clone()
    };
    if let Err(err) = cfg_to_save.save(&state.project_root) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed saving config.toml: {err}"),
        )
            .into_response();
    }
    state.backups.notify_config_changed();
    let status = state.backups.status(&state);
    state.broadcast_json(&serde_json::json!({
        "type": "backup_updated",
        "status": status,
    }));
    Json(status).into_response()
}
