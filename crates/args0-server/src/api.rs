use crate::backup::BackupStatusView;
use crate::delegation::{resolve_pending_delegation, DelegationProposalPatch};
use crate::dispatch::{
    broadcast_thread_queue, submit_user_dispatch, submit_user_dispatch_with_attachments,
};
use crate::kernel::{
    record_cell_to_store, record_promote_to_store, CreateForkRequest, KernelExecRequest,
    KernelStartRequest, PromoteBindingsRequest, RecordCellRequest,
};
use crate::runner::protocol::{RunnerKernelOp, RunnerKernelReply, RunnerNodeStatus};
use crate::runner::{RunnerNode, RunnerNodeView};
use crate::state::{AppState, PendingDelegationView, PendingQuestionView};
use args0_acp::client::{
    agy_usage_command_args, binary_exists, detect_native_cli, discover_provider_mcp_servers, opencode_usage_command_args,
    probe_cli_usage, probe_provider_catalog, probe_provider_quota, provider_display_name,
    resolve_effective_command, unix_now_ms, AcpAvailability, PermissionDecision, ProviderCatalog,
    ProviderQuota,
};
use args0_acp::files::{
    create_entry, delete_entry, git_status_map_with_excludes, list_files_with_options,
    read_file_preview, read_file_raw, rename_entry, resolve_safe_path, write_file_content,
    FileContentResponse, FileEntry, FileListResponse, FileMutationError, FileSaveResponse,
    GitFileStatusResponse,
};
use args0_acp::registry::{
    agent_supported_on_platform, fetch_registry, has_cached_install, install_registry_agent,
    installed_version, registry_id_to_provider_key, update_available, RegistryAgent,
    RegistryAgentView, RegistryIndex,
};
use args0_acp::worktree::{
    extract_diff_paths, extract_file_diff,
    thread_worktree_slug, truncate_unified_diff, CommitResult, DiffFileStat, PromoteMode,
    PromoteOptions, PromoteResult, PushResult, RepoStatusInfo, SyncResult, SyncStrategy,
    WorktreeInfo, WorktreeStatusDetail, DEFAULT_MAX_DIFF_BYTES, DEFAULT_MAX_SINGLE_FILE_DIFF_BYTES,
};
use args0_core::config::{
    detect_repo_dev_defaults, external_data_dir, validate_runner_id, AcpCommandSpec, AcpConfig,
    DelegationConfig, EntryPointsConfig, EntryPointsExperimentConfig, McpBridgeConfig,
    OptimizerConfig, RunnerNodeConfig, RunnerTransport, UserSpecWrite, WorktreeHydrationConfig,
};
use args0_core::interaction::{
    extract_question_blocks, format_question_response_summary, QaInteractionRecord, QuestionPrompt,
    QuestionResponse,
};
use args0_core::models::{
    validate_attachments, AcpProvider, ArtifactManifest, AttachmentKind, Conversation, Message,
    MessageAttachment, MessageKind, Role, SessionMode, ToolIsolationConfig, Turn, Verdict,
    VerdictKind, WorkspaceProfile, WorktreeScope, MAX_DOCUMENT_ATTACHMENT_BYTES,
};
use args0_core::optimizer::{
    ExternalPluginInfo, ExternalStdioOptimizer, OptimizationPipeline, OptimizationReport,
};
use args0_core::packet::{assemble_packet_with_diffs, ContextPacket, PacketContextMeta};
use args0_core::parser::parse_tokens;
use args0_core::policy::{classify_path, normalize_rel_path, PathPolicyStatus};
use args0_store::artifacts::{ArtifactSummary, LinkMode};
use args0_store::backup::{
    delete_backup_file, list_backups, validate_backup_filename, verify_backup_file, BackupSnapshot,
};
use args0_store::db::{LedgerCounts, SearchFilter, SearchHit, TokenMetricsDashboard};
use args0_store::remote::RemoteTarget;
use args0_server::auth::{AuthPrincipal, WsRevoke};
use axum::body::{Body, Bytes};
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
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

const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const QUOTA_PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const TEST_TIMEOUT: Duration = Duration::from_secs(30);
const INSTALL_PROBE_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Serialize)]
struct ProjectProfileResponse {
    profile: Option<WorkspaceProfile>,
    config_exists: bool,
    config_path: String,
    project_root: String,
    kernel_enabled: bool,
    artifacts_enabled: bool,
    detected_stacks: Vec<String>,
    detected_worktree: WorktreeHydrationConfig,
    worktree: WorktreeHydrationConfig,
}

#[derive(Deserialize)]
struct UpdateProjectProfileRequest {
    profile: WorkspaceProfile,
    #[serde(default)]
    apply_defaults: Option<bool>,
    #[serde(default)]
    kernel_enabled: Option<bool>,
    #[serde(default)]
    artifacts_enabled: Option<bool>,
}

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
    pub verify_role: String,
    pub worktree_scope: WorktreeScope,
    pub roles: Vec<Role>,
    pub config_path: String,
}

#[derive(Deserialize)]
pub struct UpdateRolesRequest {
    pub roles: Vec<Role>,
    #[serde(default)]
    pub default_role: Option<String>,
    #[serde(default)]
    pub verify_role: Option<String>,
    #[serde(default)]
    pub worktree_scope: Option<WorktreeScope>,
}

#[derive(Deserialize)]
pub struct ProbeRequest {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub config_overrides: HashMap<String, Value>,
}

#[derive(Deserialize, Default)]
pub struct QuotaRefreshRequest {
    #[serde(default)]
    pub provider: Option<String>,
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
    /// Omitted (or null) keeps the provider's current args; the Agents panel omits fields
    /// the user did not edit so untouched inherited values never become user overrides.
    #[serde(default)]
    pub args: Option<Vec<String>>,
    /// Omitted (or null) keeps the provider's current env.
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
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
struct ConversationsQuery {
    limit: Option<usize>,
    cursor: Option<String>,
}

/// Sidebar page size: the snapshot and each scroll load fetch this many threads.
pub(crate) const CONVERSATION_PAGE_SIZE: usize = 50;

fn encode_conversation_cursor(cursor: Option<(i64, String)>) -> Option<String> {
    cursor.map(|(ts, id)| format!("{ts}:{id}"))
}

fn decode_conversation_cursor(raw: &str) -> Option<(i64, &str)> {
    let (ts, id) = raw.split_once(':')?;
    Some((ts.parse().ok()?, id))
}

/// First sidebar page: `main` pinned on top, then the newest threads.
pub(crate) fn conversations_first_page(state: &AppState) -> (Vec<Conversation>, Option<String>) {
    let mut conversations: Vec<Conversation> = state
        .store
        .get_conversation("main")
        .ok()
        .flatten()
        .into_iter()
        .collect();
    let (page, next) = state
        .store
        .list_conversations_page(CONVERSATION_PAGE_SIZE, None)
        .unwrap_or_default();
    conversations.extend(page);
    (conversations, encode_conversation_cursor(next))
}

/// Tells clients one thread changed; they merge it into whatever pages they hold.
pub(crate) fn broadcast_conversation_upsert(state: &AppState, conversation: &Conversation) {
    state.broadcast_json(&serde_json::json!({
        "type": "conversations_updated",
        "conversation": conversation,
    }));
}

#[derive(Deserialize)]
struct MessagesQuery {
    conversation_id: Option<String>,
    limit: Option<usize>,
    #[serde(default)]
    pinned: Option<bool>,
}

fn deserialize_double_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(deserializer)?))
}

#[derive(Deserialize)]
struct CreateConversationRequest {
    #[serde(default)]
    id: Option<String>,
    /// Blank or missing: the thread gets a placeholder title and is named from its first prompt.
    #[serde(default)]
    title: String,
    #[serde(default)]
    group_name: Option<String>,
}

#[derive(Deserialize)]
struct UpdateConversationRequest {
    #[serde(default)]
    title: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    group_name: Option<Option<String>>,
}

#[derive(Deserialize)]
struct UpdateConversationGroupRequest {
    #[serde(default)]
    new_name: Option<String>,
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

#[derive(Deserialize)]
struct UpdateMessagePinRequest {
    pinned: bool,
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
    #[serde(default)]
    include_ignored: bool,
}

#[derive(Deserialize)]
struct FilePathQuery {
    path: String,
    #[serde(default)]
    worktree: Option<String>,
}

#[derive(Deserialize)]
struct PutFileContentRequest {
    path: String,
    #[serde(default)]
    worktree: Option<String>,
    content: String,
    #[serde(default)]
    expected_etag: Option<String>,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    create_parents: bool,
}

#[derive(Deserialize)]
struct CreateFileEntryRequest {
    path: String,
    #[serde(default)]
    worktree: Option<String>,
    #[serde(default)]
    is_dir: bool,
    #[serde(default)]
    content: Option<String>,
}

#[derive(Deserialize)]
struct RenameFileEntryRequest {
    from: String,
    to: String,
    #[serde(default)]
    worktree: Option<String>,
}

#[derive(Deserialize)]
struct DeleteFileEntryQuery {
    path: String,
    #[serde(default)]
    worktree: Option<String>,
    #[serde(default)]
    recursive: bool,
}

#[derive(Deserialize, Default)]
struct FilesStatusQuery {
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

#[derive(Deserialize, Default)]
struct GenerateCommitMessageRequest {
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default)]
    scope: Option<String>,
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
    #[serde(default)]
    squash: bool,
    #[serde(default)]
    remove_worktree_after: bool,
    #[serde(default)]
    delete_branch: bool,
    #[serde(default = "default_conv_id")]
    conversation_id: String,
    #[serde(default)]
    source_message_ids: Vec<i64>,
}

#[derive(Deserialize, Default)]
struct SyncWorktreeRequest {
    #[serde(default)]
    strategy: SyncStrategy,
}

#[derive(Deserialize, Default)]
struct DeleteWorktreeQuery {
    #[serde(default)]
    force: bool,
    #[serde(default)]
    delete_branch: bool,
}

#[derive(Deserialize, Default)]
struct DiscardWorktreeRequest {
    #[serde(default)]
    reset_to_repo_head: bool,
}

#[derive(Deserialize, Default)]
struct MessageDiffQuery {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    full: bool,
    #[serde(default)]
    max_bytes: Option<usize>,
}

#[derive(Deserialize)]
struct WorktreeDiffQuery {
    path: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    full: bool,
    #[serde(default)]
    max_bytes: Option<usize>,
}

#[derive(Serialize)]
struct WorktreeFileDiffResponse {
    path: String,
    unified_diff: String,
    truncated: bool,
    total_bytes: usize,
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
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub total_bytes: usize,
    #[serde(default)]
    pub omitted_files: usize,
    #[serde(default)]
    pub ignored_paths: Vec<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientEvent {
    PostNote {
        conversation_id: String,
        content: String,
        #[serde(default)]
        attachments: Vec<MessageAttachment>,
    },
    Dispatch {
        conversation_id: String,
        content: String,
        #[serde(default)]
        mode: Option<SessionMode>,
        #[serde(default)]
        runner_node: Option<String>,
        #[serde(default)]
        tier: Option<args0_core::models::ModelTier>,
        #[serde(default)]
        binding_id: Option<String>,
        /// If the thread is busy, allow delivering this into the running turn of its role
        /// at the next args0 tool call (default true).
        #[serde(default)]
        deliver_mid_turn: Option<bool>,
        #[serde(default)]
        attachments: Vec<MessageAttachment>,
    },
    CancelRun {
        run_id: String,
    },
    /// Edit the text of a message waiting in a thread's queue.
    UpdateQueued {
        id: String,
        content: String,
    },
    /// Drop a message from a thread's queue.
    CancelQueued {
        id: String,
    },
    /// Take a message out of the queue and dispatch it now, without waiting for the
    /// thread to go idle (it still waits for the worktree/session locks).
    SendQueuedNow {
        id: String,
    },
    /// Allow or prevent delivering a queued message into a running turn.
    SetQueuedDelivery {
        id: String,
        deliver_mid_turn: bool,
    },
    RespondPermission {
        request_id: String,
        #[serde(default)]
        option_id: Option<String>,
        #[serde(default)]
        cancel: bool,
    },
    RespondQuestion {
        request_id: String,
        #[serde(default)]
        selected_ids: Vec<String>,
        #[serde(default)]
        selected_labels: Vec<String>,
        #[serde(default)]
        other_text: Option<String>,
        #[serde(default)]
        cancel: bool,
    },
    RespondDelegation {
        request_id: String,
        approve: bool,
        #[serde(default)]
        patch: Option<DelegationProposalPatch>,
        #[serde(default)]
        reason: Option<String>,
    },
    ResetSession {
        conversation_id: String,
        role: String,
        #[serde(default)]
        binding_id: Option<String>,
    },
    Authenticate {
        #[serde(default)]
        token: Option<String>,
    },
}

const X_ARGS0_TOKEN_HEADER: HeaderName = HeaderName::from_static("x-args0-token");

fn parse_authority(raw: &str, default_port: u16) -> Option<(String, u16)> {
    args0_server::http_security::parse_http_authority(raw, default_port)
}

fn parse_origin(raw: &str) -> Option<(String, String, u16)> {
    args0_server::http_security::parse_http_origin(raw).map(|o| (o.scheme, o.host, o.port))
}

/// True when two origins are the same scheme/host/port (browser-canonicalized).
pub(crate) fn origins_equivalent(a: &str, b: &str) -> bool {
    args0_server::http_security::origins_equivalent(a, b)
}

/// Effective port of an origin (default ports applied), if it parses.
pub(crate) fn origin_port(raw: &str) -> Option<u16> {
    args0_server::http_security::origin_port(raw)
}

/// Canonical `scheme://host[:port]` representation of a configured HTTP(S) origin.
pub(crate) fn canonical_origin(raw: &str) -> Option<String> {
    args0_server::http_security::canonical_http_origin(raw)
}

/// True for a bare `http(s)://host[:port]` origin (no path, query, fragment or userinfo).
#[cfg(test)]
pub(crate) fn is_plain_http_origin(raw: &str) -> bool {
    args0_server::http_security::parse_http_origin(raw).is_some()
}

fn origin_matches_allowed(origin_raw: &str, allowed: &[String]) -> Option<String> {
    let parsed_origin = args0_server::http_security::parse_http_origin(origin_raw)?;
    for entry in allowed {
        if let Some(parsed_allowed) = args0_server::http_security::parse_http_origin_config(entry) {
            if parsed_allowed == parsed_origin {
                return Some(origin_raw.trim().to_string());
            }
        }
    }
    None
}

/// Whether the request carries Fetch Metadata, i.e. was issued by a browser.
fn is_browser_request(headers: &HeaderMap) -> bool {
    ["sec-fetch-site", "sec-fetch-mode", "sec-fetch-dest"]
        .iter()
        .any(|h| headers.contains_key(*h))
}

fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("websocket"))
}

fn origin_is_same_host(origin_raw: &str, headers: &HeaderMap) -> bool {
    let Some((scheme, o_host, o_port)) = parse_origin(origin_raw) else {
        return false;
    };
    let default_port = if scheme == "https" { 443 } else { 80 };
    let Some(host_raw) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some((h_host, h_port)) = parse_authority(host_raw, default_port) else {
        return false;
    };
    o_host == h_host && o_port == h_port
}

fn append_vary_origin(headers: &mut HeaderMap) {
    let already = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|part| part.trim().eq_ignore_ascii_case("origin") || part.trim() == "*");
    if !already {
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
    }
}

async fn enforce_trusted_origin(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    check_trusted_origin(&state.allowed_origins, req, next).await
}

/// Rejects untrusted `Origin` / cross-site `Sec-Fetch-Site` requests (SEC-2) and answers CORS
/// preflights for allow-listed origins. Shared by project routers and the daemon router.
pub(crate) async fn check_trusted_origin(
    allowed_origins: &[String],
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let mut origin_vals = req.headers().get_all(header::ORIGIN).iter();
    let origin_header = match (origin_vals.next(), origin_vals.next()) {
        (Some(_), Some(_)) => {
            return (StatusCode::FORBIDDEN, "multiple Origin headers").into_response();
        }
        (Some(val), None) => match val.to_str() {
            Ok(s) => Some(s.trim().to_string()),
            Err(_) => return (StatusCode::FORBIDDEN, "invalid Origin header").into_response(),
        },
        (None, _) => None,
    };

    let mut sfs_vals = req.headers().get_all("sec-fetch-site").iter();
    let sec_fetch_site = match (sfs_vals.next(), sfs_vals.next()) {
        (Some(_), Some(_)) => {
            return (StatusCode::FORBIDDEN, "multiple Sec-Fetch-Site headers").into_response();
        }
        (Some(val), None) => match val.to_str() {
            Ok(s) => Some(s.trim().to_ascii_lowercase()),
            Err(_) => {
                return (StatusCode::FORBIDDEN, "invalid Sec-Fetch-Site header").into_response();
            }
        },
        (None, _) => None,
    };

    // SEC-2.3: browsers always attach `Origin` to state-mutating requests and WebSocket
    // upgrades. A browser-originated one (it carries Fetch Metadata) without `Origin` is
    // suspicious, so reject it. Non-browser clients (CLI, MCP) send no Fetch Metadata and are
    // still gated by the auth layer.
    if origin_header.is_none() && is_browser_request(req.headers()) {
        let mutating = !matches!(
            *req.method(),
            Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE
        );
        if mutating || is_websocket_upgrade(req.headers()) {
            return (StatusCode::FORBIDDEN, "missing Origin header").into_response();
        }
    }

    let mut allowed_match: Option<String> = None;
    if let Some(ref origin_str) = origin_header {
        allowed_match = origin_matches_allowed(origin_str, allowed_origins);
        let same_origin = origin_is_same_host(origin_str, req.headers());
        if !same_origin && allowed_match.is_none() {
            return (StatusCode::FORBIDDEN, "untrusted origin").into_response();
        }
    }

    if let Some(ref sfs) = sec_fetch_site {
        if sfs != "same-origin" && sfs != "none" {
            let allow_cross_site = origin_header.is_some() && allowed_match.is_some();
            if !allow_cross_site {
                return (StatusCode::FORBIDDEN, "cross-site request blocked").into_response();
            }
        }
    }

    if req.method() == Method::OPTIONS && origin_header.is_some() {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        append_vary_origin(resp.headers_mut());
        if let Some(ref matched) = allowed_match {
            if let Ok(val) = HeaderValue::from_str(matched) {
                resp.headers_mut()
                    .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
                resp.headers_mut().insert(
                    header::ACCESS_CONTROL_ALLOW_METHODS,
                    HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"),
                );
                resp.headers_mut().insert(
                    header::ACCESS_CONTROL_ALLOW_HEADERS,
                    HeaderValue::from_static("Authorization, Content-Type, X-Args0-Token"),
                );
                resp.headers_mut().insert(
                    header::ACCESS_CONTROL_MAX_AGE,
                    HeaderValue::from_static("600"),
                );
            }
        }
        return resp;
    }

    let mut resp = next.run(req).await;
    append_vary_origin(resp.headers_mut());
    if let Some(ref matched) = allowed_match {
        if let Ok(val) = HeaderValue::from_str(matched) {
            resp.headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
        }
    }
    resp
}

pub(crate) fn extract_api_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(auth_val) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = auth_val.trim();
        if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
            return Some(trimmed[7..].trim());
        }
    }
    headers
        .get(&X_ARGS0_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
}

async fn require_api_auth(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // A principal is only ever inserted by the daemon after verifying the caller.
    if req.extensions().get::<AuthPrincipal>().is_some() {
        return next.run(req).await;
    }
    let provided = extract_api_token(req.headers());
    if !args0_core::config::verify_api_token(state.api_token(), provided) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer realm=\"args0\"")],
            "missing or invalid API authorization token",
        )
            .into_response();
    }
    next.run(req).await
}

/// Single-project router (kept for the standalone/test entry point); identical to
/// [`project_router`].
#[cfg_attr(not(test), allow(dead_code))]
pub fn router(state: AppState) -> Router {
    project_router(state)
}

/// Per-project API + `/ws` router. The multi-project daemon dispatches
/// `/api/p/{project_id}/...` here after authenticating the caller (SEC-1, SEC-5).
pub fn project_router(state: AppState) -> Router {
    let checks_router = Router::new()
        .route(
            "/api/worktrees/{slug}/checks",
            get(get_worktree_checks_api),
        )
        .route(
            "/api/worktrees/{slug}/checks/run",
            post(run_worktree_checks_api),
        )
        .route(
            "/api/worktrees/{slug}/checks/history",
            get(worktree_check_history_api),
        )
        .route(
            "/api/worktrees/{slug}/background",
            get(worktree_background_api),
        )
        .route("/api/checks", get(get_checks_config_api).put(update_checks_config_api))
        .route("/api/checks/runs/{id}", get(get_check_run_api))
        .route("/api/checks/runs/{id}/cancel", post(cancel_check_run_api))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_api_auth,
        ));

    // M8: managed preview services. Control plane only — the preview proxy itself is served
    // exclusively on the separate preview listener (SEC-7), never on this router.
    let services_router = Router::new()
        .route(
            "/api/services",
            get(get_services_config_api).put(update_services_config_api),
        )
        .route(
            "/api/worktrees/{slug}/services",
            get(get_worktree_services_api),
        )
        .route(
            "/api/worktrees/{slug}/services/{name}/start",
            post(start_worktree_service_api),
        )
        .route(
            "/api/worktrees/{slug}/services/{name}/stop",
            post(stop_worktree_service_api),
        )
        .route(
            "/api/worktrees/{slug}/services/{name}/restart",
            post(restart_worktree_service_api),
        )
        .route(
            "/api/worktrees/{slug}/services/{name}/logs",
            get(worktree_service_logs_api),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_api_auth,
        ));

    let repo_analysis_router = Router::new()
        .route("/api/optimizer/repo-analysis", get(repo_analysis_api))
        .route("/api/optimizer/repo-analysis/refresh", post(refresh_repo_analysis_api))
        .route(
            "/api/optimizer/offload-opportunities",
            get(offload_opportunities_api),
        )
        .route(
            "/api/optimizer/promotion-report",
            get(promotion_report_api),
        )
        .route(
            "/api/optimizer/review-dispositions",
            get(list_review_dispositions_api).post(record_review_disposition_api),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_api_auth,
        ));

    let scratchpad_router = Router::new()
        .route(
            "/api/scratchpad",
            get(list_scratchpad_items_api).post(create_scratchpad_item_api),
        )
        .route(
            "/api/scratchpad/clear-done",
            post(clear_done_scratchpad_items_api),
        )
        .route(
            "/api/scratchpad/{id}",
            patch(update_scratchpad_item_api).delete(delete_scratchpad_item_api),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_api_auth,
        ));

    let message_pin_router = Router::new()
        .route("/api/messages/{id}/pin", put(update_message_pin))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_api_auth,
        ));

    let config_reload_router = Router::new()
        .route("/api/project/config/reload", post(reload_project_config_api))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_api_auth,
        ));

    Router::new()
        .route("/api/health", get(health))
        .route(
            "/api/project/profile",
            get(get_project_profile_api)
                .post(update_project_profile_api)
                .put(update_project_profile_api),
        )
        .route("/api/search", get(search))
        .route(
            "/api/conversations",
            get(list_conversations_api).post(create_conversation_api),
        )
        .route(
            "/api/conversations/groups/{name}",
            patch(update_conversation_group_api),
        )
        .route(
            "/api/conversations/{id}",
            get(get_conversation_api)
                .patch(update_conversation_api)
                .delete(delete_conversation_api),
        )
        .route(
            "/api/attachments",
            post(upload_attachment_api)
                .layer(DefaultBodyLimit::max(MAX_DOCUMENT_ATTACHMENT_BYTES as usize + 64 * 1024)),
        )
        .route("/api/attachments/stats", get(attachment_stats_api))
        .route("/api/attachments/gc", post(gc_attachments_api))
        .route("/api/attachments/{hash}", get(get_attachment_api))
        .route("/api/messages", get(list_messages_api))
        .route("/api/messages/{id}/diff", get(get_message_diff))
        .route("/api/messages/{id}/verdict", put(update_message_verdict))
        .route("/api/ledger", get(query_ledger).post(create_ledger_entry))
        .route(
            "/api/ledger/{id}",
            put(update_ledger_entry).delete(delete_ledger_entry),
        )
        .route("/api/files", get(get_files))
        .route(
            "/api/files/content",
            get(get_file_content).put(put_file_content),
        )
        .route("/api/files/raw", get(get_file_raw))
        .route(
            "/api/files/entry",
            post(create_file_entry_api).delete(delete_file_entry_api),
        )
        .route("/api/files/rename", post(rename_file_entry_api))
        .route("/api/files/status", get(get_files_git_status))
        .route("/api/blobs/{hash}", get(get_blob))
        .route("/api/diffs", get(list_diffs))
        .route("/api/repo/status", get(get_repo_status_api))
        .route("/api/repo/push", post(push_origin_main_api))
        .route("/api/worktrees", get(list_worktrees))
        .route("/api/worktrees/{slug}", delete(delete_worktree_api))
        .route("/api/worktrees/{slug}/status", get(get_worktree_status))
        .route("/api/worktrees/{slug}/diff", get(get_worktree_file_diff))
        .route("/api/worktrees/{slug}/commit", post(commit_worktree_api))
        .route(
            "/api/worktrees/{slug}/commit-message",
            post(generate_commit_message_api),
        )
        .route("/api/worktrees/{slug}/promote", post(promote_worktree_api))
        .route("/api/worktrees/{slug}/sync", post(sync_worktree_api))
        .route("/api/worktrees/{slug}/discard", post(discard_worktree_api))
        .route("/api/roles", get(get_roles).put(update_roles))
        .route("/api/roles/preview-route", post(preview_role_route_api))
        .route("/api/acp/catalogs", get(list_catalogs))
        .route("/api/acp/probe", post(probe_catalogs))
        .route("/api/acp/quota", get(list_quotas))
        .route("/api/acp/quota/refresh", post(refresh_quotas))
        .route("/api/acp/away-mode", put(update_away_mode))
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
        .route("/api/optimizer/metrics", get(optimizer_metrics_api))
        .route(
            "/api/conversations/{id}/session-warmth",
            get(conversation_session_warmth_api),
        )
        .route(
            "/api/optimizer/config",
            get(get_optimizer_config_api).put(update_optimizer_config_api),
        )
        .route("/api/optimizer/probe", post(probe_optimizer_plugin_api))
        .route("/api/optimizer/test", post(test_optimizer_pipeline_api))
        .route("/api/runners", get(list_runners_api).post(create_runner_api))
        .route("/api/runners/probe", post(probe_runners_api))
        .route(
            "/api/runners/{id}",
            put(update_runner_api).delete(delete_runner_api),
        )
        .route("/api/runners/{id}/worktrees", get(runner_worktrees_api))
        .route(
            "/api/runners/{id}/worktrees/{slug}/status",
            get(runner_worktree_status_api),
        )
        .route(
            "/api/runners/{id}/reset-session",
            post(runner_reset_session_api),
        )
        .route("/api/questions", get(list_questions_api))
        .route(
            "/api/questions/{request_id}/respond",
            post(respond_question_api),
        )
        .route(
            "/api/messages/{id}/answer-question",
            post(answer_message_question_api),
        )
        .route("/api/delegations", get(list_delegations_api))
        .route(
            "/api/delegations/{request_id}/respond",
            post(respond_delegation_api),
        )
        .route(
            "/api/project/mcp",
            get(get_project_mcp).put(update_project_mcp),
        )
        .route(
            "/api/delegation/config",
            get(get_delegation_config_api).put(update_delegation_config_api),
        )
        .route("/ws", get(ws_handler))
        .merge(checks_router)
        .merge(services_router)
        .merge(repo_analysis_router)
        .merge(scratchpad_router)
        .merge(message_pin_router)
        .merge(config_reload_router)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            enforce_trusted_origin,
        ))
        .with_state(state)
}

async fn reload_project_config_api(State(state): State<AppState>) -> Response {
    match state.reload_config().await {
        Ok(report) => Json(report).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("{err:#}") })),
        )
            .into_response(),
    }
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

async fn get_project_profile_api(State(state): State<AppState>) -> Json<ProjectProfileResponse> {
    let cfg = state.config_snapshot();
    let cfg_path = state.project_root.join(".args0").join("config.toml");
    let config_exists = cfg_path.is_file();
    let detected = detect_repo_dev_defaults(&state.project_root);
    Json(ProjectProfileResponse {
        profile: cfg.profile,
        config_exists,
        config_path: cfg_path.to_string_lossy().into_owned(),
        project_root: state.project_root.to_string_lossy().into_owned(),
        kernel_enabled: cfg.kernel.enabled,
        artifacts_enabled: cfg.artifacts.enabled,
        detected_stacks: detected.stacks,
        detected_worktree: detected.worktree,
        worktree: cfg.worktree,
    })
}

async fn update_project_profile_api(
    State(state): State<AppState>,
    Json(req): Json<UpdateProjectProfileRequest>,
) -> impl IntoResponse {
    let cfg_path = state.project_root.join(".args0").join("config.toml");
    let config_exists = cfg_path.is_file();
    let apply_defaults = req.apply_defaults.unwrap_or(!config_exists);

    let cfg_to_save = {
        let mut cfg = state.config.write().unwrap();
        cfg.apply_profile(&state.project_root, req.profile, apply_defaults);
        if let Some(ke) = req.kernel_enabled {
            cfg.kernel.enabled = ke;
        }
        if let Some(ae) = req.artifacts_enabled {
            cfg.artifacts.enabled = ae;
        }
        cfg.clone()
    };

    let saved_path = match cfg_to_save.save(&state.project_root) {
        Ok(p) => p,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed saving config.toml: {err}"),
            )
                .into_response();
        }
    };

    state.repo_analysis.wake();
    state.sessions.reset_all_sessions().await;
    if !cfg_to_save.kernel.enabled {
        let _ = state.kernel.stop(&state).await;
    }

    let target_main_title = match req.profile {
        WorkspaceProfile::Dev => "Main Thread",
        WorkspaceProfile::Research => "Main Research Stream",
    };
    if let Ok(Some(main_conv)) = state.store.get_conversation("main") {
        let is_default_title = main_conv.title == "Main Research Stream" || main_conv.title == "Main Thread";
        let has_messages = state
            .store
            .list_messages(Some("main"), 1)
            .map(|msgs| !msgs.is_empty())
            .unwrap_or(true);
        if is_default_title
            && !has_messages
            && main_conv.title != target_main_title
            && state
                .store
                .update_conversation("main", Some(target_main_title), None)
                .is_ok()
        {
            if let Ok(Some(main_conv)) = state.store.get_conversation("main") {
                broadcast_conversation_upsert(&state, &main_conv);
            }
        }
    }

    let effective_verify_role = cfg_to_save.effective_verify_role();
    let detected = detect_repo_dev_defaults(&state.project_root);
    state.broadcast_json(&serde_json::json!({
        "type": "profile_updated",
        "profile": cfg_to_save.profile,
        "config_exists": true,
        "roles": cfg_to_save.roles,
        "default_role": cfg_to_save.default_role,
        "verify_role": effective_verify_role,
        "worktree_scope": cfg_to_save.worktree_scope,
        "git_policy": cfg_to_save.git_policy,
        "kernel_enabled": cfg_to_save.kernel.enabled,
        "artifacts_enabled": cfg_to_save.artifacts.enabled,
        "worktree_config": cfg_to_save.worktree,
    }));

    Json(ProjectProfileResponse {
        profile: cfg_to_save.profile,
        config_exists: true,
        config_path: saved_path.to_string_lossy().into_owned(),
        project_root: state.project_root.to_string_lossy().into_owned(),
        kernel_enabled: cfg_to_save.kernel.enabled,
        artifacts_enabled: cfg_to_save.artifacts.enabled,
        detected_stacks: detected.stacks,
        detected_worktree: detected.worktree,
        worktree: cfg_to_save.worktree,
    })
    .into_response()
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
    let verify_role = cfg.effective_verify_role();
    Json(RolesResponse {
        default_role: cfg.default_role,
        verify_role,
        worktree_scope: cfg.worktree_scope,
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
        role.runner_node = match normalize_opt_str(role.runner_node) {
            Some(node) if node.eq_ignore_ascii_case("local") => None,
            Some(node) => match validate_runner_id(&node) {
                Ok(valid) => Some(valid),
                Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
            },
            None => None,
        };
        if !role.routing.soft_warn_percent.is_finite()
            || !role.routing.hard_block_percent.is_finite()
            || role.routing.soft_warn_percent < 0.0
            || role.routing.soft_warn_percent > role.routing.hard_block_percent
            || role.routing.hard_block_percent > 100.0
        {
            return (
                StatusCode::BAD_REQUEST,
                format!(
                    "role `{}` has invalid routing quota thresholds (must satisfy 0.0 <= soft_warn_percent <= hard_block_percent <= 100.0)",
                    role.name
                ),
            )
                .into_response();
        }
        if !role.models.is_empty() {
            let mut seen_bindings = HashSet::new();
            let mut any_enabled = false;
            for binding in &mut role.models {
                let valid_id = match args0_core::models::validate_binding_id(&binding.id) {
                    Ok(id) => id,
                    Err(err) => {
                        return (
                            StatusCode::BAD_REQUEST,
                            format!("role `{}`: {err}", role.name),
                        )
                            .into_response();
                    }
                };
                if !seen_bindings.insert(valid_id.to_ascii_lowercase()) {
                    return (
                        StatusCode::BAD_REQUEST,
                        format!(
                            "role `{}` has duplicate model binding id `{valid_id}`",
                            role.name
                        ),
                    )
                        .into_response();
                }
                binding.id = valid_id;
                binding.model = normalize_opt_str(binding.model.take());
                binding.thinking_level = normalize_opt_str(binding.thinking_level.take());
                binding.agent_mode = normalize_opt_str(binding.agent_mode.take());
                binding.family =
                    normalize_opt_str(binding.family.take()).map(|f| f.to_ascii_lowercase());
                binding.quota_pool = normalize_opt_str(binding.quota_pool.take());
                binding.description = normalize_opt_str(binding.description.take());
                binding.runner_node = match normalize_opt_str(binding.runner_node.take()) {
                    Some(node) if node.eq_ignore_ascii_case("local") => None,
                    Some(node) => match validate_runner_id(&node) {
                        Ok(valid) => Some(valid),
                        Err(err) => {
                            return (StatusCode::BAD_REQUEST, err.to_string()).into_response()
                        }
                    },
                    None => None,
                };
                if binding.enabled {
                    any_enabled = true;
                }
            }
            if !any_enabled {
                return (
                    StatusCode::BAD_REQUEST,
                    format!(
                        "role `{}` must have at least one enabled model binding",
                        role.name
                    ),
                )
                    .into_response();
            }
        }
        normalized.push(role);
    }

    let (cfg_to_save, reset_roles, reset_bindings) = {
        let mut cfg = state.config.write().unwrap();
        let old_roles = cfg.roles.clone();
        let mut to_reset_roles: Vec<String> = Vec::new();
        let mut to_reset_bindings: Vec<(String, String)> = Vec::new();
        for old in &old_roles {
            let new_match = normalized
                .iter()
                .find(|r| r.name.eq_ignore_ascii_case(&old.name));
            match new_match {
                None => to_reset_roles.push(old.name.clone()),
                Some(new_r) if !old.role_behavior_key_eq(new_r) => {
                    to_reset_roles.push(old.name.clone());
                }
                Some(new_r) => {
                    let old_bindings = old.effective_bindings();
                    let new_bindings = new_r.effective_bindings();
                    for ob in &old_bindings {
                        let nb = new_bindings
                            .iter()
                            .find(|b| b.id.eq_ignore_ascii_case(&ob.id));
                        let changed = match nb {
                            None => true,
                            Some(nb) => {
                                new_r.materialized_config_signature(nb)
                                    != old.materialized_config_signature(ob)
                                    || nb.runner_node != ob.runner_node
                            }
                        };
                        if changed {
                            to_reset_bindings.push((old.name.clone(), ob.id.clone()));
                        }
                    }
                }
            }
        }
        for new_r in &normalized {
            if !old_roles
                .iter()
                .any(|old| old.name.eq_ignore_ascii_case(&new_r.name))
            {
                to_reset_roles.push(new_r.name.clone());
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

        let requested_verify = req
            .verify_role
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|wanted| {
                normalized
                    .iter()
                    .find(|r| r.name.eq_ignore_ascii_case(wanted))
                    .map(|r| r.name.clone())
            });
        let kept_verify = cfg
            .verify_role
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|wanted| {
                normalized
                    .iter()
                    .find(|r| r.name.eq_ignore_ascii_case(wanted))
                    .map(|r| r.name.clone())
            });
        let next_verify = if req.verify_role.is_some() {
            requested_verify
        } else {
            kept_verify
        };

        let scope_changed = req
            .worktree_scope
            .is_some_and(|next| next != cfg.worktree_scope);
        if let Some(next_scope) = req.worktree_scope {
            cfg.worktree_scope = next_scope;
        }
        cfg.roles = normalized;
        cfg.default_role = next_default;
        cfg.verify_role = next_verify;
        if scope_changed {
            for r in &cfg.roles {
                if r.worktree_scope.is_none()
                    && !to_reset_roles.iter().any(|n| n.eq_ignore_ascii_case(&r.name))
                {
                    to_reset_roles.push(r.name.clone());
                }
            }
        }
        (cfg.clone(), to_reset_roles, to_reset_bindings)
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

    for role_name in &reset_roles {
        state.sessions.reset_all_sessions_for_role(role_name).await;
        let _ = state.store.delete_agent_sessions_for_role(role_name);
    }
    for (role_name, binding_id) in &reset_bindings {
        if reset_roles
            .iter()
            .any(|r| r.eq_ignore_ascii_case(role_name))
        {
            continue;
        }
        state
            .sessions
            .reset_all_sessions_for_role_binding(role_name, binding_id)
            .await;
        let _ = state
            .store
            .delete_agent_sessions_for_role_binding(role_name, binding_id);
    }

    let effective_verify_role = cfg_to_save.effective_verify_role();
    state.broadcast_json(&serde_json::json!({
        "type": "roles_updated",
        "roles": cfg_to_save.roles,
        "default_role": cfg_to_save.default_role,
        "verify_role": effective_verify_role,
        "worktree_scope": cfg_to_save.worktree_scope,
    }));

    Json(RolesResponse {
        default_role: cfg_to_save.default_role,
        verify_role: effective_verify_role,
        worktree_scope: cfg_to_save.worktree_scope,
        roles: cfg_to_save.roles,
        config_path: config_path.to_string_lossy().into_owned(),
    })
    .into_response()
}

#[derive(Deserialize)]
struct PreviewRouteRequest {
    #[serde(default = "default_conv_id")]
    conversation_id: String,
    role: String,
    #[serde(default)]
    tier: Option<args0_core::models::ModelTier>,
    #[serde(default)]
    binding_id: Option<String>,
    #[serde(default)]
    mode: Option<SessionMode>,
}

async fn preview_role_route_api(
    State(state): State<AppState>,
    Json(req): Json<PreviewRouteRequest>,
) -> impl IntoResponse {
    let cfg = state.config_snapshot();
    let Some(role) = cfg
        .roles
        .iter()
        .find(|r| r.name.eq_ignore_ascii_case(req.role.trim()))
        .cloned()
    else {
        return (
            StatusCode::NOT_FOUND,
            format!("role `{}` not found", req.role.trim()),
        )
            .into_response();
    };
    let effective_mode = req.mode.unwrap_or_else(|| role.default_mode.clone());
    let now_ms = chrono::Utc::now().timestamp_millis();
    let conversation = state.store.get_conversation(&req.conversation_id).ok().flatten();
    let warm_bindings = conversation.as_ref().map_or_else(Vec::new, |conv| {
        state.sessions.warm_bindings_for_role(&req.conversation_id, Some(&conv.incarnation), &role.name)
    });
    let saved_sessions = state
        .store
        .list_agent_sessions(&req.conversation_id, &role.name)
        .unwrap_or_default();
    let thread_binding_ids =
        crate::routing::collect_thread_binding_ids(&warm_bindings, &saved_sessions);
    let author_families = if role.role_class == args0_core::models::RoleClass::Reviewer {
        let reviewer_roles: Vec<String> = cfg
            .roles
            .iter()
            .filter(|r| r.role_class == args0_core::models::RoleClass::Reviewer)
            .map(|r| r.name.clone())
            .collect();
        state
            .store
            .recent_thread_author_families(&req.conversation_id, &reviewer_roles, 8)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let quotas = state.provider_quotas.lock().unwrap().clone();
    let cooled_down_bindings = state.active_binding_cooldowns_for_role(&role, now_ms);
    let route_req = crate::routing::RouteRequest {
        explicit_binding_id: normalize_opt_str(req.binding_id),
        requested_tier: req.tier,
        effective_mode,
        allow_failover_on_explicit: false,
        slice_id: None,
        is_new_slice: false,
        warm_bindings,
        thread_binding_ids,
        author_families,
        cooled_down_bindings,
        exclude_binding_ids: Vec::new(),
        now_ms,
        excluded_tier: None,
    };
    match crate::routing::resolve_role_binding(
        &role,
        &route_req,
        |provider, binding_runner| {
            if role.models.is_empty() {
                return true;
            }
            let effective_runner = binding_runner
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| role.runner_node.as_deref().map(str::trim).filter(|s| !s.is_empty()));
            if effective_runner.is_some_and(|n| !n.eq_ignore_ascii_case("local")) {
                return true;
            }
            args0_acp::client::resolve_effective_command(&cfg.acp, provider)
                .is_some_and(|s| binary_exists(&s.program))
        },
        &quotas,
        &cfg.optimizer.session,
        &crate::routing::DeterministicScorer,
    ) {
        Ok(resolved) => Json(serde_json::json!({
            "binding_id": resolved.binding.id,
            "provider": resolved.binding.provider,
            "model": resolved.binding.model,
            "tier": resolved.binding.tier,
            "family": resolved.effective_family,
            "selection_reason": resolved.selection_reason,
            "quota_health": resolved.quota_health,
            "warnings": resolved.warnings,
        }))
        .into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err).into_response(),
    }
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
        let st = state.clone();
        let overrides = req.config_overrides.clone();
        handles.push(tokio::spawn(async move {
            let cat = probe_provider_catalog(
                &name,
                &spec,
                &st.project_root,
                &overrides,
                PROBE_TIMEOUT,
            )
            .await;
            if persist_base {
                st.set_catalog(cat.clone());
                st.broadcast_json(&serde_json::json!({
                    "type": "provider_catalog",
                    "catalog": cat,
                }));
                sync_quota_after_catalog_probe(&st, &name, &spec, &cat).await;
            }
            cat
        }));
    }

    let mut results = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(cat) = h.await {
            results.push(cat);
        }
    }

    Json(results).into_response()
}

async fn list_quotas(State(state): State<AppState>) -> Json<Vec<ProviderQuota>> {
    Json(state.snapshot_quotas())
}

async fn refresh_quotas(
    State(state): State<AppState>,
    req: Option<Json<QuotaRefreshRequest>>,
) -> impl IntoResponse {
    let req = req.map(|Json(r)| r).unwrap_or_default();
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

    {
        let mut map = state.provider_quotas.lock().unwrap();
        for (name, spec) in &targets {
            let available = binary_exists(&spec.program);
            let entry = map
                .entry(name.clone())
                .or_insert_with(|| ProviderQuota::initial(name, available));
            entry.available = available;
            entry.loading = true;
            let snapshot = entry.clone();
            state.broadcast_json(&serde_json::json!({
                "type": "provider_quota",
                "quota": snapshot,
            }));
        }
    }

    let mut handles = Vec::with_capacity(targets.len());
    for (name, spec) in targets {
        let st = state.clone();
        handles.push(tokio::spawn(async move {
            let q = probe_provider_quota(&name, &spec, &st.project_root, QUOTA_PROBE_TIMEOUT).await;
            st.set_quota(q.clone());
            st.broadcast_json(&serde_json::json!({
                "type": "provider_quota",
                "quota": q,
            }));
            q
        }));
    }

    let mut results = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(q) = h.await {
            results.push(q);
        }
    }

    Json(results).into_response()
}

pub(crate) async fn sync_quota_after_catalog_probe(
    state: &AppState,
    provider: &str,
    spec: &AcpCommandSpec,
    catalog: &ProviderCatalog,
) {
    if !catalog.available {
        let q = ProviderQuota {
            provider: provider.to_string(),
            display_name: provider_display_name(provider),
            available: false,
            supported: false,
            source: "none".to_string(),
            loading: false,
            fetched: true,
            updated_at_ms: Some(unix_now_ms()),
            error: catalog.error.clone(),
            pools: Vec::new(),
        };
        state.set_quota(q.clone());
        state.broadcast_json(&serde_json::json!({
            "type": "provider_quota",
            "quota": q,
        }));
    } else if let Some(pools) = catalog.initial_quota_pools.clone() {
        let q = ProviderQuota {
            provider: provider.to_string(),
            display_name: provider_display_name(provider),
            available: true,
            supported: true,
            source: "acp".to_string(),
            loading: false,
            fetched: true,
            updated_at_ms: Some(unix_now_ms()),
            error: None,
            pools,
        };
        state.set_quota(q.clone());
        state.broadcast_json(&serde_json::json!({
            "type": "provider_quota",
            "quota": q,
        }));
    } else if agy_usage_command_args(provider, spec).is_some()
        || opencode_usage_command_args(provider, spec).is_some()
    {
        let q = probe_cli_usage(provider, spec, &state.project_root, QUOTA_PROBE_TIMEOUT).await;
        state.set_quota(q.clone());
        state.broadcast_json(&serde_json::json!({
            "type": "provider_quota",
            "quota": q,
        }));
    } else if catalog.probed && catalog.error.is_none() && !catalog.supports_quota {
        let q = ProviderQuota {
            provider: provider.to_string(),
            display_name: provider_display_name(provider),
            available: true,
            supported: false,
            source: "none".to_string(),
            loading: false,
            fetched: true,
            updated_at_ms: Some(unix_now_ms()),
            error: None,
            pools: Vec::new(),
        };
        state.set_quota(q.clone());
        state.broadcast_json(&serde_json::json!({
            "type": "provider_quota",
            "quota": q,
        }));
    }
}

#[derive(Deserialize)]
struct AwayModeRequest {
    away_mode: bool,
}

/// Answer given to agent questions that were pending when the user switched Away mode on.
pub(crate) const AWAY_AUTO_ANSWER: &str = "The user is away and can't answer right now. Choose \
the safest reasonable option yourself, continue, and state the assumption you made in your summary.";

fn away_mode_toggle_notice(on: bool) -> String {
    if on {
        format!(
            "[args0 away mode on] The user switched Away mode on while you were working. \
             From now on: {}",
            args0_core::packet::AWAY_MODE_GUIDANCE
        )
    } else {
        "[args0 away mode off] The user is back. Ask about preferences and consequential \
         choices as usual."
            .to_string()
    }
}

async fn update_away_mode(
    State(state): State<AppState>,
    Json(req): Json<AwayModeRequest>,
) -> impl IntoResponse {
    // Serializes store write + flag swap so concurrent toggles can't leave them disagreeing.
    static TOGGLE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = TOGGLE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Local project state only: never written to the tracked `.args0/config.toml`.
    let value = if req.away_mode { "true" } else { "false" };
    if let Err(err) = state.store.set_setting(crate::state::AWAY_MODE_SETTING, value) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to save away mode: {err}"),
        )
            .into_response();
    }
    let previous = state
        .away_mode
        .swap(req.away_mode, std::sync::atomic::Ordering::SeqCst);
    state.broadcast_json(&serde_json::json!({
        "type": "away_mode_updated",
        "away_mode": req.away_mode,
    }));
    if previous != req.away_mode {
        // Turns already running pick this up on their next args0 tool result.
        state.mcp.push_system_notice_to_active(&away_mode_toggle_notice(req.away_mode));
        if req.away_mode {
            let pending: Vec<String> = state.pending_questions.lock().unwrap().keys().cloned().collect();
            for request_id in pending {
                // Already answered by the user in the meantime: NOT_FOUND is fine to ignore.
                let _ = resolve_pending_question(
                    &state,
                    &request_id,
                    Vec::new(),
                    Vec::new(),
                    Some(AWAY_AUTO_ANSWER.to_string()),
                    false,
                );
            }
        }
    }
    StatusCode::NO_CONTENT.into_response()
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
        config_path: cfg
            .acp
            .layers
            .as_ref()
            .map(|l| l.user_config_path.clone())
            .unwrap_or_else(|| state.project_root.join(".args0").join("config.toml"))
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

    let outcome: Result<
        (args0_core::config::ProjectConfig, AcpCommandSpec),
        axum::response::Response,
    > = (|| {
        let mut cfg = state.config.write().unwrap();
        let spec = merge_agent_update(
            cfg.acp.provider_spec(&provider),
            program.clone(),
            req.args,
            req.env,
        );
        let user_written = match cfg.acp.set_user_provider_spec(
            &provider,
            spec.clone(),
            UserSpecWrite::DiffFromProject,
        ) {
            Ok(written) => written.is_some(),
            Err(err) => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed saving user config: {err:#}"),
                )
                    .into_response());
            }
        };
        // Project-scoped changes (always including an explicitly sent permission setting,
        // so a retry after a failed save cannot report success) are saved while the config
        // lock is held: the new value is published only after it is on disk, and concurrent
        // updates publish in the same order they were written.
        if !user_written || req.auto_approve_permissions.is_some() {
            let mut next = cfg.clone();
            if let Some(auto) = req.auto_approve_permissions {
                next.acp.auto_approve_permissions = auto;
            }
            if let Err(err) = next.save(&state.project_root) {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed saving config.toml: {err}"),
                )
                    .into_response());
            }
            cfg.acp.auto_approve_permissions = next.acp.auto_approve_permissions;
        }
        Ok((cfg.clone(), spec))
    })();
    // The user-config write (if any) already happened; propagate it either way.
    crate::state::propagate_user_acp_layer(&state.config).await;
    let (cfg_to_save, spec) = match outcome {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let effective = resolve_provider_spec(&cfg_to_save.acp, &provider).unwrap_or(spec);
    let available = binary_exists(&effective.program);
    let catalog = ProviderCatalog::unprobed(&provider, &effective.program, available);
    state.set_catalog(catalog.clone());
    let quota = ProviderQuota::initial(&provider, available);
    state.set_quota(quota.clone());
    state.sessions.reset_all_sessions().await;

    state.broadcast_json(&serde_json::json!({
        "type": "acp_updated",
        "acp": state.acp_availability(),
        "catalog": catalog,
    }));
    state.broadcast_json(&serde_json::json!({
        "type": "provider_quota",
        "quota": quota,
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
        match cfg.acp.remove_custom_provider(&provider) {
            Ok(Some(project_changed)) => project_changed.then(|| cfg.clone()),
            Ok(None) => {
                return (StatusCode::NOT_FOUND, "Custom agent not found").into_response();
            }
            Err(err) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed saving user config: {err:#}"),
                )
                    .into_response();
            }
        }
    };
    crate::state::propagate_user_acp_layer(&state.config).await;

    // Only providers declared in the project file (or unlayered configs) need a project save.
    if let Some(Err(err)) = cfg_to_save
        .as_ref()
        .map(|cfg| cfg.save(&state.project_root))
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed saving config.toml: {err}"),
        )
            .into_response();
    }

    state.remove_catalog(&provider);
    state.remove_quota(&provider);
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
    sync_quota_after_catalog_probe(&state, &provider, &spec, &cat).await;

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
            let spec = resolve_provider_spec(&cfg.acp, &provider_key);
            let spec_available = spec.as_ref().is_some_and(|s| binary_exists(&s.program));
            let installed_version =
                spec.and_then(|s| installed_version(a, &s.program, agents_dir));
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
                update_available: update_available(a, installed_version.as_deref()),
                installed_version,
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
        // Registry installs are machine-wide by intent: store the complete spec even when
        // it matches this project's, so every other project gets it too.
        match cfg
            .acp
            .set_user_provider_spec(&provider_key, spec.clone(), UserSpecWrite::Full)
        {
            Ok(written) => written.is_none().then(|| cfg.clone()),
            Err(err) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed saving user config: {err:#}"),
                )
                    .into_response();
            }
        }
    };

    crate::state::propagate_user_acp_layer(&state.config).await;

    // Only unlayered (legacy) configs record the provider spec in the project file.
    if let Some(Err(err)) = cfg_to_save
        .as_ref()
        .map(|cfg| cfg.save(&state.project_root))
    {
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
    sync_quota_after_catalog_probe(&state, &provider_key, &spec, &cat).await;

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

/// Builds the spec for an Agents-panel update: `None` args/env keep the current values.
/// Sent args are trimmed and empties dropped.
fn merge_agent_update(
    current: Option<&AcpCommandSpec>,
    program: String,
    args: Option<Vec<String>>,
    env: Option<HashMap<String, String>>,
) -> AcpCommandSpec {
    AcpCommandSpec {
        program,
        args: match args {
            Some(args) => args
                .into_iter()
                .map(|a| a.trim().to_string())
                .filter(|a| !a.is_empty())
                .collect(),
            None => current.map(|c| c.args.clone()).unwrap_or_default(),
        },
        env: env.unwrap_or_else(|| current.map(|c| c.env.clone()).unwrap_or_default()),
    }
}

fn is_builtin_provider(provider: &str) -> bool {
    matches!(provider, "agy" | "claude-code" | "codex")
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

async fn get_message_diff(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<MessageDiffQuery>,
) -> impl IntoResponse {
    let Ok(Some(msg)) = state.store.get_message(id) else {
        return (StatusCode::NOT_FOUND, "message not found").into_response();
    };
    let Some(ref diff_blob) = msg.diff_blob else {
        return (StatusCode::NOT_FOUND, "message has no diff").into_response();
    };
    let Ok(bytes) = state.blobs.get(diff_blob) else {
        return (StatusCode::NOT_FOUND, "diff blob missing").into_response();
    };
    let full_diff = String::from_utf8_lossy(&bytes).into_owned();
    let (worktree, base_commit, files, additions, deletions) = extract_diff_meta(&msg);

    if let Some(ref target) = query.path {
        let max_bytes = if query.full {
            None
        } else {
            Some(query.max_bytes.unwrap_or(DEFAULT_MAX_DIFF_BYTES))
        };
        let Some((unified_diff, truncated, total_bytes)) =
            extract_file_diff(&full_diff, target, max_bytes)
        else {
            return (StatusCode::NOT_FOUND, "file diff not found in message diff").into_response();
        };
        return Json(MessageDiffResponse {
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
            truncated,
            total_bytes,
            omitted_files: 0,
            ignored_paths: Vec::new(),
        })
        .into_response();
    }

    let mut candidate_paths: Vec<String> = files
        .iter()
        .map(|f| normalize_rel_path(&f.path))
        .filter(|p| !p.is_empty())
        .collect();
    if candidate_paths.is_empty() {
        candidate_paths = extract_diff_paths(&full_diff);
    }

    let cfg = state.config_snapshot();
    let mut ignored_set = state.worktrees.check_ignored_paths(&candidate_paths).await;
    for p in &candidate_paths {
        if classify_path(p, &[], &cfg.ignore_paths) == PathPolicyStatus::Ignored {
            ignored_set.insert(p.clone());
        }
    }
    let mut ignored_paths: Vec<String> = ignored_set.iter().cloned().collect();
    ignored_paths.sort();

    if query.full {
        let total_bytes = full_diff.len();
        return Json(MessageDiffResponse {
            message_id: msg.id,
            role: msg.role,
            created_at: msg.created_at,
            diff_blob: diff_blob.clone(),
            worktree,
            base_commit,
            files,
            additions,
            deletions,
            unified_diff: full_diff,
            truncated: false,
            total_bytes,
            omitted_files: 0,
            ignored_paths,
        })
        .into_response();
    }

    let max_bytes = query.max_bytes.unwrap_or(DEFAULT_MAX_DIFF_BYTES);
    let trunc = truncate_unified_diff(
        &full_diff,
        max_bytes,
        DEFAULT_MAX_SINGLE_FILE_DIFF_BYTES,
        Some(&ignored_set),
    );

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
        unified_diff: trunc.unified_diff,
        truncated: trunc.truncated,
        total_bytes: trunc.total_bytes,
        omitted_files: trunc.omitted_files,
        ignored_paths,
    })
    .into_response()
}

async fn list_worktrees(State(state): State<AppState>) -> Json<Vec<WorktreeInfo>> {
    let wts = state.worktrees.list_worktrees().await.unwrap_or_default();
    Json(wts)
}

async fn get_repo_status_api(State(state): State<AppState>) -> impl IntoResponse {
    match state.worktrees.repo_status().await {
        Ok(status) => Json::<RepoStatusInfo>(status).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn push_origin_main_api(State(state): State<AppState>) -> impl IntoResponse {
    match state.worktrees.push_origin_main().await {
        Ok(pushed) => {
            state.broadcast_json(&serde_json::json!({
                "type": "worktrees_updated",
            }));
            Json::<PushResult>(pushed).into_response()
        }
        Err(err) => {
            let msg = err.to_string();
            let status = if msg.starts_with("CONFLICT:") {
                StatusCode::CONFLICT
            } else if msg.contains("timed out") {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, msg).into_response()
        }
    }
}

/// Without `limit`: every conversation (main first, newest activity next). With
/// `limit`: one page of non-main threads after `cursor`, as `{conversations, next_cursor}`.
async fn list_conversations_api(
    State(state): State<AppState>,
    Query(query): Query<ConversationsQuery>,
) -> axum::response::Response {
    let Some(limit) = query.limit else {
        return Json(state.store.list_conversations().unwrap_or_default()).into_response();
    };
    let after = match query.cursor.as_deref().filter(|c| !c.is_empty()) {
        Some(raw) => match decode_conversation_cursor(raw) {
            Some(cursor) => Some(cursor),
            None => return (StatusCode::BAD_REQUEST, "invalid cursor").into_response(),
        },
        None => None,
    };
    match state.store.list_conversations_page(limit, after) {
        Ok((conversations, next)) => Json(serde_json::json!({
            "conversations": conversations,
            "next_cursor": encode_conversation_cursor(next),
        }))
        .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn get_conversation_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.store.get_conversation(&id) {
        Ok(Some(conv)) => Json(conv).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "conversation not found").into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn create_conversation_api(
    State(state): State<AppState>,
    Json(req): Json<CreateConversationRequest>,
) -> impl IntoResponse {
    match state.store.create_conversation_in_group(
        req.id.as_deref(),
        &req.title,
        req.group_name.as_deref(),
    ) {
        Ok(conv) => {
            broadcast_conversation_upsert(&state, &conv);
            (StatusCode::CREATED, Json(conv)).into_response()
        }
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn update_conversation_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateConversationRequest>,
) -> impl IntoResponse {
    match state.store.update_conversation(
        &id,
        req.title.as_deref(),
        req.group_name.as_ref().map(|g| g.as_deref()),
    ) {
        Ok(Some(conv)) => {
            broadcast_conversation_upsert(&state, &conv);
            Json(conv).into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, "conversation not found").into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn update_conversation_group_api(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(req): Json<UpdateConversationGroupRequest>,
) -> impl IntoResponse {
    match state
        .store
        .rename_conversation_group(&name, req.new_name.as_deref())
    {
        Ok(updated) => {
            // Many threads may change; clients refetch the pages they hold.
            state.broadcast_json(&serde_json::json!({
                "type": "conversations_updated",
                "reload": true,
            }));
            Json(serde_json::json!({ "updated": updated })).into_response()
        }
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

#[derive(Deserialize, Default)]
struct GetAttachmentQuery {
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    download: Option<bool>,
}

async fn upload_attachment_api(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    if body.is_empty() {
        return (StatusCode::BAD_REQUEST, "attachment body is empty").into_response();
    }
    let raw_filename = headers
        .get("x-filename")
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            percent_encoding::percent_decode_str(s)
                .decode_utf8_lossy()
                .into_owned()
        })
        .unwrap_or_else(|| "attachment".to_string());
    let filename = raw_filename
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("attachment")
        .trim()
        .to_string();
    let filename = if filename.is_empty() {
        "attachment".to_string()
    } else {
        filename
    };
    let media_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let kind = AttachmentKind::from_media_type(&media_type);
    let size_bytes = body.len() as u64;
    if size_bytes > kind.max_bytes() {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "attachment '{}' ({} bytes) exceeds limit of {} bytes",
                filename,
                size_bytes,
                kind.max_bytes()
            ),
        )
            .into_response();
    }
    let blob_hash = match state.attachment_blobs.put(&body) {
        Ok(h) => h,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed storing attachment blob: {err}"),
            )
                .into_response();
        }
    };
    let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
    let att = MessageAttachment {
        id,
        blob_hash,
        filename,
        media_type,
        size_bytes,
        kind,
    };
    (StatusCode::OK, Json(att)).into_response()
}

async fn get_attachment_api(
    State(state): State<AppState>,
    Path(hash): Path<String>,
    Query(q): Query<GetAttachmentQuery>,
) -> impl IntoResponse {
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return (StatusCode::BAD_REQUEST, "invalid attachment hash").into_response();
    }
    let bytes = match state.attachment_blobs.get(&hash) {
        Ok(b) => b,
        Err(_) => return (StatusCode::NOT_FOUND, "attachment not found").into_response(),
    };
    let requested_mime = q
        .media_type
        .as_deref()
        .map(|s| s.split(';').next().unwrap_or(s).trim().to_ascii_lowercase())
        .unwrap_or_default();
    let is_safe_inline_image = matches!(
        requested_mime.as_str(),
        "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif"
    ) && !q.download.unwrap_or(false);
    let content_type = if is_safe_inline_image {
        requested_mime.as_str()
    } else {
        "application/octet-stream"
    };
    let safe_filename: String = q
        .filename
        .as_deref()
        .unwrap_or("attachment")
        .chars()
        .filter(|c| *c != '"' && *c != '\\' && !c.is_control())
        .collect();
    let disposition = if is_safe_inline_image {
        format!("inline; filename=\"{safe_filename}\"")
    } else {
        format!("attachment; filename=\"{safe_filename}\"")
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    if let Ok(val) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, val);
    }
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    (StatusCode::OK, headers, bytes).into_response()
}

async fn attachment_stats_api(State(state): State<AppState>) -> impl IntoResponse {
    match state.attachment_blobs.stats() {
        Ok(stats) => (StatusCode::OK, Json(stats)).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn gc_attachments_api(State(state): State<AppState>) -> impl IntoResponse {
    let empty = std::collections::HashSet::new();
    match state.run_attachment_gc(&empty) {
        Ok(report) => (StatusCode::OK, Json(report)).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn delete_conversation_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.store.delete_conversation(&id) {
        Ok(Some(deleted_incarnation)) => {
            let deleted_owner = format!("{id}#{deleted_incarnation}");
            if state.thread_queue.clear(&id) {
                broadcast_thread_queue(&state, &id);
            }
            let cfg = state.config_snapshot();
            state.sessions.reset_conversation_incarnation(&id, &deleted_incarnation).await;
            for node in cfg.runners.iter().filter(|node| node.enabled) {
                if let Some(runner) = state.runners.get_remote(&node.id) {
                    let conversation_id = id.clone();
                    let incarnation = deleted_incarnation.clone();
                    tokio::spawn(async move {
                        if let Err(error) = runner.delete_conversation(&conversation_id, Some(&incarnation)).await {
                            tracing::warn!(%conversation_id, %error, "remote conversation cleanup failed");
                        }
                    });
                }
            }
            let thread_slug = thread_worktree_slug(&id);
            if !state.has_active_run_in_worktree(&thread_slug) {
                if let Ok(detail) = state
                    .worktrees
                    .worktree_status(&thread_slug, &cfg.allowed_paths, &cfg.ignore_paths)
                    .await
                {
                    if detail.dirty_files == 0 && detail.ahead_of_repo_head == 0 {
                        if let Ok(wt_path) = state.worktrees.resolve_worktree_path(&thread_slug) {
                            state.sessions.reset_sessions_for_worktree(&wt_path).await;
                            let _ = state
                                .store
                                .delete_agent_sessions_for_worktree_path(&wt_path.to_string_lossy());
                        }
                        let closing = crate::services::close_worktree(&state, &thread_slug).await;
                        if closing.ready_for_removal(&thread_slug)
                            && state.worktrees.remove_worktree(&thread_slug, true).await.is_ok()
                        {
                            state.broadcast_json(&serde_json::json!({
                                "type": "worktrees_updated",
                            }));
                        }
                    }
                }
            }
            // Clean up staged attachments for this conversation across `workspace-repo` and any
            // retained (dirty/unmerged) worktrees.
            let _ = state.worktrees.cleanup_staged_attachments_all_worktrees(&id);
            for scratch_slug in state.worktrees.list_scratch_worktree_slugs() {
                let owned = || state.worktrees.scratch_owner(&scratch_slug)
                    .is_some_and(|(owner, _)| owner == deleted_owner || owner == id);
                if !owned() {
                    continue;
                }
                if state.has_active_run_in_worktree(&scratch_slug) {
                    let _ = crate::checks::rotate_scratch_generation(&state, &id, &scratch_slug);
                    continue;
                }
                let _lock = state.worktree_locks
                    .acquire(&scratch_slug, &uuid::Uuid::new_v4().to_string(), None).await;
                if !owned() {
                    continue;
                }
                let _ = crate::checks::rotate_scratch_generation(&state, &id, &scratch_slug);
                if let Ok(wt_path) = state.worktrees.resolve_scratch_worktree_path(&scratch_slug) {
                    state.sessions.reset_sessions_for_worktree(&wt_path).await;
                    let _ = state
                        .store
                        .delete_agent_sessions_for_worktree_path(&wt_path.to_string_lossy());
                    let closing = crate::services::close_worktree(&state, &scratch_slug).await;
                    if closing.ready_for_removal(&scratch_slug)
                        && state.worktrees.cleanup_worktree(&wt_path).await.is_ok()
                        && !wt_path.exists()
                    {
                        state.worktrees.clear_scratch_owner(&scratch_slug);
                    }
                }
            }
            state.broadcast_json(&serde_json::json!({
                "type": "conversations_updated",
                "deleted_id": id,
            }));
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, "conversation not found").into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn list_messages_api(
    State(state): State<AppState>,
    Query(query): Query<MessagesQuery>,
) -> Json<Vec<Message>> {
    let limit = query.limit.unwrap_or(200).clamp(1, 500);
    let msgs = if query.pinned == Some(true) {
        state
            .store
            .list_pinned_messages(query.conversation_id.as_deref(), limit)
            .unwrap_or_default()
    } else {
        state
            .store
            .list_messages(query.conversation_id.as_deref(), limit)
            .unwrap_or_default()
    };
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

    let prev_pinned_at = existing.meta.get("pinned_at").cloned();
    let mut meta = req.meta.unwrap_or(existing.meta);
    if let Some(pinned_at) = prev_pinned_at {
        meta.entry("pinned_at".into()).or_insert(pinned_at);
    }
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

async fn update_message_pin(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<UpdateMessagePinRequest>,
) -> impl IntoResponse {
    match state.store.set_message_pinned(id, req.pinned) {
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

fn file_mutation_error_response(err: FileMutationError) -> Response {
    match err {
        FileMutationError::Conflict {
            message,
            current_etag,
        } => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": message,
                "current_etag": current_etag,
            })),
        )
            .into_response(),
        FileMutationError::NotFound(msg) => (StatusCode::NOT_FOUND, msg).into_response(),
        FileMutationError::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg).into_response(),
        FileMutationError::Io(err) => {
            (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response()
        }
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
        list_files_with_options(
            &root,
            &label,
            query.dir.as_deref(),
            query.q.as_deref(),
            query.limit.unwrap_or(0),
            query.include_ignored,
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

async fn put_file_content(
    State(state): State<AppState>,
    Json(req): Json<PutFileContentRequest>,
) -> impl IntoResponse {
    let (root, _) = match resolve_files_root(&state, req.worktree.as_deref()) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let res = tokio::task::spawn_blocking(move || {
        write_file_content(
            &root,
            &req.path,
            &req.content,
            req.expected_etag.as_deref(),
            req.force,
            req.create_parents,
        )
    })
    .await;

    match res {
        Ok(Ok(saved)) => {
            state.broadcast_json(&serde_json::json!({ "type": "worktrees_updated" }));
            Json::<FileSaveResponse>(saved).into_response()
        }
        Ok(Err(err)) => file_mutation_error_response(err),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn create_file_entry_api(
    State(state): State<AppState>,
    Json(req): Json<CreateFileEntryRequest>,
) -> impl IntoResponse {
    let (root, _) = match resolve_files_root(&state, req.worktree.as_deref()) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let res = tokio::task::spawn_blocking(move || {
        create_entry(&root, &req.path, req.is_dir, req.content.as_deref())
    })
    .await;

    match res {
        Ok(Ok(entry)) => {
            state.broadcast_json(&serde_json::json!({ "type": "worktrees_updated" }));
            (StatusCode::CREATED, Json::<FileEntry>(entry)).into_response()
        }
        Ok(Err(err)) => file_mutation_error_response(err),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn rename_file_entry_api(
    State(state): State<AppState>,
    Json(req): Json<RenameFileEntryRequest>,
) -> impl IntoResponse {
    let (root, _) = match resolve_files_root(&state, req.worktree.as_deref()) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let res = tokio::task::spawn_blocking(move || rename_entry(&root, &req.from, &req.to)).await;

    match res {
        Ok(Ok(entry)) => {
            state.broadcast_json(&serde_json::json!({ "type": "worktrees_updated" }));
            Json::<FileEntry>(entry).into_response()
        }
        Ok(Err(err)) => file_mutation_error_response(err),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn delete_file_entry_api(
    State(state): State<AppState>,
    Query(query): Query<DeleteFileEntryQuery>,
) -> impl IntoResponse {
    let (root, _) = match resolve_files_root(&state, query.worktree.as_deref()) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let res = tokio::task::spawn_blocking(move || {
        delete_entry(&root, &query.path, query.recursive)
    })
    .await;

    match res {
        Ok(Ok(())) => {
            state.broadcast_json(&serde_json::json!({ "type": "worktrees_updated" }));
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Err(err)) => file_mutation_error_response(err),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn get_files_git_status(
    State(state): State<AppState>,
    Query(query): Query<FilesStatusQuery>,
) -> impl IntoResponse {
    let (root, _) = match resolve_files_root(&state, query.worktree.as_deref()) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let excludes = state.worktrees.extra_excludes_file(&root).await;
    match tokio::task::spawn_blocking(move || {
        git_status_map_with_excludes(&root, excludes.as_ref().map(|e| e.path()))
    })
    .await
    {
        Ok(status) => Json::<GitFileStatusResponse>(status).into_response(),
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
    let has_confirmed_verdict = verdicts
        .iter()
        .any(|m| m.verdict.as_ref().is_some_and(|v| v.verdict.is_passing()));

    Json(WorktreeStatusResponse {
        detail,
        diff_message_ids,
        verdicts,
        has_confirmed_verdict,
    })
    .into_response()
}

async fn get_worktree_file_diff(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Query(query): Query<WorktreeDiffQuery>,
) -> impl IntoResponse {
    let committed = matches!(query.kind.as_deref().map(str::trim), Some("committed"));
    let max_bytes = if query.full {
        None
    } else {
        Some(query.max_bytes.unwrap_or(DEFAULT_MAX_DIFF_BYTES))
    };
    match state
        .worktrees
        .worktree_file_diff(&slug, &query.path, committed, max_bytes)
        .await
    {
        Ok((unified_diff, truncated, total_bytes)) => Json(WorktreeFileDiffResponse {
            path: normalize_rel_path(&query.path),
            unified_diff,
            truncated,
            total_bytes,
        })
        .into_response(),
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

/// Stamps `committed_*` meta onto the worktree's diff messages (or `source_ids` when given)
/// and broadcasts `message_updated` / `worktrees_updated` so the Review Console refreshes.
pub(crate) fn record_worktree_commit(
    state: &AppState,
    slug: &str,
    committed: &CommitResult,
    source_ids: Vec<i64>,
) {
    let source_ids = if source_ids.is_empty() {
        state
            .store
            .list_diff_messages_for_worktree(slug, 50)
            .unwrap_or_default()
            .into_iter()
            .map(|m| m.id)
            .collect()
    } else {
        source_ids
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
}

async fn commit_worktree_api(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Json(req): Json<CommitWorktreeRequest>,
) -> impl IntoResponse {
    if state.has_active_writer_in_worktree(&slug) {
        return (
            StatusCode::CONFLICT,
            format!("CONFLICT: worktree `{slug}` has an active writer run in progress"),
        )
            .into_response();
    }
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

    state.worktrees.invalidate_shadow_index(&slug);
    state.worktree_locks.bump_checkout_generation(&slug);
    record_worktree_commit(&state, &slug, &committed, req.source_message_ids);

    Json::<CommitResult>(committed).into_response()
}

async fn generate_commit_message_api(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    body: Option<Json<GenerateCommitMessageRequest>>,
) -> impl IntoResponse {
    let req = body.map(|Json(v)| v).unwrap_or_default();
    match crate::commit_message::generate_commit_message(
        &state,
        &slug,
        &req.files,
        req.conversation_id.as_deref(),
        req.scope.as_deref(),
    )
    .await
    {
        Ok(generated) => Json(generated).into_response(),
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

async fn promote_worktree_api(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Json(req): Json<PromoteWorktreeRequest>,
) -> impl IntoResponse {
    if state.has_active_writer_in_worktree(&slug) {
        return (
            StatusCode::CONFLICT,
            format!("CONFLICT: worktree `{slug}` has an active writer run in progress"),
        )
            .into_response();
    }

    let cfg = state.config_snapshot();
    let res = state
        .worktrees
        .promote_worktree_with_options(
            &slug,
            req.mode,
            req.target_branch.as_deref(),
            &req.message,
            &req.files,
            &cfg.allowed_paths,
            &cfg.ignore_paths,
            req.allow_outside_allowed,
            PromoteOptions { squash: req.squash },
        )
        .await;

    let mut promoted = match res {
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

    state.worktrees.invalidate_shadow_index(&slug);
    state.worktree_locks.bump_checkout_generation(&slug);
    if req.mode == PromoteMode::Head {
        state.repo_analysis.wake();
    }

    if req.mode == PromoteMode::Head
        && req.remove_worktree_after
        && promoted.synced_to_head
        && !state.has_active_run_in_worktree(&slug)
    {
        if let Ok(detail) = state
            .worktrees
            .worktree_status(&slug, &cfg.allowed_paths, &cfg.ignore_paths)
            .await
        {
            if detail.dirty_files == 0 && detail.ahead_of_repo_head == 0 {
                if let Ok(wt_path) = state.worktrees.resolve_worktree_path(&slug) {
                    state.sessions.reset_sessions_for_worktree(&wt_path).await;
                    let _ = state
                        .store
                        .delete_agent_sessions_for_worktree_path(&wt_path.to_string_lossy());
                }
                let closing = crate::services::close_worktree(&state, &slug).await;
                if closing.ready_for_removal(&slug)
                    && state
                    .worktrees
                    .remove_worktree(&slug, req.delete_branch)
                    .await
                    .is_ok()
                {
                    promoted.worktree_removed = true;
                }
            }
        }
    }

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

async fn sync_worktree_api(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    body: Option<Json<SyncWorktreeRequest>>,
) -> impl IntoResponse {
    if state.has_active_run_in_worktree(&slug) {
        return (
            StatusCode::CONFLICT,
            format!("CONFLICT: worktree `{slug}` has an active agent run in progress"),
        )
            .into_response();
    }
    let strategy = body.map(|b| b.0.strategy).unwrap_or_default();
    match state.worktrees.sync_worktree(&slug, strategy).await {
        Ok(synced) => {
            state.worktrees.invalidate_shadow_index(&slug);
            state.worktree_locks.bump_checkout_generation(&slug);
            state.broadcast_json(&serde_json::json!({
                "type": "worktrees_updated",
            }));
            Json::<SyncResult>(synced).into_response()
        }
        Err(err) => {
            let msg = err.to_string();
            let status = if msg.starts_with("CONFLICT:") {
                StatusCode::CONFLICT
            } else if msg.contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, msg).into_response()
        }
    }
}

async fn discard_worktree_api(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    body: Option<Json<DiscardWorktreeRequest>>,
) -> impl IntoResponse {
    if state.has_active_run_in_worktree(&slug) {
        return (
            StatusCode::CONFLICT,
            format!("CONFLICT: worktree `{slug}` has an active agent run in progress"),
        )
            .into_response();
    }
    let reset_to_repo_head = body.map(|b| b.0.reset_to_repo_head).unwrap_or(false);
    match state
        .worktrees
        .discard_worktree(&slug, reset_to_repo_head)
        .await
    {
        Ok(()) => {
            state.worktrees.invalidate_shadow_index(&slug);
            state.worktree_locks.bump_checkout_generation(&slug);
            if reset_to_repo_head {
                state.repo_analysis.wake();
            }
            state.broadcast_json(&serde_json::json!({
                "type": "worktrees_updated",
            }));
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn delete_worktree_api(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Query(query): Query<DeleteWorktreeQuery>,
) -> impl IntoResponse {
    if state.has_active_run_in_worktree(&slug) {
        return (
            StatusCode::CONFLICT,
            format!("CONFLICT: worktree `{slug}` has an active agent run in progress"),
        )
            .into_response();
    }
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
    if !query.force && (detail.dirty_files > 0 || detail.ahead_of_repo_head > 0) {
        return (
            StatusCode::CONFLICT,
            format!(
                "CONFLICT: worktree `{slug}` has {} uncommitted file(s) and {} unmerged commit(s); merge, discard, or pass force=true",
                detail.dirty_files, detail.ahead_of_repo_head
            ),
        )
            .into_response();
    }
    if let Ok(wt_path) = state.worktrees.resolve_worktree_path(&slug) {
        state.sessions.reset_sessions_for_worktree(&wt_path).await;
        let _ = state
            .store
            .delete_agent_sessions_for_worktree_path(&wt_path.to_string_lossy());
    }
    let closing = crate::services::close_worktree(&state, &slug).await;
    if let Err(err) = closing.services_stopped() {
        return (
            StatusCode::CONFLICT,
            format!("CONFLICT: worktree `{slug}` was not removed because its services could not be stopped: {err}"),
        )
            .into_response();
    }
    match state
        .worktrees
        .remove_worktree(&slug, query.delete_branch)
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

struct EventTypeEnvelope {
    event_type: String,
}

impl<'de> Deserialize<'de> for EventTypeEnvelope {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct EnvelopeVisitor;

        impl<'de> serde::de::Visitor<'de> for EnvelopeVisitor {
            type Value = EventTypeEnvelope;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object with a string `type` field")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut event_type: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "type" {
                        if event_type.is_some() {
                            return Err(serde::de::Error::duplicate_field("type"));
                        }
                        event_type = Some(map.next_value::<String>()?);
                    } else {
                        let _ = map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                let event_type =
                    event_type.ok_or_else(|| serde::de::Error::missing_field("type"))?;
                Ok(EventTypeEnvelope { event_type })
            }
        }

        deserializer.deserialize_map(EnvelopeVisitor)
    }
}

/// Event-type prefixes only delivered to WebSocket clients that proved the API token
/// (checks expose command output; services expose logs, ports and preview URLs).
const PROTECTED_EVENT_PREFIXES: &[&str] = &[
    "check_", "checks_", "job_", "jobs_", "service_", "services_", "repo_analysis_",
];

fn is_protected_event(raw: &str) -> bool {
    let Ok(envelope) = serde_json::from_str::<EventTypeEnvelope>(raw) else {
        // Fail closed on non-JSON, non-object, duplicate `type`, missing `type`,
        // null `type`, or non-string `type` payloads.
        return true;
    };
    let event_type = envelope.event_type.as_str();
    if event_type.is_empty() || event_type.trim() != event_type {
        return true;
    }
    PROTECTED_EVENT_PREFIXES.iter().any(|prefix| {
        event_type
            .get(..prefix.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
    })
}

/// Snapshot fields only sent to authenticated WebSocket clients.
fn protected_snapshot_fields(state: &AppState) -> serde_json::Map<String, Value> {
    let cfg = state.config_snapshot();
    let mut out = serde_json::Map::new();
    out.insert("checks_config".into(), serde_json::json!(cfg.checks));
    out.insert(
        "active_checks".into(),
        serde_json::json!(state.checks.active_runs(None)),
    );
    out.insert("services_config".into(), serde_json::json!(cfg.services));
    out.insert(
        "active_services".into(),
        serde_json::json!(state.services.instances(None, true)),
    );
    out.insert(
        "services_project_id".into(),
        Value::String(state.services.project_id().to_string()),
    );
    out.insert(
        "preview_origin".into(),
        serde_json::json!(state.services.preview_origin()),
    );
    out
}

pub(crate) fn build_sync_pending_event(state: &AppState, checks_authorized: bool) -> Value {
    let queue_snapshot = state.thread_queue.snapshot();
    let mut sync_msg = serde_json::json!({
        "type": "sync_pending",
        "active_runs": state.snapshot_active_runs(),
        "pending_permissions": state.snapshot_pending_permissions(),
        "pending_questions": state.snapshot_pending_questions(),
        "pending_turn_end_questions": state.snapshot_turn_end_questions(),
        "pending_delegations": state.snapshot_pending_delegations(),
        "queued_messages": queue_snapshot.1,
        "queue_revision": queue_snapshot.0,
    });
    if checks_authorized {
        if let Some(obj) = sync_msg.as_object_mut() {
            obj.insert(
                "active_checks".to_string(),
                serde_json::json!(state.checks.active_runs(None)),
            );
            obj.insert(
                "active_services".to_string(),
                serde_json::json!(state.services.instances(None, true)),
            );
        }
    }
    sync_msg
}

async fn ws_handler(
    headers: HeaderMap,
    State(state): State<AppState>,
    principal: Option<axum::Extension<AuthPrincipal>>,
    revoke: Option<axum::Extension<WsRevoke>>,
    ws: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    let has_auth_header =
        headers.contains_key(header::AUTHORIZATION) || headers.contains_key(&X_ARGS0_TOKEN_HEADER);
    let principal_authorized = principal.is_some();
    let revoke = revoke.map(|axum::Extension(WsRevoke(rx))| rx);
    let checks_authorized = if principal_authorized {
        true
    } else if has_auth_header {
        let provided = extract_api_token(&headers);
        if !args0_core::config::verify_api_token(state.api_token(), provided) {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer realm=\"args0\"")],
                "missing or invalid API authorization token",
            )
                .into_response();
        }
        true
    } else {
        false
    };

    match ws {
        Ok(ws) => ws.on_upgrade(move |socket| {
            handle_socket(socket, state, checks_authorized, principal_authorized, revoke)
        }),
        Err(rejection) => rejection.into_response(),
    }
}

/// Resolves `true` only for an explicit revocation. A dropped sender means the auth manager is
/// shutting down; without a revocation receiver this never resolves.
async fn wait_revoked(revoke: &mut Option<tokio::sync::watch::Receiver<bool>>) -> bool {
    match revoke.as_mut() {
        Some(rx) => rx.wait_for(|revoked| *revoked).await.is_ok(),
        None => std::future::pending::<bool>().await,
    }
}

async fn handle_socket(
    mut socket: WebSocket,
    state: AppState,
    mut checks_authorized: bool,
    principal_authorized: bool,
    mut revoke: Option<tokio::sync::watch::Receiver<bool>>,
) {
    if revoke.as_ref().is_some_and(|rx| *rx.borrow()) {
        return;
    }
    let mut rx = state.tx.subscribe();
    let cfg = state.config_snapshot();
    let (kernel_running, kernel_forks_count) = state.kernel.summary_snapshot();
    let runners = state.runners.snapshot_views(&state).await;
    let effective_verify_role = cfg.effective_verify_role();
    let cfg_path = state.project_root.join(".args0").join("config.toml");
    let config_exists = cfg_path.is_file();
    let detected = detect_repo_dev_defaults(&state.project_root);
    let queue_snapshot = state.thread_queue.snapshot();
    let (first_conversations, first_conversations_cursor) = conversations_first_page(&state);
    let mut snapshot = serde_json::json!({
        "type": "snapshot",
        "project": cfg.project_name,
        "project_root": state.project_root.to_string_lossy(),
        "profile": cfg.profile,
        "config_exists": config_exists,
        "git_policy": cfg.git_policy,
        "worktree_scope": cfg.worktree_scope,
        "default_role": cfg.default_role,
        "verify_role": effective_verify_role,
        "config_path": cfg_path.to_string_lossy(),
        "kernel_enabled": cfg.kernel.enabled,
        "artifacts_enabled": cfg.artifacts.enabled,
        "detected_stacks": detected.stacks,
        "detected_worktree": detected.worktree,
        "worktree_config": cfg.worktree,
        "roles": cfg.roles,
        "acp": state.acp_availability(),
        "provider_catalogs": state.snapshot_catalogs(),
        "provider_quotas": state.snapshot_quotas(),
        "conversations": first_conversations,
        "conversations_next_cursor": first_conversations_cursor,
        "messages": state.store.list_messages(Some("main"), 200).unwrap_or_default(),
        "active_runs": state.snapshot_active_runs(),
        "pending_permissions": state.snapshot_pending_permissions(),
        "pending_questions": state.snapshot_pending_questions(),
        "pending_turn_end_questions": state.snapshot_turn_end_questions(),
        "pending_delegations": state.snapshot_pending_delegations(),
        "queued_messages": queue_snapshot.1,
        "queue_revision": queue_snapshot.0,
        "away_mode": state.away_mode(),
        "delegation_config": cfg.delegation,
        "mcp_config": cfg.mcp,
        "kernel_running": kernel_running,
        "kernel_forks_count": kernel_forks_count,
        "runners": runners,
        "optimizer_summary": {
            "daily_token_budget": cfg.optimizer.daily_token_budget,
            "external_plugin_configured": cfg.optimizer.external_plugin_cmd.as_ref().is_some_and(|c| !c.is_empty()),
        },
    });
    if checks_authorized {
        if let Some(obj) = snapshot.as_object_mut() {
            obj.extend(protected_snapshot_fields(&state));
        }
    }
    if socket
        .send(WsMessage::Text(snapshot.to_string().into()))
        .await
        .is_err()
    {
        return;
    }

    loop {
        tokio::select! {
            revoked = wait_revoked(&mut revoke) => {
                if revoked {
                    // SEC-4: the device was explicitly revoked; close immediately.
                    let _ = socket
                        .send(WsMessage::Close(Some(axum::extract::ws::CloseFrame {
                            code: axum::extract::ws::close_code::POLICY,
                            reason: "device revoked".into(),
                        })))
                        .await;
                }
                // A dropped sender is ordinary daemon shutdown, not a revocation.
                break;
            }
            recv = rx.recv() => {
                match recv {
                    Ok(broadcast_msg) => {
                        if !checks_authorized && is_protected_event(&broadcast_msg) {
                            continue;
                        }
                        if socket.send(WsMessage::Text(broadcast_msg.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "WebSocket subscriber lagged behind stream");
                        let sync_msg = build_sync_pending_event(&state, checks_authorized);
                        if socket
                            .send(WsMessage::Text(sync_msg.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            Some(Ok(msg)) = socket.recv() => {
                if let WsMessage::Text(txt) = msg {
                    if let Ok(evt) = serde_json::from_str::<ClientEvent>(&txt) {
                        match evt {
                            ClientEvent::Authenticate { token } => {
                                let ok = principal_authorized
                                    || args0_core::config::verify_api_token(
                                        state.api_token(),
                                        token.as_deref(),
                                    );
                                checks_authorized = ok;
                                let reply = if ok {
                                    let mut reply = serde_json::json!({
                                        "type": "checks_auth",
                                        "authorized": true,
                                    });
                                    if let Some(obj) = reply.as_object_mut() {
                                        obj.extend(protected_snapshot_fields(&state));
                                    }
                                    reply
                                } else {
                                    serde_json::json!({
                                        "type": "checks_auth",
                                        "authorized": false,
                                    })
                                };
                                if socket
                                    .send(WsMessage::Text(reply.to_string().into()))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            other => {
                                handle_client_event(other, &state).await;
                            }
                        }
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
            attachments,
        } => {
            if content.trim().is_empty() && attachments.is_empty() {
                return;
            }
            if let Err(err) = validate_attachments(&attachments) {
                tracing::warn!(error = %err, "Rejected invalid attachments on PostNote");
                return;
            }
            let parsed = parse_tokens(&content);
            let mut meta: HashMap<String, Value> = HashMap::new();
            if !attachments.is_empty() {
                if let Ok(val) = serde_json::to_value(&attachments) {
                    meta.insert("attachments".to_string(), val);
                }
            }
            if let Ok(msg) = state.store.insert_message(
                &conversation_id,
                MessageKind::Note,
                None,
                &content,
                &parsed.refs,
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
        ClientEvent::Dispatch {
            conversation_id,
            content,
            mode,
            runner_node,
            tier,
            binding_id,
            deliver_mid_turn,
            attachments,
        } => {
            if content.trim().is_empty() && attachments.is_empty() {
                return;
            }
            if let Err(err) = validate_attachments(&attachments) {
                tracing::warn!(error = %err, "Rejected invalid attachments on Dispatch");
                return;
            }
            submit_user_dispatch_with_attachments(
                state.clone(),
                conversation_id,
                content,
                None,
                mode,
                runner_node,
                tier,
                binding_id,
                attachments,
                deliver_mid_turn.unwrap_or(true),
            );
        }
        ClientEvent::SetQueuedDelivery {
            id,
            deliver_mid_turn,
        } => {
            if let Some(conv) = state.thread_queue.set_deliver_mid_turn(&id, deliver_mid_turn) {
                broadcast_thread_queue(state, &conv);
            }
        }
        ClientEvent::UpdateQueued { id, content } => {
            let content = content.trim().to_string();
            if !content.is_empty() {
                if let Some((conv, dispatch_now)) =
                    state.thread_queue.update_and_drain(&id, content)
                {
                    crate::dispatch::finish_queue_mutation(state.clone(), &conv, dispatch_now);
                }
            }
        }
        ClientEvent::CancelQueued { id } => {
            if let Some((msg, dispatch_now)) = state.thread_queue.cancel(&id) {
                crate::dispatch::finish_queue_mutation(
                    state.clone(),
                    &msg.conversation_id,
                    dispatch_now,
                );
            }
        }
        ClientEvent::SendQueuedNow { id } => {
            if let Some(msg) = state.thread_queue.remove(&id) {
                broadcast_thread_queue(state, &msg.conversation_id);
                crate::dispatch::dispatch_queued_now(state.clone(), msg);
            }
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
        ClientEvent::RespondQuestion {
            request_id,
            selected_ids,
            selected_labels,
            other_text,
            cancel,
        } => {
            let _ = resolve_pending_question(
                state,
                &request_id,
                selected_ids,
                selected_labels,
                other_text,
                cancel,
            );
        }
        ClientEvent::RespondDelegation {
            request_id,
            approve,
            patch,
            reason,
        } => {
            let st = state.clone();
            tokio::spawn(async move {
                if let Err(err) =
                    resolve_pending_delegation(&st, &request_id, approve, patch, reason).await
                {
                    tracing::warn!(request_id = %request_id, error = %err, "Failed resolving delegation via WS");
                }
            });
        }
        ClientEvent::ResetSession {
            conversation_id,
            role,
            binding_id,
        } => {
            let binding_ref = binding_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
            state
                .sessions
                .reset_session(&conversation_id, &role, binding_ref)
                .await;
            let _ = state
                .store
                .delete_agent_session(&conversation_id, &role, binding_ref);
            let cfg = state.config_snapshot();
            if let Some(node_id) = cfg
                .roles
                .iter()
                .find(|r| r.name.eq_ignore_ascii_case(&role))
                .and_then(|r| r.runner_node.as_deref())
                .filter(|n| !n.trim().is_empty() && !n.eq_ignore_ascii_case("local"))
            {
                if let Some(runner) = state.runners.get_remote(node_id) {
                    let _ = runner
                        .reset_session(&conversation_id, &role, binding_ref)
                        .await;
                }
            }
            state.broadcast_json(&serde_json::json!({
                "type": "session_reset",
                "conversation_id": conversation_id,
                "role": role,
                "binding_id": binding_ref,
            }));
        }
        ClientEvent::Authenticate { .. } => {}
    }
}

// ---------------------------------------------------------------------------
// M3: Python COW Kernel API
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct KernelNodeQuery {
    #[serde(default)]
    node: Option<String>,
}

#[derive(Deserialize, Default)]
struct KernelNodeBody {
    #[serde(default)]
    node: Option<String>,
}

#[derive(Deserialize)]
struct KernelInspectQuery {
    name: String,
    #[serde(default)]
    fork_id: Option<String>,
    #[serde(default)]
    node: Option<String>,
}

pub(crate) fn resolve_remote_node(node: Option<&str>) -> Option<String> {
    node.map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))
        .map(ToString::to_string)
}

pub(crate) async fn remote_kernel_op(
    state: &AppState,
    node_id: &str,
    op: RunnerKernelOp,
) -> Result<RunnerKernelReply, (StatusCode, String)> {
    let runner = state.runners.get_remote(node_id).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            format!("unknown runner node `{node_id}`"),
        )
    })?;
    runner
        .kernel_op(op)
        .await
        .map_err(|err| (StatusCode::BAD_REQUEST, err.to_string()))
}

pub(crate) async fn broadcast_remote_kernel_status(state: &AppState, node_id: &str) {
    if let Ok(RunnerKernelReply::Status(mut st)) =
        remote_kernel_op(state, node_id, RunnerKernelOp::Status).await
    {
        st.runner_node = node_id.to_string();
        state.broadcast_json(&serde_json::json!({
            "type": "kernel_status",
            "status": st,
        }));
    }
}

async fn kernel_status_api(
    State(state): State<AppState>,
    Query(query): Query<KernelNodeQuery>,
) -> impl IntoResponse {
    if let Some(node_id) = resolve_remote_node(query.node.as_deref()) {
        return match remote_kernel_op(&state, &node_id, RunnerKernelOp::Status).await {
            Ok(RunnerKernelReply::Status(mut st)) => {
                st.runner_node = node_id;
                Json(st).into_response()
            }
            Ok(_) => (StatusCode::INTERNAL_SERVER_ERROR, "unexpected kernel reply").into_response(),
            Err(e) => e.into_response(),
        };
    }
    Json(state.kernel.status(&state).await).into_response()
}

async fn kernel_start_api(
    State(state): State<AppState>,
    body: Option<Json<KernelStartRequest>>,
) -> impl IntoResponse {
    let req = body.map(|b| b.0).unwrap_or_default();
    if let Some(node_id) = resolve_remote_node(req.node.as_deref()) {
        return match remote_kernel_op(
            &state,
            &node_id,
            RunnerKernelOp::Start {
                python_bin: req.python_bin,
                worktree: req.worktree,
            },
        )
        .await
        {
            Ok(RunnerKernelReply::Status(mut st)) => {
                st.runner_node = node_id;
                state.broadcast_json(&serde_json::json!({
                    "type": "kernel_status",
                    "status": st,
                }));
                Json(st).into_response()
            }
            Ok(_) => (StatusCode::INTERNAL_SERVER_ERROR, "unexpected kernel reply").into_response(),
            Err(e) => e.into_response(),
        };
    }
    match state.kernel.start(&state, req.python_bin, req.worktree).await {
        Ok(status) => Json(status).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn kernel_restart_api(
    State(state): State<AppState>,
    body: Option<Json<KernelStartRequest>>,
) -> impl IntoResponse {
    let req = body.map(|b| b.0).unwrap_or_default();
    if let Some(node_id) = resolve_remote_node(req.node.as_deref()) {
        return match remote_kernel_op(
            &state,
            &node_id,
            RunnerKernelOp::Restart {
                python_bin: req.python_bin,
                worktree: req.worktree,
            },
        )
        .await
        {
            Ok(RunnerKernelReply::Status(mut st)) => {
                st.runner_node = node_id;
                state.broadcast_json(&serde_json::json!({
                    "type": "kernel_status",
                    "status": st,
                }));
                Json(st).into_response()
            }
            Ok(_) => (StatusCode::INTERNAL_SERVER_ERROR, "unexpected kernel reply").into_response(),
            Err(e) => e.into_response(),
        };
    }
    match state
        .kernel
        .restart(&state, req.python_bin, req.worktree)
        .await
    {
        Ok(status) => Json(status).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn kernel_stop_api(
    State(state): State<AppState>,
    Query(query): Query<KernelNodeQuery>,
    body: Option<Json<KernelNodeBody>>,
) -> impl IntoResponse {
    let node = query.node.or_else(|| body.and_then(|b| b.0.node));
    if let Some(node_id) = resolve_remote_node(node.as_deref()) {
        return match remote_kernel_op(&state, &node_id, RunnerKernelOp::Stop).await {
            Ok(RunnerKernelReply::Status(mut st)) => {
                st.runner_node = node_id;
                state.broadcast_json(&serde_json::json!({
                    "type": "kernel_status",
                    "status": st,
                }));
                Json(st).into_response()
            }
            Ok(_) => (StatusCode::INTERNAL_SERVER_ERROR, "unexpected kernel reply").into_response(),
            Err(e) => e.into_response(),
        };
    }
    Json(state.kernel.stop(&state).await).into_response()
}

async fn kernel_exec_api(
    State(state): State<AppState>,
    Json(req): Json<KernelExecRequest>,
) -> impl IntoResponse {
    if let Some(node_id) = resolve_remote_node(req.node.as_deref()) {
        return match remote_kernel_op(
            &state,
            &node_id,
            RunnerKernelOp::Exec {
                fork_id: req.fork_id,
                code: req.code,
                timeout_secs: req.timeout_secs,
            },
        )
        .await
        {
            Ok(RunnerKernelReply::Exec(mut resp)) => {
                resp.status.runner_node = node_id.clone();
                if req.record_message {
                    if let Ok(msg) = record_cell_to_store(
                        &state,
                        &req.conversation_id,
                        &resp.cell,
                        &node_id,
                    ) {
                        resp.cell.message_id = Some(msg.id);
                        if let Some(c) = resp
                            .status
                            .cells
                            .iter_mut()
                            .find(|c| c.id == resp.cell.id)
                        {
                            c.message_id = Some(msg.id);
                        }
                        let _ = remote_kernel_op(
                            &state,
                            &node_id,
                            RunnerKernelOp::MarkCellRecorded {
                                cell_id: resp.cell.id.clone(),
                                message_id: msg.id,
                            },
                        )
                        .await;
                    }
                }
                state.broadcast_json(&serde_json::json!({
                    "type": "kernel_cell",
                    "cell": resp.cell,
                }));
                state.broadcast_json(&serde_json::json!({
                    "type": "kernel_status",
                    "status": resp.status,
                }));
                Json(resp).into_response()
            }
            Ok(_) => (StatusCode::INTERNAL_SERVER_ERROR, "unexpected kernel reply").into_response(),
            Err(e) => e.into_response(),
        };
    }
    match state.kernel.exec(&state, req).await {
        Ok(res) => Json(res).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn kernel_create_fork_api(
    State(state): State<AppState>,
    body: Option<Json<CreateForkRequest>>,
) -> impl IntoResponse {
    let req = body.map(|b| b.0).unwrap_or_default();
    if let Some(node_id) = resolve_remote_node(req.node.as_deref()) {
        return match remote_kernel_op(
            &state,
            &node_id,
            RunnerKernelOp::CreateFork { label: req.label },
        )
        .await
        {
            Ok(RunnerKernelReply::Fork(fork)) => {
                broadcast_remote_kernel_status(&state, &node_id).await;
                (StatusCode::CREATED, Json(fork)).into_response()
            }
            Ok(_) => (StatusCode::INTERNAL_SERVER_ERROR, "unexpected kernel reply").into_response(),
            Err(e) => e.into_response(),
        };
    }
    match state.kernel.create_fork(&state, req.label).await {
        Ok(fork) => (StatusCode::CREATED, Json(fork)).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn kernel_close_fork_api(
    State(state): State<AppState>,
    Path(fork_id): Path<String>,
    Query(query): Query<KernelNodeQuery>,
) -> impl IntoResponse {
    if let Some(node_id) = resolve_remote_node(query.node.as_deref()) {
        return match remote_kernel_op(
            &state,
            &node_id,
            RunnerKernelOp::CloseFork { fork_id },
        )
        .await
        {
            Ok(_) => {
                broadcast_remote_kernel_status(&state, &node_id).await;
                StatusCode::NO_CONTENT.into_response()
            }
            Err(e) => e.into_response(),
        };
    }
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
    if let Some(node_id) = resolve_remote_node(req.node.as_deref()) {
        return match remote_kernel_op(
            &state,
            &node_id,
            RunnerKernelOp::PromoteBindings {
                fork_id: fork_id.clone(),
                names: req.names,
            },
        )
        .await
        {
            Ok(RunnerKernelReply::Promote(res)) => {
                if req.record_message && !res.promoted.is_empty() {
                    let _ = record_promote_to_store(
                        &state,
                        &req.conversation_id,
                        &fork_id,
                        &res.promoted,
                        &node_id,
                    );
                }
                broadcast_remote_kernel_status(&state, &node_id).await;
                Json(res).into_response()
            }
            Ok(_) => (StatusCode::INTERNAL_SERVER_ERROR, "unexpected kernel reply").into_response(),
            Err(e) => e.into_response(),
        };
    }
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
    if let Some(node_id) = resolve_remote_node(query.node.as_deref()) {
        return match remote_kernel_op(
            &state,
            &node_id,
            RunnerKernelOp::InspectBinding {
                fork_id: query.fork_id,
                name: query.name,
            },
        )
        .await
        {
            Ok(RunnerKernelReply::Inspect(detail)) => Json(detail).into_response(),
            Ok(_) => (StatusCode::INTERNAL_SERVER_ERROR, "unexpected kernel reply").into_response(),
            Err(e) => e.into_response(),
        };
    }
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
    let req = body.map(|b| b.0).unwrap_or_default();
    if let Some(node_id) = resolve_remote_node(req.node.as_deref()) {
        let st = match remote_kernel_op(&state, &node_id, RunnerKernelOp::Status).await {
            Ok(RunnerKernelReply::Status(s)) => s,
            Ok(_) => {
                return (StatusCode::INTERNAL_SERVER_ERROR, "unexpected kernel reply")
                    .into_response()
            }
            Err(e) => return e.into_response(),
        };
        let Some(cell) = st.cells.into_iter().find(|c| c.id == cell_id) else {
            return (
                StatusCode::NOT_FOUND,
                format!("kernel cell `{cell_id}` not found on runner `{node_id}`"),
            )
                .into_response();
        };
        if let Some(existing_id) = cell.message_id {
            if let Ok(Some(msg)) = state.store.get_message(existing_id) {
                return Json(msg).into_response();
            }
        }
        return match record_cell_to_store(&state, &req.conversation_id, &cell, &node_id) {
            Ok(msg) => {
                let _ = remote_kernel_op(
                    &state,
                    &node_id,
                    RunnerKernelOp::MarkCellRecorded {
                        cell_id,
                        message_id: msg.id,
                    },
                )
                .await;
                broadcast_remote_kernel_status(&state, &node_id).await;
                Json(msg).into_response()
            }
            Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
        };
    }

    match state
        .kernel
        .record_history_cell(&state, &cell_id, &req.conversation_id)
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

// ---------------------------------------------------------------------------
// M4: Token Optimization Pipeline, Metrics & External Plugin API
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct OptimizerMetricsQuery {
    #[serde(default)]
    days: Option<u32>,
    #[serde(default)]
    conversation_id: Option<String>,
}

#[derive(Serialize)]
struct OptimizerConfigView {
    config: OptimizerConfig,
    config_path: String,
    plugin_configured: bool,
    plugin_program_available: bool,
}

#[derive(Deserialize, Default)]
struct ProbeOptimizerRequest {
    #[serde(default)]
    cmd: Option<Vec<String>>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    env: Option<HashMap<String, String>>,
}

#[derive(Serialize)]
struct ExternalPluginProbeResponse {
    ok: bool,
    cmd: Vec<String>,
    info: Option<ExternalPluginInfo>,
    error: Option<String>,
    latency_ms: u64,
}

#[derive(Deserialize, Default)]
struct TestOptimizerRequest {
    #[serde(default)]
    system_prompt: Option<String>,
    #[serde(default)]
    user_prompt: Option<String>,
    #[serde(default)]
    history_turns: Vec<Turn>,
    #[serde(default)]
    include_system: Option<bool>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    ref_ids: Vec<i64>,
    #[serde(default)]
    config: Option<OptimizerConfig>,
}

#[derive(Serialize)]
struct OptimizerTestResult {
    report: OptimizationReport,
    packet_before: ContextPacket,
    packet_after: ContextPacket,
    rendered_prompt_after: String,
}

fn build_optimizer_config_view(state: &AppState, opt: &OptimizerConfig) -> OptimizerConfigView {
    let plugin_cmd: Vec<String> = opt
        .external_plugin_cmd
        .as_ref()
        .map(|v| {
            v.iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let plugin_configured = !plugin_cmd.is_empty();
    let plugin_program_available = plugin_cmd
        .first()
        .is_some_and(|prog| binary_exists(prog));
    OptimizerConfigView {
        config: opt.clone(),
        config_path: state
            .project_root
            .join(".args0")
            .join("config.toml")
            .to_string_lossy()
            .into_owned(),
        plugin_configured,
        plugin_program_available,
    }
}

async fn repo_analysis_api(State(state): State<AppState>) -> Response {
    match state.repo_analysis.status(&state.config_snapshot(), &state.store) {
        Ok(status) => Json(status).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn refresh_repo_analysis_api(State(state): State<AppState>) -> Response {
    let result = state
        .repo_analysis
        .refresh(state.config_snapshot(), state.store.clone(), true)
        .await;
    if result.as_ref().is_err_and(|err| err.is::<crate::repo_index::RepoAnalysisBusy>()) {
        return (StatusCode::CONFLICT, "Repo analysis already running").into_response();
    }
    if let Ok(status) = state.repo_analysis.status(&state.config_snapshot(), &state.store) {
        status.broadcast_update(&state);
        if result.is_ok() {
            return Json(status).into_response();
        }
    }
    match result {
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
        Ok(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Repo analysis status unavailable").into_response(),
    }
}

#[derive(Serialize)]
struct OffloadOpportunitiesResponse {
    enabled: bool,
    watermark: Option<i64>,
    opportunities: Vec<args0_store::db::OffloadOpportunityRow>,
}

async fn offload_opportunities_api(State(state): State<AppState>) -> Response {
    let cfg = state.config_snapshot();
    let ep = &cfg.optimizer.entry_points;
    if !(ep.enabled && ep.offload_discovery) {
        return Json(OffloadOpportunitiesResponse {
            enabled: false,
            watermark: None,
            opportunities: Vec::new(),
        })
        .into_response();
    }
    let project_id = state.repo_analysis.project_id();
    let watermark = match state.store.offload_watermark(project_id) {
        Ok(wm) => wm,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };
    match state.store.top_offload_opportunities(project_id, 20) {
        Ok(opportunities) => Json(OffloadOpportunitiesResponse {
            enabled: true,
            watermark,
            opportunities,
        })
        .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn promotion_report_api(
    State(state): State<AppState>,
    Query(query): Query<OptimizerMetricsQuery>,
) -> Response {
    let cutoff = query
        .days
        .filter(|d| *d > 0)
        .map(|d| chrono::Utc::now().timestamp() - (d as i64) * 86_400);
    let conv_id = normalize_opt_str(query.conversation_id);
    match state
        .store
        .entry_point_promotion_report(cutoff, conv_id.as_deref())
    {
        Ok(report) => Json(report).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[derive(Deserialize, Default)]
struct ReviewDispositionsQuery {
    #[serde(default)]
    conversation_id: Option<String>,
}

#[derive(Deserialize)]
struct RecordReviewDispositionBody {
    conversation_id: String,
    #[serde(default)]
    message_id: Option<i64>,
    reviewer: String,
    strategy: String,
    #[serde(default)]
    confirmed: Vec<String>,
    #[serde(default)]
    false_positives: u64,
}

async fn list_review_dispositions_api(
    State(state): State<AppState>,
    Query(query): Query<ReviewDispositionsQuery>,
) -> Response {
    let conv_id = normalize_opt_str(query.conversation_id);
    match state.store.list_review_dispositions(conv_id.as_deref()) {
        Ok(rows) => Json(rows).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn record_review_disposition_api(
    State(state): State<AppState>,
    Json(body): Json<RecordReviewDispositionBody>,
) -> Response {
    let conv_id = body.conversation_id.trim();
    let reviewer = body.reviewer.trim();
    let strategy = body.strategy.trim();
    if conv_id.is_empty() || reviewer.is_empty() || strategy.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            "conversation_id, reviewer, and strategy are required",
        )
            .into_response();
    }
    match state.store.record_review_disposition(
        conv_id,
        body.message_id,
        reviewer,
        strategy,
        &body.confirmed,
        body.false_positives,
    ) {
        Ok(row) => (StatusCode::CREATED, Json(row)).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct CreateScratchpadItemBody {
    text: String,
}

#[derive(Deserialize)]
struct UpdateScratchpadItemBody {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    done: Option<bool>,
}

async fn list_scratchpad_items_api(State(state): State<AppState>) -> Response {
    match state.store.list_scratchpad_items() {
        Ok(items) => Json(items).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn create_scratchpad_item_api(
    State(state): State<AppState>,
    Json(body): Json<CreateScratchpadItemBody>,
) -> Response {
    if body.text.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, "text is required").into_response();
    }
    match state.store.create_scratchpad_item(&body.text) {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn update_scratchpad_item_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<UpdateScratchpadItemBody>,
) -> Response {
    if let Some(ref text) = body.text {
        if text.trim().is_empty() {
            return (StatusCode::BAD_REQUEST, "text cannot be empty").into_response();
        }
    }
    match state
        .store
        .update_scratchpad_item(&id, body.text.as_deref(), body.done)
    {
        Ok(Some(item)) => Json(item).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "scratchpad item not found").into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn delete_scratchpad_item_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.store.delete_scratchpad_item(&id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "scratchpad item not found").into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn clear_done_scratchpad_items_api(State(state): State<AppState>) -> Response {
    match state.store.clear_done_scratchpad_items() {
        Ok(deleted) => Json(serde_json::json!({ "deleted": deleted })).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn optimizer_metrics_api(
    State(state): State<AppState>,
    Query(query): Query<OptimizerMetricsQuery>,
) -> impl IntoResponse {
    let cfg = state.config_snapshot();
    let days = query.days.unwrap_or(14);
    let conv_id = normalize_opt_str(query.conversation_id);
    match state.store.query_token_metrics(
        days,
        conv_id.as_deref(),
        cfg.optimizer.daily_token_budget,
        cfg.optimizer.budget_warn_pct,
    ) {
        Ok(dash) => Json::<TokenMetricsDashboard>(dash).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn conversation_session_warmth_api(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    let cfg = state.config_snapshot();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let sessions = state
        .sessions
        .session_warmth_for_conversation(&id, &cfg, now_ms);
    Json(serde_json::json!({
        "conversation_id": id,
        "sessions": sessions,
    }))
}

async fn get_optimizer_config_api(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.config_snapshot();
    Json(build_optimizer_config_view(&state, &cfg.optimizer))
}

#[derive(Deserialize)]
struct EntryPointsConfigUpdate {
    #[serde(flatten)]
    config: EntryPointsConfig,
    // Older clients omit this nested table; keep the existing experiment allocation then.
    #[serde(default)]
    experiment: Option<EntryPointsExperimentConfig>,
    evidence_reuse: Option<bool>,
    evidence_cache_max_bytes: Option<u64>,
    context_lookup_roles: Option<Vec<String>>,
    lsp_servers: Option<std::collections::BTreeMap<String, args0_core::config::LspServerConfig>>,
    offload_discovery: Option<bool>,
}

#[derive(Deserialize)]
struct OptimizerConfigUpdate {
    #[serde(flatten)]
    optimizer: OptimizerConfig,
    // Older clients omit this table when saving settings the optimizer panel edits.
    #[serde(default)]
    entry_points: Option<EntryPointsConfigUpdate>,
}

fn merge_entry_points_update(
    current: &EntryPointsConfig,
    update: Option<EntryPointsConfigUpdate>,
) -> EntryPointsConfig {
    match update {
        None => current.clone(),
        Some(patch) => {
            let mut next = patch.config;
            next.evidence_reuse = patch.evidence_reuse.unwrap_or(current.evidence_reuse);
            next.evidence_cache_max_bytes = patch.evidence_cache_max_bytes
                .unwrap_or(current.evidence_cache_max_bytes);
            next.context_lookup_roles = patch.context_lookup_roles
                .unwrap_or_else(|| current.context_lookup_roles.clone());
            next.lsp_servers = patch.lsp_servers.unwrap_or_else(|| current.lsp_servers.clone());
            next.offload_discovery = patch.offload_discovery.unwrap_or(current.offload_discovery);
            next.experiment = patch.experiment.unwrap_or_else(|| current.experiment.clone());
            next
        }
    }
}

async fn update_optimizer_config_api(
    State(state): State<AppState>,
    Json(update): Json<OptimizerConfigUpdate>,
) -> impl IntoResponse {
    let mut next_opt = update.optimizer;
    next_opt.external_plugin_cmd = next_opt
        .external_plugin_cmd
        .map(|cmds| {
            cmds.into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|cmds| !cmds.is_empty());
    if next_opt.external_plugin_timeout_ms == 0 {
        next_opt.external_plugin_timeout_ms = 5000;
    }
    if next_opt.budget_warn_pct > 100 {
        return (
            StatusCode::BAD_REQUEST,
            "budget_warn_pct must be between 0 and 100",
        )
            .into_response();
    }

    let cfg_to_save = {
        let mut cfg = state.config.write().unwrap();
        // Merge omissions against the same version we are about to replace.
        next_opt.entry_points =
            merge_entry_points_update(&cfg.optimizer.entry_points, update.entry_points);
        if let Err(err) = next_opt.entry_points.validate() {
            return (StatusCode::BAD_REQUEST, format!("{err:#}")).into_response();
        }
        cfg.optimizer = next_opt;
        cfg.clone()
    };
    if let Err(err) = cfg_to_save.save(&state.project_root) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed saving config.toml: {err}"),
        )
            .into_response();
    }
    state.repo_analysis.wake();
    let view = build_optimizer_config_view(&state, &cfg_to_save.optimizer);
    state.broadcast_json(&serde_json::json!({
        "type": "optimizer_updated",
        "config": view.config,
    }));
    Json(view).into_response()
}

async fn probe_optimizer_plugin_api(
    State(state): State<AppState>,
    body: Option<Json<ProbeOptimizerRequest>>,
) -> impl IntoResponse {
    let cfg = state.config_snapshot();
    let req = body.map(|b| b.0).unwrap_or_default();
    let cmd: Vec<String> = req
        .cmd
        .or(cfg.optimizer.external_plugin_cmd)
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if cmd.is_empty() {
        return Json(ExternalPluginProbeResponse {
            ok: false,
            cmd,
            info: None,
            error: Some("No external optimizer command configured".into()),
            latency_ms: 0,
        })
        .into_response();
    }

    let timeout_ms = req
        .timeout_ms
        .filter(|&t| t > 0)
        .unwrap_or(cfg.optimizer.external_plugin_timeout_ms);
    let env = req.env.unwrap_or(cfg.optimizer.external_plugin_env);
    let started = std::time::Instant::now();
    let ext = ExternalStdioOptimizer::new(cmd.clone(), timeout_ms, env);
    let resp = match ext.probe().await {
        Ok(info) => ExternalPluginProbeResponse {
            ok: true,
            cmd,
            info: Some(info),
            error: None,
            latency_ms: started.elapsed().as_millis() as u64,
        },
        Err(err) => ExternalPluginProbeResponse {
            ok: false,
            cmd,
            info: None,
            error: Some(err.to_string()),
            latency_ms: started.elapsed().as_millis() as u64,
        },
    };
    Json(resp).into_response()
}

async fn test_optimizer_pipeline_api(
    State(state): State<AppState>,
    Json(req): Json<TestOptimizerRequest>,
) -> impl IntoResponse {
    let cfg = state.config_snapshot();
    let eff_opt = req.config.unwrap_or_else(|| cfg.optimizer.clone());
    let role_opt = req
        .role
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|name| {
            cfg.roles
                .iter()
                .find(|r| r.name.eq_ignore_ascii_case(name))
                .cloned()
        });

    let user_raw = req.user_prompt.unwrap_or_default();
    let mut ref_ids = req.ref_ids;
    if ref_ids.is_empty() && !user_raw.is_empty() {
        ref_ids = parse_tokens(&user_raw).refs;
    }

    let mut packet_before = if !ref_ids.is_empty() {
        let role = role_opt.unwrap_or_else(|| cfg.roles[0].clone());
        let ref_msgs = state.store.get_messages_by_ids(&ref_ids).unwrap_or_default();
        let mut ref_diffs = HashMap::new();
        for m in &ref_msgs {
            if let Some(hash) = &m.diff_blob {
                if let Ok(bytes) = state.blobs.get(hash) {
                    ref_diffs.insert(m.id, String::from_utf8_lossy(&bytes).into_owned());
                }
            }
        }
        let max_diff_inline = if eff_opt.enable_diff_compaction {
            0
        } else {
            eff_opt.max_tool_output_chars
        };
        let mut pkt = assemble_packet_with_diffs(
            &role,
            None,
            if user_raw.trim().is_empty() {
                "Inspect cited items"
            } else {
                &user_raw
            },
            &ref_msgs,
            &ref_diffs,
            max_diff_inline,
        );
        if let Some(sys) = req.system_prompt.filter(|s| !s.trim().is_empty()) {
            pkt.system_prompt = sys;
        }
        pkt
    } else {
        let sys = req.system_prompt.unwrap_or_else(|| {
            role_opt
                .as_ref()
                .map(|r| r.standing_discipline.clone())
                .unwrap_or_default()
        });
        ContextPacket {
            system_prompt: sys,
            user_prompt: user_raw,
            referenced_ids: Vec::new(),
            estimated_input_chars: 0,
            history_turns: Vec::new(),
            include_system: true,
            context: PacketContextMeta {
                role: role_opt.as_ref().map(|r| r.name.clone()),
                provider: role_opt
                    .as_ref()
                    .map(|r| r.provider.as_str().to_string()),
                model: role_opt.as_ref().and_then(|r| r.model.clone()),
                ..Default::default()
            },
        }
    };

    packet_before.history_turns = req.history_turns;
    packet_before.include_system = req.include_system.unwrap_or(true);
    packet_before.estimated_input_chars = packet_before.total_estimated_chars();

    let pipeline = OptimizationPipeline::from_config(&eff_opt);
    match pipeline.run(packet_before.clone()).await {
        Ok((packet_after, report)) => {
            let rendered_prompt_after = packet_after.render_effective_prompt();
            Json(OptimizerTestResult {
                report,
                packet_before,
                packet_after,
                rendered_prompt_after,
            })
            .into_response()
        }
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

// ---------------------------------------------------------------------------
// M4: Multi-Machine RunnerNode Management API
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RunnerUpsertRequest {
    #[serde(default)]
    id: Option<String>,
    name: String,
    transport: RunnerTransport,
    #[serde(default)]
    auth_token_env: Option<String>,
    #[serde(default)]
    auth_token: Option<String>,
    #[serde(default)]
    clear_auth_token: bool,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default = "default_true_api")]
    enabled: bool,
    #[serde(default = "default_runner_timeout_api")]
    timeout_secs: u64,
}

fn default_true_api() -> bool {
    true
}

fn default_runner_timeout_api() -> u64 {
    30
}

#[derive(Deserialize, Default)]
struct ProbeRunnersRequest {
    #[serde(default)]
    id: Option<String>,
}

#[derive(Deserialize)]
struct RunnerResetSessionRequest {
    #[serde(default = "default_conv_id")]
    conversation_id: String,
    role: String,
    #[serde(default)]
    binding_id: Option<String>,
}

fn validate_runner_transport(t: &RunnerTransport) -> Result<(), String> {
    match t {
        RunnerTransport::Tcp { address } => {
            if address.trim().is_empty() {
                return Err("tcp address cannot be empty".into());
            }
        }
        RunnerTransport::Ssh {
            destination,
            project_path,
            ..
        } => {
            if destination.trim().is_empty() || project_path.trim().is_empty() {
                return Err("ssh destination and project_path cannot be empty".into());
            }
        }
        RunnerTransport::Stdio { program, .. } => {
            if program.trim().is_empty() {
                return Err("stdio program cannot be empty".into());
            }
        }
    }
    Ok(())
}

async fn list_runners_api(State(state): State<AppState>) -> Json<Vec<RunnerNodeView>> {
    Json(state.runners.snapshot_views(&state).await)
}

async fn create_runner_api(
    State(state): State<AppState>,
    Json(req): Json<RunnerUpsertRequest>,
) -> impl IntoResponse {
    let raw_id = req.id.as_deref().unwrap_or("");
    let id = match validate_runner_id(raw_id) {
        Ok(v) => v,
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    };
    let name = req.name.trim().to_string();
    if name.is_empty() {
        return (StatusCode::BAD_REQUEST, "runner name cannot be empty").into_response();
    }
    if let Err(msg) = validate_runner_transport(&req.transport) {
        return (StatusCode::BAD_REQUEST, msg).into_response();
    }

    let tags: Vec<String> = req
        .tags
        .into_iter()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    let new_runner = RunnerNodeConfig {
        id: id.clone(),
        name,
        transport: req.transport,
        auth_token_env: normalize_opt_str(req.auth_token_env),
        auth_token: normalize_opt_str(req.auth_token),
        tags,
        enabled: req.enabled,
        timeout_secs: req.timeout_secs.max(3),
    };

    let cfg_to_save = {
        let mut cfg = state.config.write().unwrap();
        if cfg.runners.iter().any(|r| r.id.eq_ignore_ascii_case(&id)) {
            return (
                StatusCode::CONFLICT,
                format!("runner `{id}` already exists"),
            )
                .into_response();
        }
        cfg.runners.push(new_runner);
        cfg.clone()
    };

    if let Err(err) = cfg_to_save.save(&state.project_root) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed saving config.toml: {err}"),
        )
            .into_response();
    }

    state.runners.sync_from_config(&cfg_to_save.runners);
    let views = state.runners.snapshot_views(&state).await;
    state.broadcast_json(&serde_json::json!({
        "type": "runners_updated",
        "runners": views,
    }));
    let created = views.into_iter().find(|v| v.id.eq_ignore_ascii_case(&id));
    (StatusCode::CREATED, Json(created)).into_response()
}

async fn update_runner_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RunnerUpsertRequest>,
) -> impl IntoResponse {
    if id.trim().eq_ignore_ascii_case("local") {
        return (StatusCode::BAD_REQUEST, "cannot modify local hub runner").into_response();
    }
    let name = req.name.trim().to_string();
    if name.is_empty() {
        return (StatusCode::BAD_REQUEST, "runner name cannot be empty").into_response();
    }
    if let Err(msg) = validate_runner_transport(&req.transport) {
        return (StatusCode::BAD_REQUEST, msg).into_response();
    }

    let tags: Vec<String> = req
        .tags
        .into_iter()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();

    let cfg_to_save = {
        let mut cfg = state.config.write().unwrap();
        let Some(existing) = cfg
            .runners
            .iter_mut()
            .find(|r| r.id.eq_ignore_ascii_case(&id))
        else {
            return (StatusCode::NOT_FOUND, format!("runner `{id}` not found")).into_response();
        };
        existing.name = name;
        existing.transport = req.transport;
        existing.auth_token_env = normalize_opt_str(req.auth_token_env);
        if req.clear_auth_token {
            existing.auth_token = None;
        } else if let Some(tok) = normalize_opt_str(req.auth_token) {
            existing.auth_token = Some(tok);
        }
        existing.tags = tags;
        existing.enabled = req.enabled;
        existing.timeout_secs = req.timeout_secs.max(3);
        cfg.clone()
    };

    if let Err(err) = cfg_to_save.save(&state.project_root) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed saving config.toml: {err}"),
        )
            .into_response();
    }

    state.runners.sync_from_config(&cfg_to_save.runners);
    let views = state.runners.snapshot_views(&state).await;
    state.broadcast_json(&serde_json::json!({
        "type": "runners_updated",
        "runners": views,
    }));
    let updated = views.into_iter().find(|v| v.id.eq_ignore_ascii_case(&id));
    Json(updated).into_response()
}

async fn delete_runner_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if id.trim().eq_ignore_ascii_case("local") {
        return (StatusCode::BAD_REQUEST, "cannot delete local hub runner").into_response();
    }
    let cfg_to_save = {
        let mut cfg = state.config.write().unwrap();
        let before = cfg.runners.len();
        cfg.runners.retain(|r| !r.id.eq_ignore_ascii_case(&id));
        if cfg.runners.len() == before {
            return (StatusCode::NOT_FOUND, format!("runner `{id}` not found")).into_response();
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

    state.runners.sync_from_config(&cfg_to_save.runners);
    let views = state.runners.snapshot_views(&state).await;
    state.broadcast_json(&serde_json::json!({
        "type": "runners_updated",
        "runners": views,
    }));
    StatusCode::NO_CONTENT.into_response()
}

async fn probe_runners_api(
    State(state): State<AppState>,
    body: Option<Json<ProbeRunnersRequest>>,
) -> impl IntoResponse {
    let target = body.and_then(|b| normalize_opt_str(b.0.id));
    let results: Vec<RunnerNodeStatus> = match target {
        Some(id) => match state.runners.probe_one(&state, &id).await {
            Ok(st) => vec![st],
            Err(err) => return (StatusCode::NOT_FOUND, err.to_string()).into_response(),
        },
        None => state.runners.probe_all(&state).await,
    };

    let views = state.runners.snapshot_views(&state).await;
    state.broadcast_json(&serde_json::json!({
        "type": "runners_updated",
        "runners": views,
    }));
    Json(results).into_response()
}

async fn runner_worktrees_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if id.trim().eq_ignore_ascii_case("local") {
        return match state.worktrees.list_worktrees().await {
            Ok(wts) => Json(wts).into_response(),
            Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
        };
    }
    let Some(runner) = state.runners.get_remote(&id) else {
        return (StatusCode::NOT_FOUND, format!("runner `{id}` not found")).into_response();
    };
    match runner.list_worktrees().await {
        Ok(wts) => Json(wts).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn runner_worktree_status_api(
    State(state): State<AppState>,
    Path((id, slug)): Path<(String, String)>,
) -> impl IntoResponse {
    let cfg = state.config_snapshot();
    if id.trim().eq_ignore_ascii_case("local") {
        return match state
            .worktrees
            .worktree_status(&slug, &cfg.allowed_paths, &cfg.ignore_paths)
            .await
        {
            Ok(detail) => Json(detail).into_response(),
            Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
        };
    }
    let Some(runner) = state.runners.get_remote(&id) else {
        return (StatusCode::NOT_FOUND, format!("runner `{id}` not found")).into_response();
    };
    match runner
        .worktree_status(&slug, &cfg.allowed_paths, &cfg.ignore_paths)
        .await
    {
        Ok(detail) => Json(detail).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

async fn runner_reset_session_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RunnerResetSessionRequest>,
) -> impl IntoResponse {
    let binding_ref = req
        .binding_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if id.trim().eq_ignore_ascii_case("local") {
        state
            .sessions
            .reset_session(&req.conversation_id, &req.role, binding_ref)
            .await;
        let _ = state
            .store
            .delete_agent_session(&req.conversation_id, &req.role, binding_ref);
        return StatusCode::NO_CONTENT.into_response();
    }
    let Some(runner) = state.runners.get_remote(&id) else {
        return (StatusCode::NOT_FOUND, format!("runner `{id}` not found")).into_response();
    };
    match runner
        .reset_session(&req.conversation_id, &req.role, binding_ref)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }
}

// ---------------------------------------------------------------------------
// M5: Interactive Questions, Turn-End Prompts & Guarded Role Delegation API
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RespondQuestionRequest {
    #[serde(default)]
    selected_ids: Vec<String>,
    #[serde(default)]
    selected_labels: Vec<String>,
    #[serde(default)]
    other_text: Option<String>,
    #[serde(default)]
    cancel: bool,
}

#[derive(Deserialize)]
struct AnswerMessageQuestionRequest {
    #[serde(default)]
    question_id: Option<String>,
    #[serde(default)]
    selected_ids: Vec<String>,
    #[serde(default)]
    selected_labels: Vec<String>,
    #[serde(default)]
    other_text: Option<String>,
    #[serde(default = "default_true")]
    dispatch_reply: bool,
    #[serde(default)]
    target_role: Option<String>,
    #[serde(default)]
    conversation_id: Option<String>,
}

#[derive(Deserialize)]
struct RespondDelegationRequest {
    approve: bool,
    #[serde(default)]
    patch: Option<DelegationProposalPatch>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct DelegationConfigPayload {
    delegation: DelegationConfig,
    #[serde(default)]
    mcp: Option<McpBridgeConfig>,
}

pub(crate) fn resolve_pending_question(
    state: &AppState,
    request_id: &str,
    selected_ids: Vec<String>,
    selected_labels: Vec<String>,
    other_text: Option<String>,
    cancel: bool,
) -> Result<Value, (StatusCode, String)> {
    let entry = state
        .pending_questions
        .lock()
        .unwrap()
        .remove(request_id)
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                format!("pending question `{request_id}` not found"),
            )
        })?;

    let run_id = entry.view.run_id.clone();
    let source = entry.view.source.clone();
    let prompt = entry.view.prompt.clone();
    let response = if cancel {
        QuestionResponse::Cancelled
    } else {
        let mut resolved_labels = selected_labels;
        if resolved_labels.is_empty() && !selected_ids.is_empty() {
            for id in &selected_ids {
                if let Some(opt) = prompt.options.iter().find(|o| o.id == *id) {
                    resolved_labels.push(opt.label.clone());
                } else {
                    resolved_labels.push(id.clone());
                }
            }
        }
        let clean_other = normalize_opt_str(other_text);
        QuestionResponse::Answered {
            selected_ids,
            selected_labels: resolved_labels,
            other_text: clean_other,
        }
    };

    let summary = format_question_response_summary(&prompt, &response);
    let record = QaInteractionRecord {
        request_id: request_id.to_string(),
        source,
        prompt,
        response: response.clone(),
        answered_at: Utc::now().timestamp(),
    };
    state.record_run_qa_interaction(&run_id, record.clone());
    let _ = entry.tx.send(response.clone());
    state.broadcast_json(&serde_json::json!({
        "type": "question_resolved",
        "request_id": request_id,
        "run_id": run_id,
        "qa": record,
    }));

    Ok(serde_json::json!({
        "request_id": request_id,
        "status": if cancel { "cancelled" } else { "answered" },
        "summary": summary,
    }))
}

async fn list_questions_api(State(state): State<AppState>) -> Json<Vec<PendingQuestionView>> {
    Json(state.snapshot_pending_questions())
}

async fn respond_question_api(
    State(state): State<AppState>,
    Path(request_id): Path<String>,
    Json(req): Json<RespondQuestionRequest>,
) -> impl IntoResponse {
    match resolve_pending_question(
        &state,
        &request_id,
        req.selected_ids,
        req.selected_labels,
        req.other_text,
        req.cancel,
    ) {
        Ok(val) => Json(val).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn answer_message_question_api(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<AnswerMessageQuestionRequest>,
) -> impl IntoResponse {
    let Ok(Some(msg)) = state.store.get_message(id) else {
        return (StatusCode::NOT_FOUND, format!("message #{id} not found")).into_response();
    };

    let mut prompts: Vec<QuestionPrompt> = msg
        .meta
        .get("questions")
        .and_then(|v| serde_json::from_value::<Vec<QuestionPrompt>>(v.clone()).ok())
        .unwrap_or_default();
    if prompts.is_empty() {
        prompts = extract_question_blocks(&msg.content);
    }

    let prompt = req
        .question_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|qid| prompts.iter().find(|p| p.id == qid).cloned())
        .or_else(|| prompts.first().cloned())
        .unwrap_or_else(|| QuestionPrompt {
            id: req
                .question_id
                .clone()
                .unwrap_or_else(|| "q1".to_string()),
            question: format!("Follow-up choice on #{id}"),
            context: None,
            options: Vec::new(),
            multi_select: false,
            allow_other: true,
            other_placeholder: None,
        });

    let mut resolved_labels = req.selected_labels;
    if resolved_labels.is_empty() && !req.selected_ids.is_empty() {
        for sid in &req.selected_ids {
            if let Some(opt) = prompt.options.iter().find(|o| o.id == *sid) {
                resolved_labels.push(opt.label.clone());
            } else {
                resolved_labels.push(sid.clone());
            }
        }
    }
    let clean_other = normalize_opt_str(req.other_text);
    if req.selected_ids.is_empty() && resolved_labels.is_empty() && clean_other.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            "select at least one option or enter custom response text",
        )
            .into_response();
    }

    let response = QuestionResponse::Answered {
        selected_ids: req.selected_ids,
        selected_labels: resolved_labels,
        other_text: clean_other,
    };
    let summary = format_question_response_summary(&prompt, &response);
    let record = QaInteractionRecord {
        request_id: format!("turn-end-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
        source: "turn_end_block".into(),
        prompt: prompt.clone(),
        response,
        answered_at: Utc::now().timestamp(),
    };

    let mut existing_qa: Vec<QaInteractionRecord> = msg
        .meta
        .get("qa_interactions")
        .and_then(|v| serde_json::from_value::<Vec<QaInteractionRecord>>(v.clone()).ok())
        .unwrap_or_default();
    existing_qa.push(record);

    let mut patch = HashMap::new();
    if let Ok(val) = serde_json::to_value(&existing_qa) {
        patch.insert("qa_interactions".into(), val);
    }

    let updated = match state.store.merge_message_meta(id, &patch) {
        Ok(Some(u)) => {
            state.broadcast_json(&serde_json::json!({
                "type": "message_updated",
                "message": u,
            }));
            u
        }
        Ok(None) => return (StatusCode::NOT_FOUND, format!("message #{id} not found")).into_response(),
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };

    if req.dispatch_reply {
        let cfg = state.config_snapshot();
        let target_role = normalize_opt_str(req.target_role)
            .map(|s| s.trim_start_matches('@').trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| msg.role.clone())
            .unwrap_or(cfg.default_role);
        let conv_id = normalize_opt_str(req.conversation_id).unwrap_or(msg.conversation_id.clone());
        let reply_prompt = format!(
            "@{target_role} Regarding #{id} (\"{}\"): {summary}",
            prompt.question
        );
        submit_user_dispatch(
            state.clone(),
            conv_id,
            reply_prompt,
            Some(vec![target_role]),
            None,
            None,
            true,
        );
    }

    Json(serde_json::json!({
        "message": updated,
        "summary": summary,
        "dispatched": req.dispatch_reply,
    }))
    .into_response()
}

async fn list_delegations_api(State(state): State<AppState>) -> Json<Vec<PendingDelegationView>> {
    Json(state.snapshot_pending_delegations())
}

async fn respond_delegation_api(
    State(state): State<AppState>,
    Path(request_id): Path<String>,
    Json(req): Json<RespondDelegationRequest>,
) -> impl IntoResponse {
    match resolve_pending_delegation(&state, &request_id, req.approve, req.patch, req.reason).await {
        Ok(val) => Json(val).into_response(),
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

#[derive(Deserialize)]
struct ProjectMcpUpdate {
    allow_mcp_servers: Vec<String>,
}

fn project_mcp_view(cfg: &args0_core::config::ProjectConfig, project_root: &std::path::Path) -> Value {
    let agents: Vec<_> = cfg
        .roles
        .iter()
        .flat_map(|role| {
            let policy = role.effective_tool_isolation(&cfg.acp.tool_isolation);
            role.effective_bindings().into_iter().map(move |binding| {
                serde_json::json!({
                    "role": role.name,
                    "binding": binding.id,
                    "provider": binding.provider.as_str(),
                    "enabled": binding.enabled,
                    "runner": binding.runner_node.as_ref().or(role.runner_node.as_ref()),
                    "policy": policy,
                    "role_override": role.tool_isolation.is_some(),
                })
            })
        })
        .collect();

    // One entry per distinct provider used by the project's role bindings, listing the
    // MCP servers already configured in that agent CLI on this machine.
    let mut providers: Vec<AcpProvider> = Vec::new();
    for role in &cfg.roles {
        for binding in role.effective_bindings() {
            if !providers.contains(&binding.provider) {
                providers.push(binding.provider);
            }
        }
    }
    let provider_servers: Vec<_> = providers
        .iter()
        .map(|provider| {
            let servers = resolve_effective_command(&cfg.acp, provider).and_then(|spec| {
                discover_provider_mcp_servers(provider, &spec, Some(project_root))
            });
            serde_json::json!({
                "provider": provider.as_str(),
                "display_name": provider_display_name(provider.as_str()),
                "discoverable": servers.is_some(),
                "servers": servers.unwrap_or_default(),
            })
        })
        .collect();

    serde_json::json!({
        "policy": cfg.acp.tool_isolation,
        "providers": provider_servers,
        "agents": agents,
    })
}

async fn get_project_mcp(State(state): State<AppState>) -> Json<Value> {
    Json(project_mcp_view(&state.config_snapshot(), &state.project_root))
}

async fn update_project_mcp(
    State(state): State<AppState>,
    Json(req): Json<ProjectMcpUpdate>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let mut names: Vec<_> = req
        .allow_mcp_servers
        .iter()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect();
    if names.iter().any(|name| name.chars().any(char::is_control)) {
        return Err((
            StatusCode::BAD_REQUEST,
            "Server names cannot contain control characters".into(),
        ));
    }
    names.sort();
    names.dedup();

    let mut config = state.config.write().unwrap();
    let mut updated = config.clone();
    updated.acp.tool_isolation = ToolIsolationConfig {
        allow_mcp_servers: names,
        ..updated.acp.tool_isolation
    };
    updated.save(&state.project_root).map_err(|err| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to save project configuration: {err}"),
        )
    })?;
    *config = updated;
    Ok(Json(project_mcp_view(&config, &state.project_root)))
}

async fn get_delegation_config_api(State(state): State<AppState>) -> Json<DelegationConfigPayload> {
    let cfg = state.config_snapshot();
    Json(DelegationConfigPayload {
        delegation: cfg.delegation,
        mcp: Some(cfg.mcp),
    })
}

async fn update_delegation_config_api(
    State(state): State<AppState>,
    Json(req): Json<DelegationConfigPayload>,
) -> impl IntoResponse {
    if req.delegation.max_depth == 0 || req.delegation.max_depth > 16 {
        return (
            StatusCode::BAD_REQUEST,
            "delegation max_depth must be between 1 and 16",
        )
            .into_response();
    }
    if req.delegation.max_chain_runs == 0 {
        return (
            StatusCode::BAD_REQUEST,
            "delegation max_chain_runs must be >= 1",
        )
            .into_response();
    }

    let cfg_to_save = {
        let mut cfg = state.config.write().unwrap();
        cfg.delegation = req.delegation;
        if let Some(mcp) = req.mcp {
            cfg.mcp = mcp;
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

    state.broadcast_json(&serde_json::json!({
        "type": "delegation_config_updated",
        "delegation": cfg_to_save.delegation,
        "mcp": cfg_to_save.mcp,
    }));

    Json(DelegationConfigPayload {
        delegation: cfg_to_save.delegation,
        mcp: Some(cfg_to_save.mcp),
    })
    .into_response()
}


// ---------------------------------------------------------------------------
// M7: Deterministic verification checks (`[[checks]]`)
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct ChecksConfigPayload {
    checks: Vec<args0_core::checks::CheckSpec>,
}

#[derive(Deserialize, Default)]
struct RunChecksRequest {
    /// Check names to run; empty (or `["all"]`) runs every configured check.
    #[serde(default)]
    names: Vec<String>,
}

#[derive(Serialize)]
struct RunChecksResponse {
    runs: Vec<args0_core::checks::CheckRun>,
}

#[derive(Deserialize)]
struct CheckHistoryQuery {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

fn worktree_lookup_error(err: anyhow::Error) -> Response {
    let msg = err.to_string();
    let status = if msg.contains("not found") {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::BAD_REQUEST
    };
    (status, msg).into_response()
}

async fn get_checks_config_api(State(state): State<AppState>) -> Json<ChecksConfigPayload> {
    Json(ChecksConfigPayload {
        checks: state.config_snapshot().checks,
    })
}

async fn update_checks_config_api(
    State(state): State<AppState>,
    Json(req): Json<ChecksConfigPayload>,
) -> impl IntoResponse {
    if let Err(err) = args0_core::checks::validate_checks(&req.checks) {
        return (StatusCode::BAD_REQUEST, err.to_string()).into_response();
    }
    // Persist first and publish in memory only on success, so a failed save never leaves an
    // unsaved check definition active. The write guard serializes concurrent config updates.
    let cfg_to_save = {
        let mut guard = state.config.write().unwrap();
        let mut next = guard.clone();
        next.checks = req.checks;
        if let Err(err) = next.save(&state.project_root) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed saving config.toml: {err}"),
            )
                .into_response();
        }
        *guard = next.clone();
        next
    };
    state.broadcast_json(&serde_json::json!({
        "type": "checks_config_updated",
        "checks": cfg_to_save.checks,
    }));
    Json(ChecksConfigPayload {
        checks: cfg_to_save.checks,
    })
    .into_response()
}

async fn get_worktree_checks_api(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    let slug = slug.trim().to_string();
    let wt_path = match state.worktrees.resolve_worktree_path(&slug) {
        Ok(p) => p,
        Err(err) => return worktree_lookup_error(err),
    };
    Json(crate::checks::worktree_checks_view(&state, &slug, &wt_path).await).into_response()
}

async fn run_worktree_checks_api(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    body: Option<Json<RunChecksRequest>>,
) -> impl IntoResponse {
    let slug = slug.trim().to_string();
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let wt_path = match state.worktrees.resolve_worktree_path(&slug) {
        Ok(p) => p,
        Err(err) => return worktree_lookup_error(err),
    };
    let specs = match crate::checks::resolve_specs(&state, &req.names) {
        Ok(s) => s,
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    };
    match crate::checks::enqueue_checks(&state, &slug, wt_path, specs, "user") {
        Ok(enqueued) => Json(RunChecksResponse {
            runs: enqueued.into_iter().map(|e| e.run).collect(),
        })
        .into_response(),
        Err(err) => (StatusCode::CONFLICT, err.to_string()).into_response(),
    }
}

async fn worktree_check_history_api(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Query(query): Query<CheckHistoryQuery>,
) -> impl IntoResponse {
    let slug = slug.trim().to_string();
    let name = query
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match state
        .store
        .list_check_runs(&slug, name, query.limit.unwrap_or(50))
    {
        Ok(runs) => Json(RunChecksResponse { runs }).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn worktree_background_api(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    Json(crate::checks::background_view(&state, slug.trim())).into_response()
}

async fn get_check_run_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match crate::checks::get_run(&state, &id) {
        Some(run) => Json(run).into_response(),
        None => (StatusCode::NOT_FOUND, format!("check run `{id}` not found")).into_response(),
    }
}

async fn cancel_check_run_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if state.checks.cancel(&id) {
        StatusCode::ACCEPTED.into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            format!("check run `{id}` is not queued or running"),
        )
            .into_response()
    }
}

// ---------------------------------------------------------------------------
// M8: Managed preview services (`[[services]]`)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ServicesConfigUpdate {
    services: Vec<args0_core::services::ServiceSpec>,
}

#[derive(Serialize)]
struct ServicesConfigResponse {
    project_id: String,
    preview_enabled: bool,
    preview_origin: Option<String>,
    services: Vec<args0_core::services::ServiceSpec>,
    active: Vec<args0_core::services::ServiceInstanceView>,
}

#[derive(Deserialize, Default)]
struct ServiceLogsQuery {
    #[serde(default)]
    since: Option<u64>,
    #[serde(default)]
    limit: Option<usize>,
}

/// Default number of log lines returned when no `limit` is given.
const DEFAULT_SERVICE_LOG_LINES: usize = 500;

fn services_config_response(state: &AppState) -> ServicesConfigResponse {
    let preview_origin = state.services.preview_origin();
    ServicesConfigResponse {
        project_id: state.services.project_id().to_string(),
        preview_enabled: preview_origin.is_some(),
        preview_origin,
        services: state.config_snapshot().services,
        active: state.services.instances(None, true),
    }
}

async fn get_services_config_api(State(state): State<AppState>) -> Json<ServicesConfigResponse> {
    Json(services_config_response(&state))
}

async fn update_services_config_api(
    State(state): State<AppState>,
    Json(req): Json<ServicesConfigUpdate>,
) -> impl IntoResponse {
    if let Err(err) = args0_core::services::validate_services(&req.services) {
        return (StatusCode::BAD_REQUEST, err.to_string()).into_response();
    }
    // Persist first and publish in memory only on success (same contract as `[[checks]]`).
    {
        let mut guard = state.config.write().unwrap();
        let mut next = guard.clone();
        next.services = req.services;
        if let Err(err) = next.save(&state.project_root) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed saving config.toml: {err}"),
            )
                .into_response();
        }
        *guard = next;
    }
    crate::services::stop_unconfigured(&state);
    let resp = services_config_response(&state);
    state.broadcast_json(&serde_json::json!({
        "type": "services_config_updated",
        "project_id": resp.project_id,
        "services": resp.services,
    }));
    Json(resp).into_response()
}

async fn get_worktree_services_api(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    let slug = slug.trim().to_string();
    if let Err(err) = state.worktrees.resolve_worktree_path(&slug) {
        return worktree_lookup_error(err);
    }
    Json(crate::services::worktree_services_view(&state, &slug)).into_response()
}

fn resolve_service_request(
    state: &AppState,
    slug: &str,
    name: &str,
) -> Result<(PathBuf, args0_core::services::ServiceSpec), Response> {
    let wt_path = state
        .worktrees
        .resolve_worktree_path(slug)
        .map_err(worktree_lookup_error)?;
    let cfg = state.config_snapshot();
    let spec = cfg.find_service(name).cloned().ok_or_else(|| {
        let known: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
        (
            StatusCode::NOT_FOUND,
            if known.is_empty() {
                "no [[services]] are configured in .args0/config.toml".to_string()
            } else {
                format!("unknown service `{name}` (configured: {})", known.join(", "))
            },
        )
            .into_response()
    })?;
    Ok((wt_path, spec))
}

async fn start_worktree_service_api(
    State(state): State<AppState>,
    Path((slug, name)): Path<(String, String)>,
) -> impl IntoResponse {
    let slug = slug.trim().to_string();
    let (wt_path, spec) = match resolve_service_request(&state, &slug, &name) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match crate::services::start_service(&state, &slug, wt_path, &spec, "user") {
        Ok(view) => Json(view).into_response(),
        Err(err) => (StatusCode::CONFLICT, err.to_string()).into_response(),
    }
}

async fn stop_worktree_service_api(
    State(state): State<AppState>,
    Path((slug, name)): Path<(String, String)>,
) -> impl IntoResponse {
    let slug = slug.trim().to_string();
    let canonical = state
        .config_snapshot()
        .find_service(&name)
        .map(|s| s.name.clone())
        .unwrap_or(name);
    match crate::services::stop_service(&state, &slug, &canonical).await {
        Some(view) => Json(view).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            format!("service `{canonical}` is not running in worktree `{slug}`"),
        )
            .into_response(),
    }
}

async fn restart_worktree_service_api(
    State(state): State<AppState>,
    Path((slug, name)): Path<(String, String)>,
) -> impl IntoResponse {
    let slug = slug.trim().to_string();
    let (wt_path, spec) = match resolve_service_request(&state, &slug, &name) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match crate::services::restart_service(&state, &slug, wt_path, &spec.name, "user").await {
        Ok(view) => Json(view).into_response(),
        Err(err) => (StatusCode::CONFLICT, err.to_string()).into_response(),
    }
}

async fn worktree_service_logs_api(
    State(state): State<AppState>,
    Path((slug, name)): Path<(String, String)>,
    Query(query): Query<ServiceLogsQuery>,
) -> impl IntoResponse {
    let slug = slug.trim().to_string();
    let canonical = state
        .config_snapshot()
        .find_service(&name)
        .map(|s| s.name.clone())
        .unwrap_or(name);
    let limit = query.limit.unwrap_or(DEFAULT_SERVICE_LOG_LINES);
    match state.services.logs(&slug, &canonical, query.since, limit) {
        Some(chunk) => Json(chunk).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            format!("service `{canonical}` has not been started in worktree `{slug}`"),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optimizer_update_distinguishes_omitted_and_explicit_entry_points() {
        let legacy: OptimizerConfigUpdate = serde_json::from_value(serde_json::json!({
            "thread_step": 7,
        }))
        .unwrap();
        assert!(legacy.entry_points.is_none());
        assert_eq!(legacy.optimizer.thread_step, 7);

        let older_client: OptimizerConfigUpdate = serde_json::from_value(serde_json::json!({
            "thread_step": 8,
            "entry_points": { "enabled": false, "max_chars": 990 },
        }))
        .unwrap();
        let entry_points = older_client.entry_points.unwrap();
        assert!(!entry_points.config.enabled);
        assert_eq!(entry_points.config.max_chars, 990);
        assert!(entry_points.experiment.is_none());
        assert_eq!(older_client.optimizer.thread_step, 8);
        let mut current = EntryPointsConfig::default();
        current.evidence_reuse = true;
        current.evidence_cache_max_bytes = 65535;
        assert!(current.validate().is_err());
        current.evidence_cache_max_bytes = 65536;
        assert!(current.validate().is_ok());
        current.context_lookup_roles = vec!["Coder".into()];
        current.lsp_servers.insert("rust".into(), args0_core::config::LspServerConfig {
            command: "rust-analyzer".into(),
            extensions: vec!["rs".into()],
            ..Default::default()
        });
        current.offload_discovery = true;
        let merged = merge_entry_points_update(&current, Some(entry_points));
        assert_eq!(merged.lsp_servers, current.lsp_servers);
        assert_eq!(merged.context_lookup_roles, current.context_lookup_roles);
        assert!(merged.evidence_reuse);
        assert!(merged.offload_discovery);
        assert_eq!(merged.evidence_cache_max_bytes, 65536);
        current.context_lookup_roles = vec![" ".into()];
        assert!(current.validate().is_err());

        let explicit: OptimizerConfigUpdate = serde_json::from_value(serde_json::json!({
            "thread_step": 9,
            "entry_points": {
                "enabled": true,
                "experiment": { "id": "card-v1", "control_pct": 5, "shadow_pct": 15 }
            },
        }))
        .unwrap();
        let entry_points = explicit.entry_points.unwrap();
        assert!(entry_points.config.enabled);
        assert_eq!(
            entry_points.experiment,
            Some(EntryPointsExperimentConfig {
                id: "card-v1".into(),
                control_pct: 5,
                shadow_pct: 15,
            })
        );
        assert_eq!(explicit.optimizer.thread_step, 9);
    }

    #[tokio::test]
    async fn offload_opportunities_api_respects_flag_and_returns_ranked_rows() {
        let dir = ApiTestDir::new("offload-api");
        let state = optimizer_test_state(&dir.0, EntryPointsConfig::default());
        let calls = vec![
            serde_json::json!({"kind": "execute", "status": "completed", "input": {"cmd": "rg foo"}}),
            serde_json::json!({"kind": "read", "status": "completed", "input": {"path": "a.rs", "StartLine": 1, "EndLine": 5}}),
        ];
        let mut meta = std::collections::HashMap::new();
        meta.insert("tool_calls".into(), serde_json::json!(calls));
        meta.insert(
            "entry_point_observation".into(),
            serde_json::json!({"role_class": "worker", "cold": true}),
        );
        state
            .store
            .insert_message(
                "main",
                args0_core::models::MessageKind::Result,
                Some("Coder"),
                "done",
                &[],
                None,
                None,
                None,
                &meta,
            )
            .unwrap();

        // Flag off by default: refresh writes nothing and endpoint returns disabled/empty.
        let cfg_off = state.config_snapshot();
        assert!(!cfg_off.optimizer.entry_points.offload_discovery);
        let _ = state
            .repo_analysis
            .refresh(cfg_off, state.store.clone(), true)
            .await;
        let project_id = state.repo_analysis.project_id().to_string();
        assert_eq!(state.store.offload_watermark(&project_id).unwrap(), None);
        assert!(state
            .store
            .top_offload_opportunities(&project_id, 20)
            .unwrap()
            .is_empty());

        let resp = offload_opportunities_api(State(state.clone())).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["enabled"], false);
        assert!(json["opportunities"].as_array().unwrap().is_empty());

        // Turn flag on: refresh populates watermark & patterns, endpoint returns top rows.
        {
            let mut cfg = state.config.write().unwrap();
            cfg.optimizer.entry_points.offload_discovery = true;
        }
        let cfg_on = state.config_snapshot();
        let _ = state
            .repo_analysis
            .refresh(cfg_on, state.store.clone(), true)
            .await;
        let resp_on = offload_opportunities_api(State(state.clone())).await;
        assert_eq!(resp_on.status(), StatusCode::OK);
        let body_on = axum::body::to_bytes(resp_on.into_body(), usize::MAX)
            .await
            .unwrap();
        let json_on: serde_json::Value = serde_json::from_slice(&body_on).unwrap();
        assert_eq!(json_on["enabled"], true);
        let opps = json_on["opportunities"].as_array().unwrap();
        assert_eq!(opps.len(), 1);
        assert_eq!(opps[0]["sequence"], "search>range_read");
        assert_eq!(
            opps[0]["candidate_replacement"],
            "context_lookup read/references (P3)"
        );
    }

    #[tokio::test]
    async fn promotion_report_and_review_dispositions_apis_work() {
        let dir = ApiTestDir::new("p6-promo-api");
        let state = optimizer_test_state(&dir.0, EntryPointsConfig::default());
        let c1 = state.store.create_conversation(None, "C1").unwrap();
        let c2 = state.store.create_conversation(None, "C2").unwrap();

        for (conv_id, arm, nav) in [(&c1.id, "control", 8), (&c2.id, "active", 4)] {
            let mut meta = std::collections::HashMap::new();
            meta.insert(
                "entry_point_observation".into(),
                serde_json::json!({
                    "version": 1,
                    "arm": arm,
                    "experiment_id": "exp-api",
                    "exposure": arm,
                    "role_class": "worker",
                    "cold": true,
                    "acquisition_ms": 12.0,
                    "outcome": {
                        "target_basis": "turn_diff",
                        "eligible_target_count": 1,
                        "recall_at_5": 0.5,
                        "navigation_calls": nav,
                        "total_calls": nav + 1
                    }
                }),
            );
            state
                .store
                .insert_message(
                    conv_id,
                    args0_core::models::MessageKind::Result,
                    Some("Coder"),
                    "done",
                    &[],
                    None,
                    None,
                    None,
                    &meta,
                )
                .unwrap();
        }

        let resp = promotion_report_api(
            State(state.clone()),
            Query(OptimizerMetricsQuery {
                days: Some(14),
                conversation_id: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["overall_verdict"], "hold");
        assert_eq!(json["comparisons"].as_array().unwrap().len(), 1);
        assert_eq!(json["comparisons"][0]["experiment_id"], "exp-api");

        let post_resp = record_review_disposition_api(
            State(state.clone()),
            Json(RecordReviewDispositionBody {
                conversation_id: c1.id.clone(),
                message_id: Some(7),
                reviewer: "Reviewer".into(),
                strategy: "correctness".into(),
                confirmed: vec!["D-1".into()],
                false_positives: 0,
            }),
        )
        .await;
        assert_eq!(post_resp.status(), StatusCode::CREATED);

        let list_resp = list_review_dispositions_api(
            State(state.clone()),
            Query(ReviewDispositionsQuery {
                conversation_id: Some(c1.id.clone()),
            }),
        )
        .await;
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_body = axum::body::to_bytes(list_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let rows: Vec<args0_store::db::ReviewDispositionRow> =
            serde_json::from_slice(&list_body).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].confirmed, vec!["D-1".to_string()]);
    }

    struct ApiTestDir(PathBuf);
    impl ApiTestDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("args0-api-{tag}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for ApiTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn optimizer_test_state(root: &std::path::Path, entry_points: EntryPointsConfig) -> AppState {
        use args0_acp::worktree::WorktreeManager;
        use args0_core::config::ProjectConfig;
        use args0_store::blobs::BlobStore;
        use args0_store::db::Store;
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.optimizer.entry_points = entry_points;
        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        AppState::new(repo, cfg, store, blobs, worktrees)
    }

    #[tokio::test]
    async fn away_mode_persists_locally_and_broadcasts_without_granting_permissions() {
        let dir = ApiTestDir::new("away-mode");
        let state = optimizer_test_state(&dir.0, EntryPointsConfig::default());
        let config_path = state.project_root.join(".args0").join("config.toml");
        let config_before = std::fs::read(&config_path).ok();
        let mut events = state.tx.subscribe();
        assert!(!state.away_mode());
        for away_mode in [true, false] {
            let response = update_away_mode(
                State(state.clone()),
                Json(AwayModeRequest { away_mode }),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            assert_eq!(state.away_mode(), away_mode);
            assert_eq!(
                state.store.get_setting(crate::state::AWAY_MODE_SETTING).unwrap().as_deref(),
                Some(if away_mode { "true" } else { "false" })
            );
            assert_eq!(std::fs::read(&config_path).ok(), config_before, "config.toml must not change");
            assert!(!state.config_snapshot().acp.auto_approve_permissions);
            let event: Value = serde_json::from_str(&events.try_recv().unwrap()).unwrap();
            assert_eq!(event["type"], "away_mode_updated");
            assert_eq!(event["away_mode"], away_mode);
        }
    }

    #[tokio::test]
    async fn away_mode_on_answers_pending_questions() {
        let dir = ApiTestDir::new("away-mode-questions");
        let state = optimizer_test_state(&dir.0, EntryPointsConfig::default());
        let (tx, rx) = tokio::sync::oneshot::channel();
        state.pending_questions.lock().unwrap().insert(
            "q-1".into(),
            crate::state::PendingQuestionEntry {
                view: crate::state::PendingQuestionView {
                    request_id: "q-1".into(),
                    run_id: "run-1".into(),
                    conversation_id: "main".into(),
                    role: "Planner".into(),
                    source: "mcp_ask_user".into(),
                    prompt: serde_json::from_value(serde_json::json!({
                        "id": "q-1",
                        "question": "Which option?",
                        "options": [],
                    }))
                    .unwrap(),
                    created_at: 0,
                },
                tx,
            },
        );
        let response = update_away_mode(
            State(state.clone()),
            Json(AwayModeRequest { away_mode: true }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(state.pending_questions.lock().unwrap().is_empty());
        match rx.await.unwrap() {
            QuestionResponse::Answered { other_text, .. } => {
                assert_eq!(other_text.as_deref(), Some(AWAY_AUTO_ANSWER));
            }
            other => panic!("expected auto answer, got {other:?}"),
        }
    }

    async fn optimizer_get_json(state: &AppState) -> Value {
        let resp = get_optimizer_config_api(State(state.clone()))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn optimizer_put(state: &AppState, body: Value) -> (StatusCode, String) {
        let update: OptimizerConfigUpdate = serde_json::from_value(body).unwrap();
        let resp = update_optimizer_config_api(State(state.clone()), Json(update))
            .await
            .into_response();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn optimizer_update_preserves_nested_experiment_and_validates_before_mutation() {
        let dir = ApiTestDir::new("opt-experiment");
        let existing_experiment = EntryPointsExperimentConfig {
            id: "live-exp".into(),
            control_pct: 10,
            shadow_pct: 20,
        };
        let mut initial_entry_points = EntryPointsConfig::default();
        initial_entry_points.max_chars = 1_200;
        initial_entry_points.experiment = existing_experiment.clone();
        let state = optimizer_test_state(&dir.0, initial_entry_points.clone());
        let initial_thread_step = state.config_snapshot().optimizer.thread_step;
        let config_path = state.project_root.join(".args0").join("config.toml");

        let initial_view = optimizer_get_json(&state).await;
        assert_eq!(
            initial_view["config"]["entry_points"]["experiment"],
            serde_json::json!({
                "id": "live-exp",
                "control_pct": 10,
                "shadow_pct": 20
            })
        );

        // Invalid updates return 400 with a useful message and mutate nothing.
        let mut rx = state.tx.subscribe();
        let (status, body) = optimizer_put(
            &state,
            serde_json::json!({
                "thread_step": 11,
                "entry_points": {
                    "experiment": { "id": "bad-exp", "control_pct": 60, "shadow_pct": 50 }
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("at most 100"), "{body}");
        assert_eq!(
            state.config_snapshot().optimizer.thread_step,
            initial_thread_step
        );
        assert_eq!(
            state.config_snapshot().optimizer.entry_points,
            initial_entry_points
        );
        assert!(!config_path.exists());
        assert!(rx.try_recv().is_err());

        let (status, body) = optimizer_put(
            &state,
            serde_json::json!({
                "entry_points": {
                    "experiment": { "id": "   ", "control_pct": 5, "shadow_pct": 0 }
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("id must be non-empty"), "{body}");
        assert_eq!(
            state.config_snapshot().optimizer.entry_points,
            initial_entry_points
        );
        assert!(!config_path.exists());
        assert!(rx.try_recv().is_err());

        // Omitting entry_points preserves the whole existing table.
        let (status, body) = optimizer_put(&state, serde_json::json!({ "thread_step": 7 })).await;
        assert_eq!(status, StatusCode::OK);
        let view: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            view["config"]["entry_points"]["experiment"],
            serde_json::json!({
                "id": "live-exp",
                "control_pct": 10,
                "shadow_pct": 20
            })
        );
        assert_eq!(view["config"]["entry_points"]["max_chars"], 1_200);
        let snapshot = state.config_snapshot();
        assert_eq!(snapshot.optimizer.thread_step, 7);
        assert_eq!(snapshot.optimizer.entry_points, initial_entry_points);

        // Older clients that send entry_points without experiment keep the experiment
        // while replacing the rest of the entry-point table.
        let (status, body) = optimizer_put(
            &state,
            serde_json::json!({
                "thread_step": 9,
                "entry_points": { "enabled": false, "max_chars": 990 }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let view: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["config"]["entry_points"]["enabled"], false);
        assert_eq!(view["config"]["entry_points"]["max_chars"], 990);
        assert_eq!(
            view["config"]["entry_points"]["experiment"],
            serde_json::json!({
                "id": "live-exp",
                "control_pct": 10,
                "shadow_pct": 20
            })
        );
        let snapshot = state.config_snapshot();
        assert!(!snapshot.optimizer.entry_points.enabled);
        assert_eq!(snapshot.optimizer.entry_points.max_chars, 990);
        assert_eq!(
            snapshot.optimizer.entry_points.experiment,
            existing_experiment
        );

        // A supplied experiment object replaces the allocation; {} resets defaults.
        let (status, body) = optimizer_put(
            &state,
            serde_json::json!({ "entry_points": { "experiment": {} } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let view: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            view["config"]["entry_points"]["experiment"],
            serde_json::json!({ "id": "", "control_pct": 0, "shadow_pct": 0 })
        );
        assert_eq!(
            state.config_snapshot().optimizer.entry_points.experiment,
            EntryPointsExperimentConfig::default()
        );
        assert_eq!(
            optimizer_get_json(&state).await["config"]["entry_points"]["experiment"],
            serde_json::json!({ "id": "", "control_pct": 0, "shadow_pct": 0 })
        );

        // A valid experiment change is persisted and returned by both update and GET views.
        let changed_experiment = EntryPointsExperimentConfig {
            id: "new-exp".into(),
            control_pct: 5,
            shadow_pct: 15,
        };
        let (status, body) = optimizer_put(
            &state,
            serde_json::json!({
                "entry_points": {
                    "max_chars": 1111,
                    "experiment": {
                        "id": "new-exp",
                        "control_pct": 5,
                        "shadow_pct": 15
                    }
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let view: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            view["config"]["entry_points"]["experiment"],
            serde_json::json!({ "id": "new-exp", "control_pct": 5, "shadow_pct": 15 })
        );
        assert_eq!(view["config"]["entry_points"]["max_chars"], 1111);
        assert_eq!(
            optimizer_get_json(&state).await["config"]["entry_points"]["experiment"],
            serde_json::json!({ "id": "new-exp", "control_pct": 5, "shadow_pct": 15 })
        );
        let saved = args0_core::config::ProjectConfig::load_or_default(&state.project_root).unwrap();
        assert_eq!(
            saved.optimizer.entry_points.experiment,
            changed_experiment
        );
        assert_eq!(saved.optimizer.entry_points.max_chars, 1111);

        // Invalid input after a persisted update leaves memory and disk untouched.
        let before = std::fs::read_to_string(&config_path).unwrap();
        let (status, body) = optimizer_put(
            &state,
            serde_json::json!({
                "entry_points": {
                    "experiment": { "id": "broken", "control_pct": 100, "shadow_pct": 1 }
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("at most 100"), "{body}");
        assert_eq!(
            state.config_snapshot().optimizer.entry_points.experiment,
            changed_experiment
        );
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), before);
    }

    #[test]
    fn origin_parsing_and_host_matching_validate_strictly() {
        assert_eq!(
            parse_origin("http://127.0.0.1:7420"),
            Some(("http".into(), "127.0.0.1".into(), 7420))
        );
        assert_eq!(
            parse_origin("HTTPS://Example.COM"),
            Some(("https".into(), "example.com".into(), 443))
        );
        assert_eq!(
            parse_origin("http://[::1]:7420"),
            Some(("http".into(), "[::1]".into(), 7420))
        );
        assert!(parse_origin("null").is_none());
        assert!(parse_origin("NULL").is_none());
        assert!(parse_origin("file:///etc/passwd").is_none());
        assert!(parse_origin("javascript:alert(1)").is_none());
        assert!(parse_origin("http://127.0.0.1:7420/path").is_none());
        assert!(parse_origin("http://127.0.0.1:7420?q=1").is_none());
        assert!(parse_origin("http://user@127.0.0.1:7420").is_none());
        assert!(parse_origin("http://127.0.0.1:0").is_none());

        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:7420"));
        assert!(origin_is_same_host("http://127.0.0.1:7420", &headers));
        assert!(!origin_is_same_host("http://127.0.0.1:7421", &headers));
        assert!(!origin_is_same_host("http://evil.example:7420", &headers));
        assert!(!origin_is_same_host("null", &headers));

        headers.insert(header::HOST, HeaderValue::from_static("example.com"));
        assert!(origin_is_same_host("https://Example.COM:443", &headers));
        assert!(origin_is_same_host("http://example.com:80", &headers));

        headers.insert(header::HOST, HeaderValue::from_static("[::1]:7420"));
        assert!(origin_is_same_host("http://[::1]:7420", &headers));
        assert!(origin_is_same_host("http://[0:0:0:0:0:0:0:1]:7420", &headers));
        headers.insert(
            header::HOST,
            HeaderValue::from_static("[0:0:0:0:0:0:0:1]:7420"),
        );
        assert!(origin_is_same_host("http://[::1]:7420", &headers));
        headers.insert(header::HOST, HeaderValue::from_static("127.1:7420"));
        assert!(origin_is_same_host("http://127.0.0.1:7420", &headers));

        let allowed = vec![
            "https://trusted.example:8443/".to_string(),
            "http://[0:0:0:0:0:0:0:1]:8443".to_string(),
            "http://127.1:8080".to_string(),
        ];
        assert_eq!(
            origin_matches_allowed("https://TRUSTED.example:8443", &allowed).as_deref(),
            Some("https://TRUSTED.example:8443")
        );
        assert_eq!(
            origin_matches_allowed("http://[::1]:8443", &allowed).as_deref(),
            Some("http://[::1]:8443")
        );
        assert_eq!(
            origin_matches_allowed("http://127.0.0.1:8080", &allowed).as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert!(origin_matches_allowed("http://trusted.example:8443", &allowed).is_none());
        assert!(origin_matches_allowed("https://trusted.example", &allowed).is_none());
        assert!(is_plain_http_origin("http://[::1]:7420"));
        assert!(!is_plain_http_origin("http://[::1]:7420/"));
    }

    #[test]
    fn protected_check_event_classification() {
        assert!(is_protected_event(r#"{"type":"check_log","lines":["hi"]}"#));
        assert!(is_protected_event(r#"{"type":"repo_analysis_updated","status":{}}"#));
        assert!(is_protected_event(r#"{"type":"check_updated","run":{}}"#));
        assert!(is_protected_event(r#"{"type":"checks_config_updated","checks":[]}"#));
        assert!(is_protected_event(r#"{"type":"service_updated","instance":{}}"#));
        assert!(is_protected_event(r#"{"type":"service_log","lines":["hi"]}"#));
        assert!(is_protected_event(r#"{"type":"services_config_updated","services":[]}"#));
        assert!(is_protected_event(r#"{"type":"SERVICE_LOG","lines":["hi"]}"#));
        assert!(is_protected_event(r#"{"type":"\u0073ervice_log"}"#));
        assert!(!is_protected_event(r#"{"type":"serviced"}"#));
        assert!(is_protected_event(r#"{"type":"CHECK_LOG","lines":["hi"]}"#));
        assert!(is_protected_event(r#"{"type":"\u0063heck_log"}"#));
        assert!(is_protected_event(r#"{"type":"jobs_changed","worktree":"thread-a"}"#));
        assert!(is_protected_event(r#"{"type":"JOBS_CHANGED"}"#));
        assert!(is_protected_event(r#"{"type":"\u006aobs_changed"}"#));
        assert!(is_protected_event(r#"{"type":"job_updated"}"#));
        assert!(!is_protected_event(r#"{"type":"jobsite"}"#));
        assert!(is_protected_event("not json"));
        assert!(is_protected_event("[]"));
        assert!(is_protected_event(r#"["message"]"#));
        assert!(is_protected_event(r#"["worktrees_updated"]"#));
        assert!(is_protected_event(r#""message""#));
        assert!(is_protected_event(r#"{"active_checks":[]}"#));
        assert!(is_protected_event(r#"{"type":null,"lines":["sample"]}"#));
        assert!(is_protected_event(r#"{"type":"","lines":["sample"]}"#));
        assert!(is_protected_event(r#"{"type":"   "}"#));
        assert!(is_protected_event(r#"{"type":" message"}"#));
        assert!(is_protected_event(r#"{"type":123}"#));
        assert!(is_protected_event(r#"{"type":"check_log","type":"message"}"#));
        assert!(is_protected_event(r#"{"\u0074ype":"check_log","type":"message"}"#));
        assert!(!is_protected_event(r#"{"type":"message","message":{}}"#));
        assert!(!is_protected_event(r#"{"type":"worktrees_updated"}"#));
        assert!(!is_protected_event(r#"{"type":"run_delta","text":"ok"}"#));
    }

    #[test]
    fn agent_update_keeps_omitted_fields_verbatim() {
        let current = AcpCommandSpec {
            program: "opencode".into(),
            args: vec!["--flag value".into()],
            env: [("MULTI".to_string(), " a\nb ".to_string())]
                .into_iter()
                .collect(),
        };
        let kept = merge_agent_update(Some(&current), "/opt/opencode".into(), None, None);
        assert_eq!(kept.program, "/opt/opencode");
        assert_eq!(kept.args, current.args);
        assert_eq!(kept.env, current.env);

        let edited = merge_agent_update(
            Some(&current),
            "opencode".into(),
            Some(vec![" acp ".into(), "".into()]),
            Some(HashMap::new()),
        );
        assert_eq!(edited.args, vec!["acp".to_string()]);
        assert!(edited.env.is_empty());

        let new = merge_agent_update(None, "x".into(), None, None);
        assert!(new.args.is_empty() && new.env.is_empty());
    }

    #[tokio::test]
    async fn scratchpad_apis_roundtrip() {
        let dir = ApiTestDir::new("scratchpad-api");
        let state = optimizer_test_state(&dir.0, EntryPointsConfig::default());

        // Reject empty text
        let bad = create_scratchpad_item_api(
            State(state.clone()),
            Json(CreateScratchpadItemBody {
                text: "   ".into(),
            }),
        )
        .await;
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        // Create two items
        let resp1 = create_scratchpad_item_api(
            State(state.clone()),
            Json(CreateScratchpadItemBody {
                text: "bug: diff inspector flickers".into(),
            }),
        )
        .await;
        assert_eq!(resp1.status(), StatusCode::CREATED);
        let bytes1 = axum::body::to_bytes(resp1.into_body(), usize::MAX)
            .await
            .unwrap();
        let item1: args0_store::db::ScratchpadItem = serde_json::from_slice(&bytes1).unwrap();

        let resp2 = create_scratchpad_item_api(
            State(state.clone()),
            Json(CreateScratchpadItemBody {
                text: "idea: keyboard nav".into(),
            }),
        )
        .await;
        assert_eq!(resp2.status(), StatusCode::CREATED);
        let bytes2 = axum::body::to_bytes(resp2.into_body(), usize::MAX)
            .await
            .unwrap();
        let item2: args0_store::db::ScratchpadItem = serde_json::from_slice(&bytes2).unwrap();

        // Mark item2 done
        let upd = update_scratchpad_item_api(
            State(state.clone()),
            Path(item2.id.clone()),
            Json(UpdateScratchpadItemBody {
                text: None,
                done: Some(true),
            }),
        )
        .await;
        assert_eq!(upd.status(), StatusCode::OK);

        // Clear done removes item2
        let cleared = clear_done_scratchpad_items_api(State(state.clone())).await;
        assert_eq!(cleared.status(), StatusCode::OK);
        let cbytes = axum::body::to_bytes(cleared.into_body(), usize::MAX)
            .await
            .unwrap();
        let cval: serde_json::Value = serde_json::from_slice(&cbytes).unwrap();
        assert_eq!(cval["deleted"], 1);

        // List shows only item1
        let list = list_scratchpad_items_api(State(state.clone())).await;
        assert_eq!(list.status(), StatusCode::OK);
        let lbytes = axum::body::to_bytes(list.into_body(), usize::MAX)
            .await
            .unwrap();
        let items: Vec<args0_store::db::ScratchpadItem> =
            serde_json::from_slice(&lbytes).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, item1.id);

        // Delete item1
        let del = delete_scratchpad_item_api(State(state.clone()), Path(item1.id.clone())).await;
        assert_eq!(del.status(), StatusCode::NO_CONTENT);
        let del_again = delete_scratchpad_item_api(State(state), Path(item1.id)).await;
        assert_eq!(del_again.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn message_pin_api_roundtrip() {
        let dir = ApiTestDir::new("message-pin-api");
        let state = optimizer_test_state(&dir.0, EntryPointsConfig::default());

        let msg = state
            .store
            .insert_message(
                "main",
                MessageKind::Record,
                Some("Coder"),
                "important note",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();

        let missing = update_message_pin(
            State(state.clone()),
            Path(999_999),
            Json(UpdateMessagePinRequest { pinned: true }),
        )
        .await
        .into_response();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let pin_resp = update_message_pin(
            State(state.clone()),
            Path(msg.id),
            Json(UpdateMessagePinRequest { pinned: true }),
        )
        .await
        .into_response();
        assert_eq!(pin_resp.status(), StatusCode::OK);
        let pbytes = axum::body::to_bytes(pin_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let pinned_msg: Message = serde_json::from_slice(&pbytes).unwrap();
        let pinned_at = pinned_msg
            .meta
            .get("pinned_at")
            .and_then(Value::as_i64)
            .expect("pinned_at should be an integer");

        let Json(listed) = list_messages_api(
            State(state.clone()),
            Query(MessagesQuery {
                conversation_id: Some("main".into()),
                limit: Some(50),
                pinned: Some(true),
            }),
        )
        .await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, msg.id);

        let upd = update_ledger_entry(
            State(state.clone()),
            Path(msg.id),
            Json(UpdateLedgerRequest {
                kind: None,
                title: None,
                content: "updated note".into(),
                tags: None,
                refs: None,
                verdict: None,
                clear_verdict: false,
                meta: Some(HashMap::new()),
            }),
        )
        .await
        .into_response();
        assert_eq!(upd.status(), StatusCode::OK);
        let ubytes = axum::body::to_bytes(upd.into_body(), usize::MAX)
            .await
            .unwrap();
        let edited_msg: Message = serde_json::from_slice(&ubytes).unwrap();
        assert_eq!(
            edited_msg.meta.get("pinned_at").and_then(Value::as_i64),
            Some(pinned_at)
        );

        let unpin_resp = update_message_pin(
            State(state.clone()),
            Path(msg.id),
            Json(UpdateMessagePinRequest { pinned: false }),
        )
        .await
        .into_response();
        assert_eq!(unpin_resp.status(), StatusCode::OK);
        let unbytes = axum::body::to_bytes(unpin_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let unpinned_msg: Message = serde_json::from_slice(&unbytes).unwrap();
        assert!(!unpinned_msg.meta.contains_key("pinned_at"));

        let Json(listed_after) = list_messages_api(
            State(state),
            Query(MessagesQuery {
                conversation_id: Some("main".into()),
                limit: Some(50),
                pinned: Some(true),
            }),
        )
        .await;
        assert!(listed_after.is_empty());
    }

    #[tokio::test]
    async fn repo_status_and_push_origin_main_api_roundtrip() {
        let dir = ApiTestDir::new("repo-push-api");
        let state = optimizer_test_state(&dir.0, EntryPointsConfig::default());
        let repo = &state.project_root;
        let remote = dir.0.join("origin.git");
        let other = dir.0.join("other");

        let run_git = |cwd: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(args)
                .output()
                .expect("spawn git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };

        std::fs::create_dir_all(&remote).unwrap();
        run_git(&remote, &["init", "--bare", "-b", "main"]);
        run_git(repo, &["init", "-b", "main"]);
        run_git(repo, &["remote", "add", "origin", remote.to_str().unwrap()]);
        std::fs::write(repo.join("README.md"), "v1\n").unwrap();
        run_git(repo, &["add", "README.md"]);
        run_git(
            repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let st_resp = get_repo_status_api(State(state.clone()))
            .await
            .into_response();
        assert_eq!(st_resp.status(), StatusCode::OK);
        let st_bytes = axum::body::to_bytes(st_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let st: RepoStatusInfo = serde_json::from_slice(&st_bytes).unwrap();
        assert!(st.is_git && st.has_origin && st.has_main_branch);

        let mut rx = state.tx.subscribe();
        let push_resp = push_origin_main_api(State(state.clone()))
            .await
            .into_response();
        assert_eq!(push_resp.status(), StatusCode::OK);
        let p_bytes = axum::body::to_bytes(push_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let pushed: PushResult = serde_json::from_slice(&p_bytes).unwrap();
        assert_eq!(pushed.remote, "origin");
        assert_eq!(pushed.branch, "main");
        assert!(!pushed.up_to_date);

        let ev = rx.try_recv().expect("expected worktrees_updated broadcast");
        assert!(ev.contains("worktrees_updated"), "unexpected event: {ev}");

        let st_after_resp = get_repo_status_api(State(state.clone()))
            .await
            .into_response();
        assert_eq!(st_after_resp.status(), StatusCode::OK);
        let st_after_bytes = axum::body::to_bytes(st_after_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let st_after: RepoStatusInfo = serde_json::from_slice(&st_after_bytes).unwrap();
        assert_eq!(st_after.origin_main_ahead, Some(0));
        assert_eq!(st_after.origin_main_behind, Some(0));

        // Non-fast-forward push must return 409 CONFLICT.
        run_git(&dir.0, &["clone", remote.to_str().unwrap(), other.to_str().unwrap()]);
        std::fs::write(other.join("other.txt"), "remote\n").unwrap();
        run_git(&other, &["add", "other.txt"]);
        run_git(
            &other,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "remote diverge",
            ],
        );
        run_git(&other, &["push", "origin", "main"]);

        std::fs::write(repo.join("local.txt"), "local\n").unwrap();
        run_git(repo, &["add", "local.txt"]);
        run_git(
            repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "local diverge",
            ],
        );
        let conflict = push_origin_main_api(State(state))
            .await
            .into_response();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
    }
}
