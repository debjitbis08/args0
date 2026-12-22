pub(crate) mod context_lookup;
mod lsp_client;
use context_lookup::{context_lookup_allowed, context_lookup_tool_spec};
use crate::api::{broadcast_remote_kernel_status, remote_kernel_op, resolve_remote_node};
use crate::kernel::{record_cell_to_store, record_promote_to_store, KernelExecRequest};
use crate::runner::protocol::{RunnerKernelOp, RunnerKernelReply};
use crate::state::{AppState, HubServices};
use anyhow::{bail, Context, Result};
use args0_acp::client::{McpEnvVar, McpHttpHeader, McpServerSpec};
use args0_core::interaction::{
    delegation_proposal_from_object, extract_questions_from_json_value,
    format_question_response_summary, DelegationProvenance, QuestionResponse,
};
use args0_core::models::{GitPolicy, McpTransport, MessageKind, Role};
use args0_core::parser::parse_tokens;
use args0_store::artifacts::LinkMode;
use args0_store::db::SearchFilter;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{watch, Mutex as AsyncMutex, OnceCell};
use uuid::Uuid;

const MAX_LEDGER_GET_DIFF_CHARS: usize = 16_000;

#[derive(Clone)]
pub struct McpTurnContext {
    pub run_id: String,
    #[allow(dead_code)]
    pub invocation_id: i64,
    pub worktree_slug: String,
    pub worktree_path: PathBuf,
    pub target_node: String,
    pub provenance: DelegationProvenance,
    pub cancel_rx: watch::Receiver<bool>,
    /// Effective git policy of the turn's worktree (gates `git_commit`).
    pub git_policy: GitPolicy,
    /// Model binding serving this turn; follow-up messages (e.g. detached check results)
    /// are routed back to the same binding.
    pub binding_id: Option<String>,
    /// Conversation incarnation that owns this turn; propagated to follow-ups and jobs so
    /// deleted conversations cannot deliver notifications to recreated replacements.
    pub conversation_incarnation: Option<String>,
}

pub type RemoteMcpProxy = Arc<
    dyn Fn(String, Value) -> Pin<Box<dyn Future<Output = Value> + Send>> + Send + Sync,
>;

pub struct McpBridgeSession {
    #[allow(dead_code)]
    pub token: String,
    pub role: Role,
    pub conversation_id: String,
    pub kernel_enabled: bool,
    pub artifacts_enabled: bool,
    pub turn_ctx: Mutex<Option<McpTurnContext>>,
    pub remote_proxy: Mutex<Option<RemoteMcpProxy>>,
    pub pending_system_notices: Mutex<Vec<String>>,
}

enum McpBridgeMode {
    Hub(OnceLock<HubServices>),
    RemoteRunner,
}

pub struct McpBridgeHub {
    mode: McpBridgeMode,
    endpoint_addr: OnceCell<SocketAddr>,
    sessions: Arc<RwLock<HashMap<String, Arc<McpBridgeSession>>>>,
}

impl McpBridgeHub {
    pub fn new_hub() -> Arc<Self> {
        Arc::new(Self {
            mode: McpBridgeMode::Hub(OnceLock::new()),
            endpoint_addr: OnceCell::new(),
            sessions: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    pub fn new_remote_runner() -> Arc<Self> {
        Arc::new(Self {
            mode: McpBridgeMode::RemoteRunner,
            endpoint_addr: OnceCell::new(),
            sessions: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    pub fn attach_hub_services(&self, services: HubServices) {
        if let McpBridgeMode::Hub(cell) = &self.mode {
            let _ = cell.set(services);
        }
    }

    pub async fn ensure_started(self: &Arc<Self>) -> Result<SocketAddr> {
        let hub = Arc::clone(self);
        let addr = self
            .endpoint_addr
            .get_or_try_init(|| async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .context("failed binding loopback MCP bridge listener")?;
                let local_addr = listener.local_addr()?;
                let app = Router::new()
                    .route("/mcp", post(handle_mcp_http))
                    .with_state(Arc::clone(&hub));
                tokio::spawn(async move {
                    if let Err(err) = axum::serve(listener, app).await {
                        tracing::warn!(error = %err, "MCP bridge HTTP server exited");
                    }
                });
                Ok::<SocketAddr, anyhow::Error>(local_addr)
            })
            .await?;
        Ok(*addr)
    }

    pub fn register_session(
        &self,
        role: Role,
        conversation_id: String,
        kernel_enabled: bool,
        artifacts_enabled: bool,
    ) -> String {
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let session = Arc::new(McpBridgeSession {
            token: token.clone(),
            role,
            conversation_id,
            kernel_enabled,
            artifacts_enabled,
            turn_ctx: Mutex::new(None),
            remote_proxy: Mutex::new(None),
            pending_system_notices: Mutex::new(Vec::new()),
        });
        self.sessions.write().unwrap().insert(token.clone(), session);
        token
    }

    pub fn update_turn_context(&self, token: &str, ctx: McpTurnContext) {
        if let Some(sess) = self.sessions.read().unwrap().get(token).cloned() {
            *sess.turn_ctx.lock().unwrap() = Some(ctx);
            sess.pending_system_notices.lock().unwrap().clear();
        }
    }

    pub fn attach_remote_proxy(&self, token: &str, proxy: RemoteMcpProxy) {
        if let Some(sess) = self.sessions.read().unwrap().get(token).cloned() {
            *sess.remote_proxy.lock().unwrap() = Some(proxy);
        }
    }

    pub fn clear_turn_context(&self, token: &str) {
        if let Some(sess) = self.sessions.read().unwrap().get(token).cloned() {
            *sess.turn_ctx.lock().unwrap() = None;
            *sess.remote_proxy.lock().unwrap() = None;
            sess.pending_system_notices.lock().unwrap().clear();
        }
    }

    pub fn push_system_notice(&self, token: &str, notice: String) {
        if let Some(sess) = self.sessions.read().unwrap().get(token).cloned() {
            sess.pending_system_notices.lock().unwrap().push(notice);
        }
    }

    /// Queue a notice for every session with a turn in progress; it rides on that turn's next
    /// args0 tool result. Remote-runner turns proxy tools elsewhere and see changes next turn.
    pub fn push_system_notice_to_active(&self, notice: &str) -> usize {
        let sessions: Vec<_> = self.sessions.read().unwrap().values().cloned().collect();
        let mut delivered = 0;
        for sess in sessions {
            if sess.turn_ctx.lock().unwrap().is_some() {
                sess.pending_system_notices.lock().unwrap().push(notice.to_string());
                delivered += 1;
            }
        }
        delivered
    }

    #[cfg(test)]
    pub fn drain_system_notices(&self, token: &str) -> Vec<String> {
        if let Some(sess) = self.sessions.read().unwrap().get(token).cloned() {
            let mut guard = sess.pending_system_notices.lock().unwrap();
            std::mem::take(&mut *guard)
        } else {
            Vec::new()
        }
    }

    pub fn unregister_session(&self, token: &str) {
        self.sessions.write().unwrap().remove(token);
    }

    pub async fn build_mcp_server_spec(
        self: &Arc<Self>,
        token: &str,
        transport: McpTransport,
        agent_supports_http: bool,
    ) -> Result<McpServerSpec> {
        let addr = self.ensure_started().await?;
        let endpoint = format!("http://{addr}/mcp");
        if transport == McpTransport::Http && agent_supports_http {
            return Ok(McpServerSpec::http(
                ARGS0_MCP_SERVER_NAME,
                endpoint,
                vec![McpHttpHeader {
                    name: "Authorization".into(),
                    value: format!("Bearer {token}"),
                }],
            ));
        }

        let bin = std::env::var("ARGS0_BRIDGE_BIN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::current_exe().unwrap_or_else(|_| PathBuf::from("args0"))
            });

        Ok(McpServerSpec::stdio(
            ARGS0_MCP_SERVER_NAME,
            bin.to_string_lossy().into_owned(),
            vec!["mcp-bridge".into(), "--endpoint".into(), endpoint],
            vec![McpEnvVar {
                name: "ARGS0_MCP_TOKEN".into(),
                value: token.to_string(),
            }],
        ))
    }

    fn upgrade_hub_state(&self) -> Option<AppState> {
        match &self.mode {
            McpBridgeMode::Hub(cell) => cell.get().and_then(HubServices::upgrade_app_state),
            McpBridgeMode::RemoteRunner => None,
        }
    }
}

async fn handle_mcp_http(
    State(hub): State<Arc<McpBridgeHub>>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> impl IntoResponse {
    let auth_header = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let token = auth_header
        .strip_prefix("Bearer ")
        .or_else(|| auth_header.strip_prefix("bearer "))
        .map(str::trim)
        .unwrap_or("");

    let session = {
        let map = hub.sessions.read().unwrap();
        map.get(token).cloned()
    };
    let Some(session) = session else {
        return (StatusCode::UNAUTHORIZED, "invalid or expired MCP bridge token").into_response();
    };

    let req_id = req.get("id").cloned().filter(|v| !v.is_null());
    let Some(method) = req.get("method").and_then(Value::as_str) else {
        let err = jsonrpc_error(req_id, -32600, "Invalid JSON-RPC request: missing method");
        return (StatusCode::OK, Json(err)).into_response();
    };
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    // JSON-RPC notifications have no id and require no response payload.
    if req_id.is_none() || method.starts_with("notifications/") {
        return StatusCode::NO_CONTENT.into_response();
    }

    let response = match method {
        "initialize" => jsonrpc_ok(
            req_id,
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "args0-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "ping" => jsonrpc_ok(req_id, json!({})),
        "resources/list" => jsonrpc_ok(req_id, json!({ "resources": [] })),
        "prompts/list" => jsonrpc_ok(req_id, json!({ "prompts": [] })),
        "tools/list" => {
            let mut tools = list_tools_for_role(
                &session.role,
                session.kernel_enabled,
                session.artifacts_enabled,
            );
            if let Some(st) = hub.upgrade_hub_state() {
                let cfg = st.config_snapshot();
                append_hub_tools(&mut tools, &cfg, &session.role);
            }
            jsonrpc_ok(req_id, json!({ "tools": tools }))
        }
        "tools/call" => {
            let tool_name = params
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if tool_name.is_empty() {
                jsonrpc_error(req_id, -32602, "tools/call missing tool `name`")
            } else {
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                // Queued user messages delivered with this result (hub-local turns only;
                // remote turns fold them in on the hub side of the proxy).
                let mut mid_turn_notice: Option<String> = None;
                let mut delivery: Option<crate::dispatch::MidTurnDelivery> = None;
                // The tool's own result, sent instead if the delivery is no longer live
                // when the response goes out.
                let mut plain_result: Option<std::result::Result<Value, String>> = None;
                let call_result = match &hub.mode {
                    McpBridgeMode::RemoteRunner => {
                        if !is_tool_allowed_for_role(
                            &session.role,
                            session.kernel_enabled,
                            session.artifacts_enabled,
                            tool_name,
                        ) {
                            Err(format!(
                                "Tool `{tool_name}` is not enabled for role @{}",
                                session.role.name
                            ))
                        } else {
                            let proxy = session.remote_proxy.lock().unwrap().clone();
                            match proxy {
                                Some(p) => {
                                    let val = p(tool_name.to_string(), args).await;
                                    if let Some(err) = val.get("error").and_then(Value::as_str) {
                                        Err(err.to_string())
                                    } else if let Some(ok_val) = val.get("ok") {
                                        Ok(ok_val.clone())
                                    } else {
                                        Ok(val)
                                    }
                                }
                                None => Err("No active turn proxy attached on remote runner".into()),
                            }
                        }
                    }
                    McpBridgeMode::Hub(_) => {
                        let Some(app_state) = hub.upgrade_hub_state() else {
                            return (
                                StatusCode::SERVICE_UNAVAILABLE,
                                "MCP hub services unavailable",
                            )
                                .into_response();
                        };
                        let turn_opt = session.turn_ctx.lock().unwrap().clone();
                        match turn_opt {
                            Some(turn) => {
                                let res = execute_hub_tool(
                                    &app_state,
                                    &session.role,
                                    &session.conversation_id,
                                    session.kernel_enabled,
                                    session.artifacts_enabled,
                                    &turn,
                                    tool_name,
                                    args,
                                )
                                .await;
                                delivery = crate::dispatch::claim_mid_turn_messages(
                                    &app_state,
                                    &session.conversation_id,
                                    &session.role,
                                    &turn.run_id,
                                    tool_name,
                                );
                                match &delivery {
                                    Some(d) if crate::dispatch::is_inbox_tool(tool_name) => {
                                        plain_result = Some(res);
                                        Ok(d.inbox_value())
                                    }
                                    Some(d) => {
                                        mid_turn_notice = Some(d.notice());
                                        plain_result = Some(res.clone());
                                        res
                                    }
                                    None => res,
                                }
                            }
                            None => Err("No active turn context bound to MCP session".into()),
                        }
                    }
                };

                let sys_notices = {
                    let mut guard = session.pending_system_notices.lock().unwrap();
                    std::mem::take(&mut *guard)
                };
                if !sys_notices.is_empty() {
                    let joined = sys_notices.join("\n\n");
                    mid_turn_notice = Some(match mid_turn_notice {
                        Some(existing) => format!("{existing}\n\n{joined}"),
                        None => joined,
                    });
                }

                let reply = jsonrpc_ok(req_id.clone(), tool_call_payload(tool_name, call_result, mid_turn_notice));
                if let (Some(d), Some(plain)) = (delivery, plain_result) {
                    let fallback = jsonrpc_ok(req_id, tool_call_payload(tool_name, plain, None));
                    return delivery_ack_response(&reply, &fallback, d);
                }
                reply
            }
        }
        other => jsonrpc_error(req_id, -32601, &format!("Method `{other}` not found")),
    };

    (StatusCode::OK, Json(response)).into_response()
}

/// MCP `tools/call` result: the tool's text, plus an optional mid-turn user message block.
fn tool_call_payload(tool_name: &str, result: std::result::Result<Value, String>, notice: Option<String>) -> Value {
    let mut payload = match result {
        Ok(val) => json!({
            "content": [{
                "type": "text",
                "text": if tool_name == "context_lookup" {
                    val.to_string()
                } else {
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                }
            }],
            "isError": false
        }),
        Err(err_msg) => json!({
            "content": [{ "type": "text", "text": err_msg }],
            "isError": true
        }),
    };
    if let Some(notice) = notice {
        if let Some(content) = payload.get_mut("content").and_then(Value::as_array_mut) {
            content.push(json!({ "type": "text", "text": notice }));
        }
    }
    payload
}

/// JSON response carrying a mid-turn delivery, with explicit delivery semantics:
///
/// - When the HTTP stack asks for the body, the claim is checked. If it is no longer live
///   (its run ended, or the thread was deleted, and the messages were requeued or
///   discarded), `fallback`, the plain tool result, is sent instead, so a requeued message
///   is never also handed to the old turn.
/// - The claim is confirmed (and the delivery recorded) only when the HTTP stack has taken
///   the complete body and polls for its end.
/// - If the body is dropped before that (client gone, request dropped, write failed), the
///   messages go back to the queue in their original order.
///
/// What isn't observable through the body API: a socket error *after* the HTTP stack has
/// accepted the whole body. That case counts as delivered.
pub(crate) fn delivery_ack_response(
    reply: &Value,
    fallback: &Value,
    delivery: crate::dispatch::MidTurnDelivery,
) -> Response {
    let body = DeliveryAckBody {
        with_delivery: Some(bytes::Bytes::from(reply.to_string())),
        fallback: Some(bytes::Bytes::from(fallback.to_string())),
        delivery: Some(delivery),
        sent: false,
    };
    let mut resp = Response::new(axum::body::Body::new(body));
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    resp
}

struct DeliveryAckBody {
    with_delivery: Option<bytes::Bytes>,
    fallback: Option<bytes::Bytes>,
    delivery: Option<crate::dispatch::MidTurnDelivery>,
    sent: bool,
}

impl http_body::Body for DeliveryAckBody {
    type Data = bytes::Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<std::result::Result<http_body::Frame<Self::Data>, Self::Error>>> {
        if !self.sent {
            self.sent = true;
            let live = self.delivery.as_ref().is_some_and(|d| d.begin_transmit());
            let data = if live {
                self.with_delivery.take()
            } else {
                // Invalidated before sending: never transmit the requeued/cleared messages.
                self.delivery = None;
                self.fallback.take()
            };
            self.with_delivery = None;
            self.fallback = None;
            return std::task::Poll::Ready(data.map(|d| Ok(http_body::Frame::data(d))));
        }
        // The whole body was taken: delivery is final.
        if let Some(delivery) = self.delivery.take() {
            delivery.confirm();
        }
        std::task::Poll::Ready(None)
    }

    fn is_end_stream(&self) -> bool {
        // Not ended until the final poll, so the confirmation step always runs.
        self.sent && self.delivery.is_none()
    }
}

fn jsonrpc_ok(id: Option<Value>, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(Value::Null),
        "result": result
    })
}

fn jsonrpc_error(id: Option<Value>, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(Value::Null),
        "error": {
            "code": code,
            "message": message
        }
    })
}

pub(crate) fn append_hub_tools(
    tools: &mut Vec<Value>,
    cfg: &args0_core::config::ProjectConfig,
    role: &Role,
) {
    if context_lookup_allowed(cfg, role) {
        tools.push(context_lookup_tool_spec());
    }
    if !cfg.checks.is_empty() {
        tools.extend(check_tool_specs());
    }
    if !cfg.services.is_empty() {
        tools.extend(service_tool_specs());
    }
}

pub fn is_tool_allowed_for_role(
    role: &Role,
    kernel_enabled: bool,
    artifacts_enabled: bool,
    tool_name: &str,
) -> bool {
    match tool_name {
        "kernel_status"
        | "kernel_start"
        | "kernel_fork"
        | "kernel_exec"
        | "kernel_inspect"
        | "kernel_promote"
        | "kernel_close_fork" => role.kernel_access && kernel_enabled,
        "ledger_search" | "ledger_get" => role.can_search_records,
        "ledger_record" => role.can_record,
        "artifact_list" | "artifact_verify" | "artifact_link" => artifacts_enabled,
        "ask_user" => true,
        "check_user_messages" => true,
        // Availability additionally depends on hub `[[checks]]` config (see `hub_has_checks`).
        "context_lookup" | "check_list" | "check_run" => true,
        // Availability additionally depends on hub `[[services]]` config.
        "service_status" | "service_logs" => true,
        // Hub-executed ad-hoc commands; every `job_run` call is permission-gated.
        "job_run" | "job_status" | "job_logs" | "job_cancel" => may_run_jobs(role),
        "delegate_to_role" => role.can_delegate,
        "request_escalation" => role.role_class != args0_core::models::RoleClass::Reviewer,
        "git_commit" => role.may_git_commit(),
        _ => false,
    }
}

pub fn list_tools_for_role(
    role: &Role,
    kernel_enabled: bool,
    artifacts_enabled: bool,
) -> Vec<Value> {
    let mut tools = Vec::new();

    if role.kernel_access && kernel_enabled {
        tools.push(json!({
            "name": "kernel_status",
            "description": "Inspect Python COW kernel status, active bindings, and live forks.",
            "inputSchema": { "type": "object", "properties": {} }
        }));
        tools.push(json!({
            "name": "kernel_start",
            "description": "Start or reconfigure the Python COW kernel (pass worktree='current' to run inside this turn's worktree).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "worktree": { "type": "string", "description": "Optional worktree slug, 'current', or 'repo'" },
                    "python_bin": { "type": "string", "description": "Optional Python executable override" }
                }
            }
        }));
        tools.push(json!({
            "name": "kernel_fork",
            "description": "Create an isolated copy-on-write os.fork() child Python kernel.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "label": { "type": "string", "description": "Optional descriptive label for the fork" }
                }
            }
        }));
        tools.push(json!({
            "name": "kernel_exec",
            "description": "Execute Python code on main or an isolated COW fork.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "code": { "type": "string" },
                    "fork_id": { "type": "string" },
                    "timeout_secs": { "type": "integer" },
                    "record_message": { "type": "boolean" }
                },
                "required": ["code"]
            }
        }));
        tools.push(json!({
            "name": "kernel_inspect",
            "description": "Inspect a Python variable/binding in main or a fork.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "fork_id": { "type": "string" }
                },
                "required": ["name"]
            }
        }));
        tools.push(json!({
            "name": "kernel_promote",
            "description": "Promote picklable bindings from an isolated COW fork back to main.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "fork_id": { "type": "string" },
                    "names": { "type": "array", "items": { "type": "string" } },
                    "record_message": { "type": "boolean" }
                },
                "required": ["fork_id", "names"]
            }
        }));
        tools.push(json!({
            "name": "kernel_close_fork",
            "description": "Terminate and close a COW Python kernel fork.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "fork_id": { "type": "string" }
                },
                "required": ["fork_id"]
            }
        }));
    }

    if role.can_search_records {
        tools.push(json!({
            "name": "ledger_search",
            "description": "Full-text FTS5 and filtered search across research records, citations, knowledge, verdicts, and diffs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "kind": { "type": "string", "description": "Comma-separated kinds (record,citation,knowledge,result,cell,artifact)" },
                    "role": { "type": "string" },
                    "verdict": { "type": "string" },
                    "tag": { "type": "string" },
                    "has_diff": { "type": "boolean" },
                    "limit": { "type": "integer" }
                }
            }
        }));
        tools.push(json!({
            "name": "ledger_get",
            "description": "Fetch full details (and optionally bounded unified diff) for a specific #ID message.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "integer" },
                    "include_diff": { "type": "boolean" },
                    "max_diff_chars": { "type": "integer" }
                },
                "required": ["id"]
            }
        }));
    }

    if role.can_record {
        tools.push(json!({
            "name": "ledger_record",
            "description": "Persist a durable research record, citation, or knowledge entry into the Research Ledger.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["record", "citation", "knowledge"] },
                    "title": { "type": "string" },
                    "content": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "refs": { "type": "array", "items": { "type": "integer" } }
                },
                "required": ["kind", "content"]
            }
        }));
    }

    if artifacts_enabled {
        tools.push(json!({
            "name": "artifact_list",
            "description": "List sealed Tier-2 experiment artifacts and their SHA-256 roots in the CAS.",
            "inputSchema": { "type": "object", "properties": {} }
        }));
        tools.push(json!({
            "name": "artifact_verify",
            "description": "Cryptographically verify a sealed artifact in CAS or against a directory inside the current worktree.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name_or_root": { "type": "string" },
                    "dir": { "type": "string", "description": "Optional worktree-relative directory to verify against manifest" },
                    "strict": { "type": "boolean" }
                },
                "required": ["name_or_root"]
            }
        }));
        tools.push(json!({
            "name": "artifact_link",
            "description": "Link a sealed CAS artifact read-only (zero-copy symlink/hardlink) into a relative destination path inside your worktree.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name_or_root": { "type": "string" },
                    "dest": { "type": "string", "description": "Worktree-relative target path (must not already exist)" },
                    "mode": { "type": "string", "enum": ["symlink", "hardlink"] }
                },
                "required": ["name_or_root", "dest"]
            }
        }));
    }
    if role.may_git_commit() {
        tools.push(git_commit_tool_spec());
    }
    if may_run_jobs(role) {
        tools.extend(job_tool_specs());
    }
    tools.push(json!({
        "name": "check_user_messages",
        "description": "Pick up messages the user sent while you are working (they are also attached to other args0 tool results automatically). Call it between major steps of a long task; returns an empty list when there is nothing new.",
        "inputSchema": { "type": "object", "properties": {} }
    }));
    tools.push(json!({
        "name": "ask_user",
        "description": "Ask the human user an interactive blocking question with clickable options and optional custom text.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "question": { "type": "string" },
                "context": { "type": "string" },
                "options": {
                    "type": "array",
                    "items": {
                        "oneOf": [
                            { "type": "string" },
                            {
                                "type": "object",
                                "properties": {
                                    "id": { "type": "string" },
                                    "label": { "type": "string" },
                                    "description": { "type": "string" },
                                    "recommended": { "type": "boolean" }
                                },
                                "required": ["label"]
                            }
                        ]
                    }
                },
                "multi_select": { "type": "boolean" },
                "allow_other": { "type": "boolean" },
                "other_placeholder": { "type": "string" }
            },
            "required": ["question"]
        }
    }));

    if role.can_delegate {
        tools.push(json!({
            "name": "delegate_to_role",
            "description": "Delegate a scoped sub-task with explicit #ID references to another @Role (e.g. @Runner or cold @Referee). Queues the child run and returns immediately (status \"queued\") unless await_result is true; awaiting long runs can exceed the MCP tool-call timeout. A queued (or no-longer-awaited) result is delivered back to you automatically as an `[args0 delegation result]` message when the child finishes, so end your turn instead of polling.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_role": { "type": "string" },
                    "instruction": { "type": "string" },
                    "refs": { "type": "array", "items": { "type": "integer" } },
                    "mode": { "type": "string", "enum": ["fresh", "continue"] },
                    "runner_node": { "type": "string" },
                    "tier": { "type": "string", "enum": ["light", "standard", "heavy"] },
                    "binding_id": { "type": "string", "description": "Optional explicit model binding ID within target_role" },
                    "await_result": { "type": "boolean", "description": "Block until the child run finishes and return its result (default false)." },
                    "reason": { "type": "string" },
                    "write_paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional repo-relative glob paths this delegated slice is authorized to modify concurrently in a shared thread worktree (e.g. ['crates/args0-core/**', 'web/src/**']). Sibling slices with disjoint write_paths run in parallel."
                    },
                    "read_only": {
                        "type": "boolean",
                        "description": "Run in read-only mode without modifying worktree files (runs concurrently alongside active writers)."
                    }
                },
                "required": ["target_role", "instruction"]
            }
        }));
    }

    if role.role_class != args0_core::models::RoleClass::Reviewer {
        tools.push(json!({
            "name": "request_escalation",
            "description": "Bail out cleanly and request escalation to a higher model tier (standard or heavy) when the spec contradicts code, context is missing, or invariants are too complex.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "reason": { "type": "string" },
                    "category": {
                        "type": "string",
                        "enum": ["spec_contradiction", "missing_context", "complex_invariant", "blocked"]
                    },
                    "suggested_tier": {
                        "type": "string",
                        "enum": ["standard", "heavy"]
                    },
                    "revert_worktree": {
                        "type": "boolean",
                        "description": "Whether to revert the worktree to the pre-slice checkpoint on escalation (default true)."
                    }
                },
                "required": ["reason", "category", "suggested_tier"]
            }
        }));
    }

    tools
}

/// Name the hub's MCP server is registered under with every agent CLI.
pub const ARGS0_MCP_SERVER_NAME: &str = "args0";

/// args0 MCP tools whose CLI-side permission prompt is redundant: each is either harmless
/// or already enforced by args0's own policy (delegation policy, git policy, role flags,
/// `job_run`'s own approval). `kernel_exec` / `kernel_start` are deliberately absent: they
/// run arbitrary code or binaries with no other args0 gate, so they keep prompting.
const SELF_GATED_ARGS0_TOOLS: &[&str] = &[
    "kernel_status",
    "kernel_fork",
    "kernel_inspect",
    "kernel_promote",
    "kernel_close_fork",
    "ledger_search",
    "ledger_get",
    "ledger_record",
    "artifact_list",
    "artifact_verify",
    "artifact_link",
    "check_user_messages",
    "ask_user",
    "delegate_to_role",
    "request_escalation",
    "context_lookup",
    "check_list",
    "check_run",
    "service_status",
    "service_logs",
    "git_commit",
    "job_run",
    "job_status",
    "job_logs",
    "job_cancel",
];

/// Extracts `(server, tool)` from an ACP permission request's `toolCall`, across agent CLIs:
/// - codex: `rawInput {server, tool}` (or a guardian `rawInput.action {server, toolName}`)
/// - agy: `rawInput {ServerName, ToolName}`
/// - claude-code: title `"<server>: <tool>"` with a non-shell/non-edit kind. The title is
///   only trusted for such kinds, because shell calls are titled with their command text.
pub(crate) fn mcp_tool_identity(tool_call: &Value) -> Option<(String, String)> {
    let raw = tool_call.get("rawInput").or_else(|| tool_call.get("raw_input"));
    let str_at = |v: Option<&Value>, k: &str| {
        v.and_then(|v| v.get(k)).and_then(Value::as_str).map(ToString::to_string)
    };
    if let (Some(server), Some(tool)) = (str_at(raw, "server"), str_at(raw, "tool")) {
        return Some((server, tool));
    }
    if let (Some(server), Some(tool)) = (str_at(raw, "ServerName"), str_at(raw, "ToolName")) {
        return Some((server, tool));
    }
    let action = raw.and_then(|r| r.get("action"));
    if let (Some(server), Some(tool)) = (str_at(action, "server"), str_at(action, "toolName")) {
        return Some((server, tool));
    }
    let kind = tool_call.get("kind").and_then(Value::as_str).unwrap_or("other");
    if matches!(kind, "execute" | "edit" | "delete" | "move") {
        return None;
    }
    let title = tool_call.get("title").and_then(Value::as_str)?;
    let (server, tool) = title.split_once(": ")?;
    let tool = tool.trim();
    if tool.is_empty() || tool.contains(char::is_whitespace) {
        return None;
    }
    Some((server.trim().to_string(), tool.to_string()))
}

/// True when an agent CLI asks permission to call one of args0's own self-gated MCP tools.
pub fn is_self_gated_args0_tool_call(tool_call: &Value) -> bool {
    mcp_tool_identity(tool_call).is_some_and(|(server, tool)| {
        server == ARGS0_MCP_SERVER_NAME && SELF_GATED_ARGS0_TOOLS.contains(&tool.as_str())
    })
}

/// Reviewers stay read-only; every other role may start ad-hoc jobs (subject to approval).
fn may_run_jobs(role: &Role) -> bool {
    role.role_class != args0_core::models::RoleClass::Reviewer
}

/// Default and maximum bytes of output returned by `job_logs`.
const JOB_LOGS_DEFAULT_BYTES: usize = 4_000;
const JOB_LOGS_MAX_BYTES: usize = 16_000;

/// MCP tool definitions for ad-hoc long-running jobs executed by args0 (`job_*`).
pub fn job_tool_specs() -> Vec<Value> {
    vec![
        json!({
            "name": "job_run",
            "description": "Start a long-running shell command (training, data jobs, long builds/tests, anything likely to take more than a few minutes) in this turn's worktree, executed by args0 in the background. Requires user approval, which is asked in the background (status `awaiting_approval`) so it never blocks your turn. Returns a job id immediately; the result arrives later as an `[args0 job result]` follow-up message, so END YOUR TURN after starting jobs instead of polling. Prefer this over running long commands in your own shell, which keeps the model session idle and forces an expensive uncached resume.",
            "inputSchema": {
                "type": "object",
                "required": ["cmd"],
                "properties": {
                    "cmd": { "type": "string", "description": "Shell command (run with `sh -c`)" },
                    "name": { "type": "string", "description": "Short label (letters, digits, '-', '_', '.')" },
                    "cwd": { "type": "string", "description": "Worktree-relative working directory (default: worktree root)" },
                    "env": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Extra environment variables" },
                    "timeout_secs": { "type": "integer", "minimum": 1, "description": "Kill the job after this many seconds (default 21600, max 86400)" }
                }
            }
        }),
        json!({
            "name": "job_status",
            "description": "Status of an args0 job (pass `id`), or list this worktree's running jobs (omit `id`). Includes a bounded output tail.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "string" } }
            }
        }),
        json!({
            "name": "job_logs",
            "description": "Tail of an args0 job's combined stdout/stderr (live while running). Once finished, output too big to inline is kept whole on disk and reported as `full_log` (a file path you can read/grep directly).",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": {
                    "id": { "type": "string" },
                    "tail_bytes": { "type": "integer", "minimum": 1, "description": "Bytes from the end (default 4000, max 16000)" }
                }
            }
        }),
        json!({
            "name": "job_cancel",
            "description": "Cancel a running args0 job (kills its process group).",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": { "id": { "type": "string" } }
            }
        }),
    ]
}

/// Everything needed to start an approved `job_run` job and report its result.
struct JobLaunch {
    job_id: String,
    source_run_id: String,
    conversation_id: String,
    conversation_incarnation: Option<String>,
    scratch: Option<(String, u64)>,
    role: String,
    binding_id: Option<String>,
    worktree: String,
    worktree_path: PathBuf,
    cancel_rx: watch::Receiver<bool>,
    distill: bool,
    spec: args0_core::checks::CheckSpec,
}

/// Starts an approved job and arranges its result follow-up (the persisted restart
/// target was written by the caller). An explicit stop of the originating turn, while it
/// is still running, also stops the job.
fn launch_job(
    state: &AppState,
    l: JobLaunch,
) -> std::result::Result<args0_core::checks::CheckRun, String> {
    let run = crate::checks::enqueue_job(
        state,
        &l.worktree,
        l.worktree_path.clone(),
        l.spec,
        &format!("@{}", l.role),
        Some(l.job_id),
        Some(l.source_run_id),
    )
    .map_err(|e| e.to_string())?;
    crate::checks::cancel_owned_on_turn_cancel(state, vec![run.id.clone()], l.cancel_rx.clone());
    crate::checks::watch_for_followup(
        state,
        crate::checks::FollowupTarget {
            conversation_id: l.conversation_id,
            conversation_incarnation: l.conversation_incarnation,
            role: l.role,
            binding_id: l.binding_id,
            worktree_path: l.worktree_path,
            cancel_rx: l.cancel_rx,
            distill_failures: l.distill,
        },
        vec![run.id.clone()],
    );
    Ok(run)
}

/// Returns the job run `id` if it is an ad-hoc job in `worktree`.
fn lookup_job(
    state: &AppState,
    worktree: &str,
    id: &str,
) -> std::result::Result<args0_core::checks::CheckRun, String> {
    crate::checks::get_run(state, id)
        .filter(|r| r.worktree == worktree && args0_core::checks::is_job_run_name(&r.name))
        .ok_or_else(|| format!("no job `{id}` in this worktree"))
}

/// Last `max_bytes` of `s`, cut on a char boundary.
fn tail_str(s: &str, max_bytes: usize) -> (&str, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut start = s.len() - max_bytes;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    (&s[start..], true)
}

/// MCP tool definitions for deterministic `[[checks]]` (listed only when checks are configured).
pub fn check_tool_specs() -> Vec<Value> {
    vec![
        json!({
            "name": "check_list",
            "description": "List the project's configured deterministic verification checks ([[checks]]) with their latest status for this turn's worktree, including whether each result is fresh for the current tree or stale.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "check_run",
            "description": "Run configured verification checks (e.g. tests/builds/data jobs) in this turn's worktree and return pass/fail, exit codes, and a bounded output tail. Runs sequentially; omit `names` to run all checks. Prefer this over running long tests/builds/data jobs in your shell. Long runs detach: if the result has `detached: true`, the checks keep running and their results arrive as a follow-up message, so end your turn instead of polling.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "names": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Check names from check_list (default: all)"
                    },
                    "wait": {
                        "type": "boolean",
                        "description": "Wait for results (default true). When false, returns queued run ids immediately and the results arrive later as a follow-up message."
                    },
                    "max_wait_secs": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Seconds to wait before detaching (capped by the project's check_detach_after_secs)."
                    }
                }
            }
        }),
    ]
}

/// MCP tool definitions for `[[services]]` (listed only when services are configured).
/// Read-only: agents can inspect services in their worktree but never start/stop them.
pub fn service_tool_specs() -> Vec<Value> {
    vec![
        json!({
            "name": "service_status",
            "description": "List the project's configured app preview services ([[services]]) and their status (starting/ready/failed/stopped) in this turn's worktree.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "service_logs",
            "description": "Return a bounded tail of a running or recently stopped service's combined stdout/stderr (ANSI-stripped) in this turn's worktree.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Service name from service_status" },
                    "lines": {
                        "type": "integer",
                        "description": "Number of trailing lines (default 100, max 400)"
                    }
                },
                "required": ["name"]
            }
        }),
    ]
}

/// Default / maximum log lines returned to agents, plus a byte cap on the joined tail.
const SERVICE_LOG_DEFAULT_LINES: usize = 100;
const SERVICE_LOG_MAX_LINES: usize = 400;
const SERVICE_LOG_MAX_BYTES: usize = 8_000;

fn compact_service_instance(v: &args0_core::services::ServiceInstanceView) -> Value {
    json!({
        "status": v.status,
        "local_port": v.local_port,
        "preview_url": v.preview_url,
        "health": v.health,
        "started_at": v.started_at,
        "ready_at": v.ready_at,
        "stopped_at": v.stopped_at,
        "exit_code": v.exit_code,
        "error": v.error,
    })
}

const CHECK_TAIL_FAILED_BYTES: usize = 6_000;
const CHECK_TAIL_PASSED_BYTES: usize = 1_200;

pub(crate) fn compact_check_run(run: &args0_core::checks::CheckRun, distill_failures: bool) -> Value {
    let tail_budget = if run.status == args0_core::checks::CheckStatus::Passed {
        CHECK_TAIL_PASSED_BYTES
    } else {
        CHECK_TAIL_FAILED_BYTES
    };
    let mut val = json!({
        "run_id": run.id,
        "name": run.name,
        "status": run.status,
        "exit_code": run.exit_code,
        "duration_ms": run.duration_ms,
        "tree_sha": run.tree_sha,
    });
    if let Some(m) = val.as_object_mut() {
        if let Some(err) = &run.error {
            m.insert("error".into(), Value::String(err.clone()));
        }
        if !run.output.is_empty() {
            let excerpt = if distill_failures
                && run.status != args0_core::checks::CheckStatus::Passed
            {
                args0_core::checks::distill_check_output(&run.output, tail_budget)
            } else {
                args0_core::checks::tail_text(&run.output, tail_budget)
            };
            m.insert("output_tail".into(), Value::String(excerpt));
        }
    }
    val
}

/// `compact_check_run` plus the path of the run's full log when its output was too big to
/// inline (finished runs only).
pub(crate) fn compact_check_run_with_log(
    state: &AppState,
    run: &args0_core::checks::CheckRun,
    distill_failures: bool,
) -> Value {
    let mut val = compact_check_run(run, distill_failures);
    if run.status.is_terminal() {
        if let (Some(m), Some(path)) = (val.as_object_mut(), crate::checks::full_log_path(state, run)) {
            m.insert("full_log".into(), Value::String(path.display().to_string()));
        }
    }
    val
}

fn compact_checks_view(view: &crate::checks::WorktreeChecksView) -> Value {
    let checks: Vec<Value> = view
        .checks
        .iter()
        .map(|c| {
            json!({
                "name": c.spec.name,
                "cmd": c.spec.cmd,
                "description": c.spec.description,
                "required": c.spec.required,
                "state": c.state,
                "last_status": c.latest.as_ref().map(|r| r.status),
                "last_exit_code": c.latest.as_ref().and_then(|r| r.exit_code),
                "last_duration_ms": c.latest.as_ref().and_then(|r| r.duration_ms),
            })
        })
        .collect();
    json!({
        "worktree": view.worktree,
        "tree_sha": view.tree_sha,
        "checks": checks,
        "summary": view.summary,
    })
}

fn git_commit_tool_spec() -> Value {
    json!({
        "name": "git_commit",
        "description": "Commit this turn's worktree changes on the worktree branch (`args0/<slug>` when detached). Only paths permitted by the project's allowed/ignore path policy are staged. Never commits to the target branch (e.g. `main`) and never pushes.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "message": { "type": "string", "description": "Commit message (required, non-empty)." },
                "paths": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional relative file paths to stage and commit. Omit or leave empty to commit all allowed modified/untracked files."
                }
            },
            "required": ["message"]
        }
    })
}

/// Guarded agent commit for the MCP `git_commit` tool (see [`git_commit_tool_spec`]).
pub(crate) async fn execute_git_commit(
    state: &AppState,
    turn: &McpTurnContext,
    args: &Value,
) -> std::result::Result<Value, String> {
    if turn.git_policy == GitPolicy::Scratch {
        return Err(
            "git_commit refused: this turn runs in an ephemeral scratch worktree; commits are not allowed"
                .into(),
        );
    }
    if turn.target_node != "local" {
        return Err(format!(
            "git_commit is only supported on local hub worktrees (this turn runs on node `{}`)",
            turn.target_node
        ));
    }
    let message = args
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if message.is_empty() {
        return Err("git_commit requires a non-empty `message`".into());
    }
    let paths: Vec<String> = match args.get("paths") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(|p| p.trim().to_string())
                    .ok_or_else(|| "`paths` must be an array of strings".to_string())
            })
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect(),
        Some(_) => return Err("`paths` must be an array of strings".into()),
    };

    state
        .worktrees
        .ensure_agent_commit_target(&turn.worktree_slug)
        .await
        .map_err(|e| e.to_string())?;

    // Shared-worktree lease barriers (`#887 M1`, `#895 B1`):
    // - ReadOnly turns may never commit;
    // - No commit may sweep a sibling writer's half-saved files;
    // - ScopedWrite commits must explicitly specify paths inside their lease;
    // - Flush pre-commit baseline attribution and refresh `canonical_tree` post-commit.
    if let Some(lease) = state
        .worktree_locks
        .lease_for_run(&turn.worktree_slug, &turn.run_id)
    {
        if matches!(lease, crate::state::WorktreeLeaseKind::ReadOnly) {
            return Err("git_commit is not permitted under a read-only worktree lease".into());
        }
        if let crate::state::WorktreeLeaseKind::ScopedWrite { ref globs } = lease {
            if paths.is_empty() {
                return Err(format!(
                    "git_commit under a scoped write lease ({:?}) requires explicit `paths` within your lease",
                    globs
                ));
            }
            for p in &paths {
                if !args0_core::policy::path_matches_lease(p, globs) {
                    return Err(format!(
                        "git_commit path `{p}` is outside your leased write_paths {:?}",
                        globs
                    ));
                }
            }
        }
    }
    if state
        .worktree_locks
        .active_non_paused_writers_other_than(&turn.worktree_slug, Some(&turn.run_id))
        > 0
    {
        return Err(
            "git_commit cannot run while sibling writers are active in this shared worktree; wait for sibling slices to finish or let the human commit via Review Console"
                .into(),
        );
    }
    crate::dispatch::flush_owned_baseline_transfer(
        state,
        &turn.worktree_slug,
        &turn.run_id,
        &[],
    )
    .await;

    let cfg = state.config_snapshot();
    let committed = state
        .worktrees
        .commit_worktree(
            &turn.worktree_slug,
            message,
            &paths,
            None,
            &cfg.allowed_paths,
            &cfg.ignore_paths,
            false,
        )
        .await
        .map_err(|e| format!("git_commit failed: {e}"))?;

    // Invalidate the shadow index after `HEAD` moved (`#895 B1 / Major 1`, `#906`).
    // Crucially, do NOT re-snapshot full disk into `canonical_tree`: `git commit` does not
    // alter working-tree file bytes, `flush_owned_baseline_transfer` above already advanced
    // `canonical_tree` for this caller's owned paths, and a full-disk snapshot here would
    // swallow a paused parent's unflushed dirty edits outside a scoped child's `write_paths`.
    {
        let _canon = state.worktree_locks.finalize_lock(&turn.worktree_slug).await;
        state.worktrees.invalidate_shadow_index(&turn.worktree_slug);
    }

    let result = json!({
        "worktree": committed.worktree,
        "branch": committed.branch,
        "commit_sha": committed.commit_sha,
        "commit_short": committed.commit_short,
        "files": committed.files,
    });
    if let Some(run) = state.active_runs.lock().unwrap().get_mut(&turn.run_id) {
        run.git_commits.push(result.clone());
    }
    crate::api::record_worktree_commit(state, &turn.worktree_slug, &committed, Vec::new());
    Ok(result)
}

pub fn execute_hub_tool<'a>(
    state: &'a AppState,
    session_role: &'a Role,
    conversation_id: &'a str,
    kernel_enabled: bool,
    artifacts_enabled: bool,
    turn: &'a McpTurnContext,
    tool_name: &'a str,
    args: Value,
) -> Pin<Box<dyn Future<Output = std::result::Result<Value, String>> + Send + 'a>> {
    Box::pin(async move {
    if !is_tool_allowed_for_role(session_role, kernel_enabled, artifacts_enabled, tool_name) {
        return Err(format!(
            "Tool `{tool_name}` is not permitted for role @{}",
            session_role.name
        ));
    }

    let remote_node = resolve_remote_node(Some(&turn.target_node));
    match tool_name {
        "context_lookup" => {
            let cfg = state.config_snapshot();
            if !context_lookup_allowed(&cfg, session_role) {
                return Err(format!("Tool `context_lookup` is not enabled for role @{}", session_role.name));
            }
            context_lookup::execute(state, &cfg, turn, &args).await
        }
        "kernel_status" => {
            if let Some(node_id) = remote_node {
                match remote_kernel_op(state, &node_id, RunnerKernelOp::Status).await {
                    Ok(RunnerKernelReply::Status(mut st)) => {
                        st.runner_node = node_id;
                        serde_json::to_value(st).map_err(|e| e.to_string())
                    }
                    Ok(_) => Err("unexpected kernel reply".into()),
                    Err((_, msg)) => Err(msg),
                }
            } else {
                let st = state.kernel.status(state).await;
                serde_json::to_value(st).map_err(|e| e.to_string())
            }
        }
        "kernel_start" => {
            let python_bin = args
                .get("python_bin")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let worktree = args
                .get("worktree")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    if s.eq_ignore_ascii_case("current") {
                        turn.worktree_slug.clone()
                    } else {
                        s.to_string()
                    }
                });
            if let Some(node_id) = remote_node {
                match remote_kernel_op(
                    state,
                    &node_id,
                    RunnerKernelOp::Start {
                        python_bin,
                        worktree,
                    },
                )
                .await
                {
                    Ok(RunnerKernelReply::Status(mut st)) => {
                        st.runner_node = node_id;
                        state.broadcast_json(&json!({
                            "type": "kernel_status",
                            "status": st,
                        }));
                        serde_json::to_value(st).map_err(|e| e.to_string())
                    }
                    Ok(_) => Err("unexpected kernel reply".into()),
                    Err((_, msg)) => Err(msg),
                }
            } else {
                let st = state
                    .kernel
                    .start(state, python_bin, worktree)
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_value(st).map_err(|e| e.to_string())
            }
        }
        "kernel_fork" => {
            let label = args
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            if let Some(node_id) = remote_node {
                match remote_kernel_op(state, &node_id, RunnerKernelOp::CreateFork { label }).await
                {
                    Ok(RunnerKernelReply::Fork(fork)) => {
                        broadcast_remote_kernel_status(state, &node_id).await;
                        serde_json::to_value(fork).map_err(|e| e.to_string())
                    }
                    Ok(_) => Err("unexpected kernel reply".into()),
                    Err((_, msg)) => Err(msg),
                }
            } else {
                let fork = state
                    .kernel
                    .create_fork(state, label)
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_value(fork).map_err(|e| e.to_string())
            }
        }
        "kernel_exec" => {
            let code = args
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let fork_id = args
                .get("fork_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let timeout_secs = args.get("timeout_secs").and_then(Value::as_u64);
            let record_message = args
                .get("record_message")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(node_id) = remote_node {
                match remote_kernel_op(
                    state,
                    &node_id,
                    RunnerKernelOp::Exec {
                        fork_id,
                        code,
                        timeout_secs,
                    },
                )
                .await
                {
                    Ok(RunnerKernelReply::Exec(mut resp)) => {
                        resp.status.runner_node = node_id.clone();
                        if record_message {
                            if let Ok(msg) = record_cell_to_store(
                                state,
                                conversation_id,
                                &resp.cell,
                                &node_id,
                            ) {
                                resp.cell.message_id = Some(msg.id);
                                let _ = remote_kernel_op(
                                    state,
                                    &node_id,
                                    RunnerKernelOp::MarkCellRecorded {
                                        cell_id: resp.cell.id.clone(),
                                        message_id: msg.id,
                                    },
                                )
                                .await;
                            }
                        }
                        state.broadcast_json(&json!({
                            "type": "kernel_cell",
                            "cell": resp.cell,
                        }));
                        state.broadcast_json(&json!({
                            "type": "kernel_status",
                            "status": resp.status,
                        }));
                        serde_json::to_value(json!({
                            "cell_id": resp.cell.id,
                            "target": resp.cell.target,
                            "message_id": resp.cell.message_id,
                            "result": resp.result,
                        }))
                        .map_err(|e| e.to_string())
                    }
                    Ok(_) => Err("unexpected kernel reply".into()),
                    Err((_, msg)) => Err(msg),
                }
            } else {
                let resp = state
                    .kernel
                    .exec(
                        state,
                        KernelExecRequest {
                            fork_id,
                            code,
                            timeout_secs,
                            record_message,
                            conversation_id: conversation_id.to_string(),
                            node: None,
                        },
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_value(json!({
                    "cell_id": resp.cell.id,
                    "target": resp.cell.target,
                    "message_id": resp.cell.message_id,
                    "result": resp.result,
                }))
                .map_err(|e| e.to_string())
            }
        }
        "kernel_inspect" => {
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let fork_id = args
                .get("fork_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            if let Some(node_id) = remote_node {
                match remote_kernel_op(
                    state,
                    &node_id,
                    RunnerKernelOp::InspectBinding { fork_id, name },
                )
                .await
                {
                    Ok(RunnerKernelReply::Inspect(detail)) => {
                        serde_json::to_value(detail).map_err(|e| e.to_string())
                    }
                    Ok(_) => Err("unexpected kernel reply".into()),
                    Err((_, msg)) => Err(msg),
                }
            } else {
                let detail = state
                    .kernel
                    .inspect_binding(fork_id.as_deref(), &name)
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_value(detail).map_err(|e| e.to_string())
            }
        }
        "kernel_promote" => {
            let fork_id = args
                .get("fork_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "fork_id is required".to_string())?
                .to_string();
            let names: Vec<String> = args
                .get("names")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let record_message = args
                .get("record_message")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(node_id) = remote_node {
                match remote_kernel_op(
                    state,
                    &node_id,
                    RunnerKernelOp::PromoteBindings {
                        fork_id: fork_id.clone(),
                        names,
                    },
                )
                .await
                {
                    Ok(RunnerKernelReply::Promote(res)) => {
                        if record_message && !res.promoted.is_empty() {
                            let _ = record_promote_to_store(
                                state,
                                conversation_id,
                                &fork_id,
                                &res.promoted,
                                &node_id,
                            );
                        }
                        broadcast_remote_kernel_status(state, &node_id).await;
                        serde_json::to_value(res).map_err(|e| e.to_string())
                    }
                    Ok(_) => Err("unexpected kernel reply".into()),
                    Err((_, msg)) => Err(msg),
                }
            } else {
                let res = state
                    .kernel
                    .promote_bindings(
                        state,
                        &fork_id,
                        names,
                        record_message,
                        conversation_id.to_string(),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_value(res).map_err(|e| e.to_string())
            }
        }
        "kernel_close_fork" => {
            let fork_id = args
                .get("fork_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "fork_id is required".to_string())?
                .to_string();
            if let Some(node_id) = remote_node {
                match remote_kernel_op(
                    state,
                    &node_id,
                    RunnerKernelOp::CloseFork {
                        fork_id: fork_id.clone(),
                    },
                )
                .await
                {
                    Ok(_) => {
                        broadcast_remote_kernel_status(state, &node_id).await;
                        Ok(json!({ "closed": true, "fork_id": fork_id }))
                    }
                    Err((_, msg)) => Err(msg),
                }
            } else {
                state
                    .kernel
                    .close_fork(state, &fork_id)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(json!({ "closed": true, "fork_id": fork_id }))
            }
        }
        "ledger_search" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let kinds: Vec<String> = args
                .get("kind")
                .and_then(Value::as_str)
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_ascii_lowercase)
                        .collect()
                })
                .unwrap_or_default();
            let filter = SearchFilter {
                query,
                kinds,
                role: args
                    .get("role")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string),
                verdict: args
                    .get("verdict")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string),
                tag: args
                    .get("tag")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string),
                conversation_id: None,
                has_diff: args.get("has_diff").and_then(Value::as_bool),
                limit: args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|n| (n as usize).clamp(1, 50))
                    .unwrap_or(20),
            };
            let hits = state
                .store
                .search_filtered(&filter)
                .map_err(|e| e.to_string())?;
            let compact: Vec<Value> = hits
                .into_iter()
                .map(|h| {
                    let m = h.message;
                    json!({
                        "id": m.id,
                        "kind": m.kind,
                        "role": m.role,
                        "title": m.meta.get("title"),
                        "tags": m.meta.get("tags"),
                        "refs": m.refs,
                        "verdict": m.verdict.as_ref().map(|v| &v.verdict),
                        "has_diff": m.diff_blob.is_some(),
                        "snippet": h.snippet,
                        "preview": truncate_utf8(&m.content, 400),
                        "delegated_by_message_id": m.delegated_by_message_id,
                        "delegation_depth": m.delegation_depth,
                        "created_at": m.created_at,
                    })
                })
                .collect();
            Ok(json!({ "hits": compact }))
        }
        "ledger_get" => {
            let msg_id = args
                .get("id")
                .and_then(|v| {
                    v.as_i64().or_else(|| {
                        v.as_str()
                            .and_then(|s| s.trim().trim_start_matches('#').parse::<i64>().ok())
                    })
                })
                .ok_or_else(|| "integer message `id` is required".to_string())?;
            let include_diff = args
                .get("include_diff")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let max_diff_chars = args
                .get("max_diff_chars")
                .and_then(Value::as_u64)
                .map(|n| (n as usize).clamp(500, 64_000))
                .unwrap_or(MAX_LEDGER_GET_DIFF_CHARS);

            let Some(msg) = state.store.get_message(msg_id).map_err(|e| e.to_string())? else {
                return Err(format!("Message #{msg_id} not found"));
            };
            let (diff, diff_truncated) = if include_diff {
                if let Some(ref hash) = msg.diff_blob {
                    if let Ok(bytes) = state.blobs.get(hash) {
                        let full = String::from_utf8_lossy(&bytes).into_owned();
                        if full.len() > max_diff_chars {
                            (Some(truncate_utf8(&full, max_diff_chars)), true)
                        } else {
                            (Some(full), false)
                        }
                    } else {
                        (None, false)
                    }
                } else {
                    (None, false)
                }
            } else {
                (None, false)
            };

            Ok(json!({
                "id": msg.id,
                "conversation_id": msg.conversation_id,
                "kind": msg.kind,
                "role": msg.role,
                "title": msg.meta.get("title"),
                "tags": msg.meta.get("tags"),
                "content": msg.content,
                "refs": msg.refs,
                "verdict": msg.verdict,
                "has_diff": msg.diff_blob.is_some(),
                "diff": diff,
                "diff_truncated": diff_truncated,
                "parent_run_id": msg.parent_run_id,
                "delegated_by_message_id": msg.delegated_by_message_id,
                "delegation_depth": msg.delegation_depth,
                "created_at": msg.created_at,
            }))
        }
        "ledger_record" => {
            let kind_str = args
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_ascii_lowercase();
            let kind = match kind_str.as_str() {
                "record" => MessageKind::Record,
                "citation" => MessageKind::Citation,
                "knowledge" => MessageKind::Knowledge,
                _ => return Err("kind must be 'record', 'citation', or 'knowledge'".into()),
            };
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            if content.is_empty() {
                return Err("content cannot be empty".into());
            }
            let title = args
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let mut tags: Vec<String> = Vec::new();
            if let Some(arr) = args.get("tags").and_then(Value::as_array) {
                for t in arr {
                    if let Some(s) = t.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        if !tags.iter().any(|x| x.eq_ignore_ascii_case(s)) {
                            tags.push(s.to_string());
                        }
                    }
                }
            }
            let mut refs: Vec<i64> = Vec::new();
            if let Some(arr) = args.get("refs").and_then(Value::as_array) {
                for r in arr {
                    if let Some(n) = r.as_i64() {
                        if !refs.contains(&n) {
                            refs.push(n);
                        }
                    } else if let Some(s) = r.as_str() {
                        if let Ok(n) = s.trim().trim_start_matches('#').parse::<i64>() {
                            if !refs.contains(&n) {
                                refs.push(n);
                            }
                        }
                    }
                }
            }
            for r in parse_tokens(&content).refs {
                if !refs.contains(&r) {
                    refs.push(r);
                }
            }

            let mut meta = HashMap::new();
            meta.insert("mcp_recorded".into(), Value::Bool(true));
            meta.insert("source_run_id".into(), Value::String(turn.run_id.clone()));
            if let Some(ref t) = title {
                meta.insert("title".into(), Value::String(t.clone()));
            }
            if !tags.is_empty() {
                meta.insert("tags".into(), json!(tags));
            }
            let msg = state
                .store
                .insert_message(
                    conversation_id,
                    kind,
                    Some(&session_role.name),
                    &content,
                    &refs,
                    None,
                    None,
                    None,
                    &meta,
                )
                .map_err(|e| e.to_string())?;
            state.broadcast_json(&json!({
                "type": "message",
                "message": msg,
            }));
            Ok(json!({
                "id": msg.id,
                "kind": kind_str,
                "title": title,
                "refs": msg.refs,
            }))
        }
        "artifact_list" => {
            let cas = state.artifact_cas().map_err(|e| e.to_string())?;
            let list = cas.list_manifests().map_err(|e| e.to_string())?;
            Ok(json!({ "artifacts": list }))
        }
        "artifact_verify" => {
            let name_or_root = args
                .get("name_or_root")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "name_or_root is required".to_string())?;
            let strict = args
                .get("strict")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let dir = args
                .get("dir")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());

            let cas = state.artifact_cas().map_err(|e| e.to_string())?;
            let rep = if let Some(rel) = dir {
                let target_dir = resolve_safe_worktree_subpath(&turn.worktree_path, rel, true)
                    .map_err(|e| e.to_string())?;
                let manifest = cas
                    .resolve_manifest(name_or_root)
                    .map_err(|e| e.to_string())?;
                cas.verify_dir(&target_dir, &manifest, strict)
                    .map_err(|e| e.to_string())?
            } else {
                cas.verify_cas(name_or_root).map_err(|e| e.to_string())?
            };
            serde_json::to_value(rep).map_err(|e| e.to_string())
        }
        "artifact_link" => {
            let name_or_root = args
                .get("name_or_root")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "name_or_root is required".to_string())?;
            let dest_rel = args
                .get("dest")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "dest is required".to_string())?;
            let mode = match args
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("symlink")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "symlink" => LinkMode::Symlink,
                "hardlink" => LinkMode::Hardlink,
                other => return Err(format!("unsupported link mode `{other}`")),
            };

            let full_dest = resolve_safe_worktree_subpath(&turn.worktree_path, dest_rel, false)
                .map_err(|e| e.to_string())?;
            let cas = state.artifact_cas().map_err(|e| e.to_string())?;
            let res = cas
                .link_into(name_or_root, &full_dest, mode)
                .map_err(|e| e.to_string())?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        // Messages are claimed by the caller (`claim_mid_turn_messages`, shared by every
        // delivery path) and replace this empty result when there are any.
        "git_commit" => execute_git_commit(state, turn, &args).await,
        "check_user_messages" => Ok(json!({ "messages": [], "note": "No new user messages." })),
        "ask_user" => {
            if !args.is_object() {
                return Err("ask_user arguments must be a JSON object".to_string());
            }
            let prompts = extract_questions_from_json_value(&args, 0);
            if prompts.is_empty() {
                return Err("ask_user requires a non-empty `question`".to_string());
            }
            if prompts.len() == 1 {
                let prompt = prompts.into_iter().next().unwrap();
                let resp = crate::dispatch::resolve_question(
                    state,
                    &turn.run_id,
                    conversation_id,
                    &session_role.name,
                    "mcp_ask_user",
                    prompt.clone(),
                    turn.cancel_rx.clone(),
                )
                .await;
                let summary = format_question_response_summary(&prompt, &resp);
                let mut val = serde_json::to_value(&resp).map_err(|e| e.to_string())?;
                if let Some(m) = val.as_object_mut() {
                    m.insert("summary".into(), Value::String(summary));
                }
                Ok(val)
            } else {
                let mut answers = Vec::with_capacity(prompts.len());
                let mut summaries = Vec::with_capacity(prompts.len());
                let mut all_cancelled = true;
                for prompt in prompts {
                    let resp = crate::dispatch::resolve_question(
                        state,
                        &turn.run_id,
                        conversation_id,
                        &session_role.name,
                        "mcp_ask_user",
                        prompt.clone(),
                        turn.cancel_rx.clone(),
                    )
                    .await;
                    let summary = format_question_response_summary(&prompt, &resp);
                    if !matches!(resp, QuestionResponse::Cancelled) {
                        all_cancelled = false;
                    }
                    let mut item = serde_json::to_value(&resp).map_err(|e| e.to_string())?;
                    if let Some(m) = item.as_object_mut() {
                        m.insert("id".into(), Value::String(prompt.id.clone()));
                        m.insert("question".into(), Value::String(prompt.question.clone()));
                        m.insert("summary".into(), Value::String(summary.clone()));
                    }
                    summaries.push(format!("{}: {}", prompt.question, summary));
                    answers.push(item);
                }
                let status = if all_cancelled { "cancelled" } else { "answered" };
                Ok(json!({
                    "status": status,
                    "summary": summaries.join(" | "),
                    "answers": answers,
                }))
            }
        }
        "check_list" | "check_run" => {
            if remote_node.is_some() {
                return Err(format!(
                    "`{tool_name}` is not available for turns on remote runner `{}`; checks execute on the hub",
                    turn.target_node
                ));
            }
            if state.config_snapshot().checks.is_empty() {
                return Err("no [[checks]] are configured in .args0/config.toml".into());
            }
            if tool_name == "check_list" {
                let view = crate::checks::worktree_checks_view(
                    state,
                    &turn.worktree_slug,
                    &turn.worktree_path,
                )
                .await;
                return Ok(compact_checks_view(&view));
            }

            let names: Vec<String> = match args.get("names") {
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect(),
                Some(Value::String(one)) => vec![one.clone()],
                _ => Vec::new(),
            };
            let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(true);
            let specs = crate::checks::resolve_specs(state, &names).map_err(|e| e.to_string())?;
            let enqueued = crate::checks::enqueue_checks_with_source(
                state,
                &turn.worktree_slug,
                turn.worktree_path.clone(),
                specs,
                &format!("@{}", session_role.name),
                Some(turn.run_id.clone()),
            )
            .map_err(|e| e.to_string())?;
            let force_quiescence_detach = enqueued.iter().any(|e| e.force_detach);
            // Turn cancellation cancels only runs this call created (never runs reused from
            // another caller), and applies whether or not we wait for results.
            let owned: Vec<String> = enqueued
                .iter()
                .filter(|e| e.created)
                .map(|e| e.run.id.clone())
                .collect();
            crate::checks::cancel_owned_on_turn_cancel(state, owned, turn.cancel_rx.clone());
            let runs: Vec<args0_core::checks::CheckRun> =
                enqueued.into_iter().map(|e| e.run).collect();
            let session_cfg = state.config_snapshot().optimizer.session;
            let distill = session_cfg.distill_check_failures;
            // `check_detach_after_secs = 0` disables detaching and follow-up delivery, EXCEPT
            // when a writer must detach for multi-writer quiescence (`#895 B2`) to prevent deadlock.
            let detach_after = session_cfg.check_detach_after_secs;
            let followup_target = || crate::checks::FollowupTarget {
                conversation_id: conversation_id.to_string(),
                conversation_incarnation: turn.conversation_incarnation.clone(),
                role: session_role.name.clone(),
                binding_id: turn.binding_id.clone(),
                worktree_path: turn.worktree_path.clone(),
                cancel_rx: turn.cancel_rx.clone(),
                distill_failures: distill,
            };
            let run_ids: Vec<String> = runs.iter().map(|r| r.id.clone()).collect();
            if force_quiescence_detach {
                crate::checks::watch_for_followup(state, followup_target(), run_ids);
                let snapshot: Vec<Value> = runs
                    .iter()
                    .map(|r| {
                        let cur = crate::checks::get_run(state, &r.id).unwrap_or_else(|| r.clone());
                        let cur = if cur.status.is_terminal() {
                            cur
                        } else {
                            cur.without_output()
                        };
                        compact_check_run_with_log(state, &cur, distill)
                    })
                    .collect();
                return Ok(json!({
                    "detached": true,
                    "reason": "writer_quiescence",
                    "runs": snapshot,
                    "note": "Sibling writer(s) share this worktree; checks are queued until active writers finish and results will arrive as a follow-up message. End your turn now instead of polling.",
                }));
            }
            if !wait {
                if detach_after > 0 {
                    crate::checks::watch_for_followup(state, followup_target(), run_ids);
                }
                return Ok(json!({
                    "queued": runs.iter().map(|r| compact_check_run(r, distill)).collect::<Vec<_>>(),
                }));
            }

            let deadline = (detach_after > 0).then(|| {
                let secs = args
                    .get("max_wait_secs")
                    .and_then(Value::as_u64)
                    .map_or(detach_after, |m| m.min(detach_after));
                tokio::time::Instant::now() + std::time::Duration::from_secs(secs)
            });
            let caller_is_writer = state
                .worktree_locks
                .lease_for_run(&turn.worktree_slug, &turn.run_id)
                .is_some_and(|k| k.is_writer());
            // Claim these runs from earlier follow-up watchers of this role before waiting
            // (claiming after would race the watcher on the same completion): this call
            // either returns the results itself or, on detach, registers its own watcher.
            crate::checks::mark_results_delivered(state, conversation_id, &session_role.name, &run_ids);
            let mut cancel_rx = turn.cancel_rx.clone();
            let mut results = Vec::with_capacity(runs.len());
            for run in &runs {
                let detach = async {
                    match deadline {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                };
                let late_quiescence = async {
                    if caller_is_writer {
                        crate::checks::wait_for_writer_quiescence_detach(
                            state,
                            &turn.worktree_slug,
                            &run_ids,
                        )
                        .await;
                    } else {
                        std::future::pending().await
                    }
                };
                tokio::select! {
                    biased;
                    done = crate::checks::await_run(state, &run.id) => {
                        results.push(done.unwrap_or_else(|| run.clone()));
                    }
                    _ = crate::checks::wait_for_cancel(&mut cancel_rx) => {
                        return Err("turn cancelled; checks started by this call were cancelled".into());
                    }
                    _ = late_quiescence => {
                        crate::checks::watch_for_followup(state, followup_target(), run_ids);
                        let snapshot: Vec<Value> = runs
                            .iter()
                            .map(|r| {
                                let cur = crate::checks::get_run(state, &r.id).unwrap_or_else(|| r.clone());
                                let cur = if cur.status.is_terminal() { cur } else { cur.without_output() };
                                compact_check_run_with_log(state, &cur, distill)
                            })
                            .collect();
                        return Ok(json!({
                            "detached": true,
                            "reason": "writer_quiescence",
                            "runs": snapshot,
                            "note": "Sibling writer(s) joined this check queue; checks are gated until active writers finish and results will arrive as a follow-up message. End your turn now instead of polling.",
                        }));
                    }
                    _ = detach => {
                        // Leave the runs going (turn cancellation still cancels the ones this
                        // call owns) and report their results in a later turn instead.
                        crate::checks::watch_for_followup(state, followup_target(), run_ids);
                        let snapshot: Vec<Value> = runs
                            .iter()
                            .map(|r| {
                                let cur = crate::checks::get_run(state, &r.id).unwrap_or_else(|| r.clone());
                                let cur = if cur.status.is_terminal() { cur } else { cur.without_output() };
                                compact_check_run_with_log(state, &cur, distill)
                            })
                            .collect();
                        return Ok(json!({
                            "detached": true,
                            "runs": snapshot,
                            "note": "Checks are still running; results will arrive as a follow-up message. End your turn now instead of polling.",
                        }));
                    }
                }
            }
            let view = crate::checks::worktree_checks_view(
                state,
                &turn.worktree_slug,
                &turn.worktree_path,
            )
            .await;
            let all_passed = results
                .iter()
                .all(|r| r.status == args0_core::checks::CheckStatus::Passed);
            Ok(json!({
                "all_passed": all_passed,
                "results": results.iter().map(|r| compact_check_run_with_log(state, r, distill)).collect::<Vec<_>>(),
                "summary": view.summary,
            }))
        }
        "job_run" | "job_status" | "job_logs" | "job_cancel" => {
            if remote_node.is_some() {
                return Err(format!(
                    "`{tool_name}` is not available for turns on remote runner `{}`; jobs execute on the hub",
                    turn.target_node
                ));
            }
            let cfg = state.config_snapshot();
            let distill = cfg.optimizer.session.distill_check_failures;
            let id_arg = || {
                args.get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            };
            match tool_name {
                "job_status" => {
                    let Some(id) = id_arg() else {
                        let mut jobs: Vec<Value> = state
                            .checks
                            .pending_approvals
                            .lock()
                            .unwrap()
                            .values()
                            .filter(|p| p.worktree == turn.worktree_slug)
                            .map(|p| p.view())
                            .collect();
                        jobs.extend(
                            state
                                .checks
                                .active_runs(Some(&turn.worktree_slug))
                                .iter()
                                .filter(|r| args0_core::checks::is_job_run_name(&r.name))
                                .map(|r| compact_check_run(&r.without_output(), distill)),
                        );
                        return Ok(json!({ "jobs": jobs }));
                    };
                    if let Some(p) = state.checks.pending_approvals.lock().unwrap().get(&id) {
                        if p.worktree == turn.worktree_slug {
                            return Ok(p.view());
                        }
                    }
                    let run = lookup_job(state, &turn.worktree_slug, &id)?;
                    if run.status.is_terminal() {
                        // The role has now seen the result; don't deliver it again.
                        crate::checks::mark_results_delivered(
                            state,
                            conversation_id,
                            &session_role.name,
                            std::slice::from_ref(&run.id),
                        );
                    }
                    Ok(compact_check_run_with_log(state, &run, distill))
                }
                "job_logs" => {
                    let id = id_arg().ok_or("`id` is required")?;
                    let run = lookup_job(state, &turn.worktree_slug, &id)?;
                    let max = args
                        .get("tail_bytes")
                        .and_then(Value::as_u64)
                        .map_or(JOB_LOGS_DEFAULT_BYTES, |n| n as usize)
                        .clamp(1, JOB_LOGS_MAX_BYTES);
                    let (tail, cut) = tail_str(&run.output, max);
                    let mut res = json!({
                        "id": run.id,
                        "status": run.status,
                        "output": tail,
                        "truncated": cut || run.output_truncated,
                    });
                    if let Some(path) = crate::checks::full_log_path(state, &run) {
                        res["full_log"] = Value::String(path.display().to_string());
                    }
                    Ok(res)
                }
                "job_cancel" => {
                    let id = id_arg().ok_or("`id` is required")?;
                    let withdrawn = {
                        let pending = state.checks.pending_approvals.lock().unwrap();
                        pending
                            .get(&id)
                            .filter(|p| p.worktree == turn.worktree_slug)
                            .map(|p| p.withdraw_tx.send_replace(true))
                            .is_some()
                    };
                    if withdrawn {
                        return Ok(json!({ "id": id, "cancelled": true, "status": "withdrawn" }));
                    }
                    let run = lookup_job(state, &turn.worktree_slug, &id)?;
                    if run.status.is_terminal() {
                        return Ok(json!({ "id": run.id, "cancelled": false, "status": run.status }));
                    }
                    Ok(json!({ "id": run.id, "cancelled": state.checks.cancel(&run.id) }))
                }
                _ => {
                    let cmd = args
                        .get("cmd")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or("`cmd` is required")?
                        .to_string();
                    let name = match args.get("name").and_then(Value::as_str) {
                        Some(n) => {
                            args0_core::checks::validate_check_name(n).map_err(|e| e.to_string())?;
                            n.to_string()
                        }
                        None => Uuid::new_v4().simple().to_string()[..8].to_string(),
                    };
                    let mut spec = args0_core::checks::CheckSpec::job(&name, cmd);
                    spec.cwd = args
                        .get("cwd")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                        .filter(|s| !s.trim().is_empty());
                    spec.timeout_secs = args.get("timeout_secs").and_then(Value::as_u64);
                    if let Some(Value::Object(env)) = args.get("env") {
                        for (k, v) in env {
                            let v = v.as_str().ok_or_else(|| format!("env `{k}` must be a string"))?;
                            spec.env.insert(k.clone(), v.to_string());
                        }
                    }
                    spec.safe_cwd().map_err(|e| e.to_string())?;

                    let auto_approve = session_role
                        .auto_approve_permissions
                        .unwrap_or(cfg.acp.auto_approve_permissions);
                    let job_id = Uuid::new_v4().simple().to_string();
                    let timeout_secs = spec.effective_timeout_secs();
                    let conversation_incarnation = turn.conversation_incarnation.clone().or_else(|| {
                        state
                            .store
                            .get_conversation(conversation_id)
                            .ok()
                            .flatten()
                            .map(|c| c.incarnation)
                    });
                    let scratch = crate::checks::scratch_generation_of(state, &turn.worktree_path);
                    let launch = JobLaunch {
                        job_id: job_id.clone(),
                        source_run_id: turn.run_id.clone(),
                        conversation_id: conversation_id.to_string(),
                        conversation_incarnation: conversation_incarnation.clone(),
                        scratch: scratch.clone(),
                        role: session_role.name.clone(),
                        binding_id: turn.binding_id.clone(),
                        worktree: turn.worktree_slug.clone(),
                        worktree_path: turn.worktree_path.clone(),
                        cancel_rx: turn.cancel_rx.clone(),
                        distill,
                        spec,
                    };
                    // Persist the delivery target first so a restart at any later point
                    // (awaiting approval or running) still reports back to the role.
                    let _ = state.store.insert_job_followup(&args0_store::db::JobFollowupRow {
                        run_id: job_id.clone(),
                        conversation_id: conversation_id.to_string(),
                        conversation_incarnation: conversation_incarnation.unwrap_or_default(),
                        role: session_role.name.clone(),
                        binding_id: turn.binding_id.clone(),
                        scratch_slug: scratch.as_ref().map(|(s, _)| s.clone()),
                        scratch_generation: scratch.as_ref().map(|(_, g)| *g),
                        created_at: chrono::Utc::now().timestamp_millis(),
                    });
                    let end_turn = "End your turn now unless you have other independent work; do not poll.";
                    if auto_approve {
                        let run = launch_job(state, launch).map_err(|e| {
                            let _ = state.store.delete_job_followups(std::slice::from_ref(&job_id));
                            e
                        })?;
                        return Ok(json!({
                            "job_id": run.id,
                            "name": run.name,
                            "status": run.status,
                            "timeout_secs": timeout_secs,
                            "note": format!("Job started. Its result will arrive as an `[args0 job result]` follow-up message. {end_turn}"),
                        }));
                    }

                    // Not auto-approved: never block the turn on the user (they may be away
                    // for hours, and the agent CLI may time the call out). Ask in the
                    // background; approval starts the job, anything else reports back.
                    let name = launch.spec.name.clone();
                    let (withdraw_tx, mut withdraw_rx) = tokio::sync::watch::channel(false);
                    state.checks.pending_approvals.lock().unwrap().insert(
                        job_id.clone(),
                        crate::checks::PendingJobApproval {
                            job_id: job_id.clone(),
                            worktree: turn.worktree_slug.clone(),
                            name: name.clone(),
                            cmd: launch.spec.cmd.clone(),
                            triggered_by: format!("@{}", launch.role),
                            source_run_id: Some(turn.run_id.clone()),
                            conversation_id: launch.conversation_id.clone(),
                            requested_at: chrono::Utc::now().timestamp_millis(),
                            withdraw_tx,
                        },
                    );
                    crate::checks::broadcast_jobs_changed(state, &turn.worktree_slug);
                    let tool_call = json!({
                        "toolCallId": format!("args0-job-{job_id}"),
                        "title": format!("args0 job_run: {}", launch.spec.cmd),
                        "kind": "execute",
                        "rawInput": {
                            "job_id": job_id,
                            "cmd": launch.spec.cmd,
                            "cwd": launch.spec.cwd,
                            "env": launch.spec.env,
                            "timeout_secs": launch.spec.effective_timeout_secs(),
                            "worktree": turn.worktree_slug,
                        },
                    });
                    let st = state.clone();
                    let run_id = turn.run_id.clone();
                    tokio::spawn(async move {
                        let approved = tokio::select! {
                            ok = crate::dispatch::request_mcp_tool_permission(
                                &st,
                                &run_id,
                                &launch.conversation_id,
                                &launch.role,
                                false,
                                tool_call,
                                launch.cancel_rx.clone(),
                            ) => Some(ok),
                            _ = crate::checks::wait_for_cancel(&mut withdraw_rx) => None,
                        };
                        st.checks.pending_approvals.lock().unwrap().remove(&launch.job_id);
                        crate::checks::broadcast_jobs_changed(&st, &launch.worktree);
                        let turn_cancelled = *launch.cancel_rx.borrow();
                        let target = (
                            launch.job_id.clone(),
                            launch.conversation_id.clone(),
                            launch.conversation_incarnation.clone(),
                            launch.scratch.clone(),
                            launch.role.clone(),
                            launch.binding_id.clone(),
                        );
                        let report = |text: String| {
                            let (job_id, conversation_id, conversation_incarnation, scratch, role, binding_id) =
                                target.clone();
                            let _ = st.store.delete_job_followups(std::slice::from_ref(&job_id));
                            crate::checks::deliver_followup(
                                &st,
                                crate::checks::CheckFollowup {
                                    conversation_id,
                                    conversation_incarnation,
                                    role,
                                    binding_id,
                                    scratch,
                                    content: format!(
                                        "{}\n{text}\n",
                                        crate::checks::JOB_FOLLOWUP_HEADER
                                    ),
                                },
                            );
                        };
                        match approved {
                            // Withdrawn by job_cancel, or the turn was stopped: nothing to report.
                            None => {
                                let _ = st.store.delete_job_followups(std::slice::from_ref(&launch.job_id));
                            }
                            Some(_) if turn_cancelled => {
                                let _ = st.store.delete_job_followups(std::slice::from_ref(&launch.job_id));
                            }
                            Some(true) => {
                                let (id, name) = (launch.job_id.clone(), launch.spec.name.clone());
                                if let Err(err) = launch_job(&st, launch) {
                                    report(format!("job `{name}` ({id}) was approved but could not start: {err}"));
                                }
                            }
                            Some(false) => report(format!(
                                "job `{}` ({}) was not approved (rejected or the approval prompt expired); it was not started",
                                launch.spec.name, launch.job_id
                            )),
                        }
                    });
                    Ok(json!({
                        "job_id": job_id,
                        "name": name,
                        "status": "awaiting_approval",
                        "note": format!("Waiting for user approval in the background. If approved, the job starts and its result arrives as an `[args0 job result]` follow-up message; if not, a follow-up says so. {end_turn}"),
                    }))
                }
            }
        }
        "service_status" | "service_logs" => {
            if remote_node.is_some() {
                return Err(format!(
                    "`{tool_name}` is not available for turns on remote runner `{}`; services execute on the hub",
                    turn.target_node
                ));
            }
            let cfg = state.config_snapshot();
            if cfg.services.is_empty() {
                return Err("no [[services]] are configured in .args0/config.toml".into());
            }
            if tool_name == "service_status" {
                let view = crate::services::worktree_services_view(state, &turn.worktree_slug);
                let services: Vec<Value> = view
                    .services
                    .iter()
                    .map(|sv| {
                        json!({
                            "name": sv.spec.name,
                            "cmd": sv.spec.cmd,
                            "description": sv.spec.description,
                            "instance": sv.instance.as_ref().map(compact_service_instance),
                        })
                    })
                    .collect();
                return Ok(json!({
                    "worktree": view.worktree,
                    "preview_enabled": view.preview_enabled,
                    "services": services,
                }));
            }
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "service_logs requires `name`".to_string())?;
            let spec = cfg
                .find_service(name)
                .ok_or_else(|| format!("unknown service `{name}`"))?;
            let lines = args
                .get("lines")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(SERVICE_LOG_DEFAULT_LINES)
                .clamp(1, SERVICE_LOG_MAX_LINES);
            let chunk = state
                .services
                .logs(&turn.worktree_slug, &spec.name, None, lines)
                .ok_or_else(|| {
                    format!(
                        "service `{}` has not been started in worktree `{}`",
                        spec.name, turn.worktree_slug
                    )
                })?;
            let instance = state
                .services
                .instance_view(&turn.worktree_slug, &spec.name);
            let text = chunk.lines.join("\n");
            Ok(json!({
                "name": spec.name,
                "instance": instance.as_ref().map(compact_service_instance),
                "truncated": chunk.truncated || text.len() > SERVICE_LOG_MAX_BYTES,
                "log_tail": args0_core::checks::tail_text(&text, SERVICE_LOG_MAX_BYTES),
            }))
        }
        "delegate_to_role" => {
            let obj = args
                .as_object()
                .ok_or_else(|| "delegate_to_role arguments must be a JSON object".to_string())?;
            let proposal = delegation_proposal_from_object(obj, false)
                .ok_or_else(|| "delegate_to_role requires `target_role` and `instruction`".to_string())?;
            crate::delegation::request_mcp_delegation(
                state,
                conversation_id,
                session_role,
                &turn.provenance,
                &turn.run_id,
                proposal,
                turn.cancel_rx.clone(),
            )
            .await
            .map_err(|e| e.to_string())
        }
        "request_escalation" => {
            let esc: args0_core::interaction::EscalationRequest =
                serde_json::from_value(args.clone())
                    .map_err(|e| format!("invalid request_escalation arguments: {e}"))?;
            if esc.reason.trim().is_empty() {
                return Err("request_escalation requires a non-empty `reason`".to_string());
            }
            {
                let mut runs = state.active_runs.lock().unwrap();
                if let Some(run) = runs.get_mut(&turn.run_id) {
                    run.escalation_request = Some(esc.clone());
                }
            }
            Ok(json!({
                "status": "escalation_recorded",
                "suggested_tier": esc.suggested_tier,
                "category": esc.category,
                "revert_worktree": esc.revert_worktree,
            }))
        }
        other => Err(format!("Unknown MCP tool `{other}`")),
    }
    })
}

fn resolve_safe_worktree_subpath(
    worktree_path: &Path,
    raw_rel: &str,
    must_exist: bool,
) -> Result<PathBuf> {
    let trimmed = raw_rel.trim();
    if trimmed.is_empty() {
        bail!("path cannot be empty");
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute() {
        bail!("path `{trimmed}` must be relative to the worktree");
    }
    let mut clean_parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(p) => {
                let s = p.to_string_lossy();
                if s == ".git" {
                    bail!("refusing path touching .git");
                }
                clean_parts.push(p);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path traversal not allowed in `{trimmed}`");
            }
        }
    }
    if clean_parts.is_empty() {
        bail!("path cannot refer to the worktree root itself");
    }

    let wt_canon = worktree_path
        .canonicalize()
        .with_context(|| format!("failed resolving worktree {}", worktree_path.display()))?;
    let mut candidate = wt_canon.clone();
    for p in clean_parts {
        candidate.push(p);
    }

    if must_exist {
        let canon = candidate
            .canonicalize()
            .with_context(|| format!("path `{trimmed}` does not exist in worktree"))?;
        if !canon.starts_with(&wt_canon) {
            bail!("resolved path escapes worktree");
        }
        return Ok(canon);
    }

    // Walk up to the nearest existing ancestor and verify it stays inside the worktree.
    let mut ancestor = candidate.parent();
    while let Some(a) = ancestor {
        if a.exists() {
            let anc_canon = a.canonicalize()?;
            if !anc_canon.starts_with(&wt_canon) {
                bail!("target parent escapes worktree");
            }
            break;
        }
        ancestor = a.parent();
    }
    Ok(candidate)
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if max_bytes == 0 || s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

/// Stdio-to-HTTP relay for `args0 mcp-bridge --endpoint http://127.0.0.1:<port>/mcp`.
/// Never writes logs to stdout; stdout is reserved strictly for JSON-RPC 2.0 responses.
pub async fn run_mcp_bridge_stdio(endpoint: &str, token: &str) -> Result<()> {
    let (host_port, path) = parse_loopback_http_url(endpoint)?;
    let token = token.trim().to_string();
    if token.is_empty() {
        bail!("missing MCP bridge bearer token (set --token or ARGS0_MCP_TOKEN)");
    }

    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = Arc::new(AsyncMutex::new(tokio::io::stdout()));
    let mut lines = stdin.lines();
    let mut inflight = Vec::new();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: Value = match serde_json::from_str(&trimmed) {
            Ok(v) => v,
            Err(err) => {
                let err_resp = jsonrpc_error(None, -32700, &format!("Parse error: {err}"));
                write_stdout_line(&stdout, &err_resp).await?;
                continue;
            }
        };

        let req_id = parsed.get("id").cloned().filter(|v| !v.is_null());
        let hp = host_port.clone();
        let p = path.clone();
        let tok = token.clone();
        let out = Arc::clone(&stdout);

        inflight.push(tokio::spawn(async move {
            match post_loopback_json(&hp, &p, &tok, &trimmed).await {
                Ok((status, body)) => {
                    if req_id.is_none() || body.trim().is_empty() {
                        return;
                    }
                    if status >= 400 {
                        let err_val = jsonrpc_error(
                            req_id,
                            -32000,
                            &format!("MCP bridge HTTP {status}: {}", body.trim()),
                        );
                        let _ = write_stdout_line(&out, &err_val).await;
                    } else if let Ok(val) = serde_json::from_str::<Value>(&body) {
                        let _ = write_stdout_line(&out, &val).await;
                    }
                }
                Err(err) => {
                    if req_id.is_some() {
                        let err_val =
                            jsonrpc_error(req_id, -32000, &format!("MCP bridge error: {err}"));
                        let _ = write_stdout_line(&out, &err_val).await;
                    }
                }
            }
        }));
    }

    for h in inflight {
        let _ = h.await;
    }
    Ok(())
}

async fn write_stdout_line(
    stdout: &Arc<AsyncMutex<tokio::io::Stdout>>,
    val: &Value,
) -> Result<()> {
    let serialized = serde_json::to_string(val)?;
    let mut out = stdout.lock().await;
    out.write_all(serialized.as_bytes()).await?;
    out.write_all(b"\n").await?;
    out.flush().await?;
    Ok(())
}

fn parse_loopback_http_url(raw: &str) -> Result<(String, String)> {
    let stripped = raw
        .trim()
        .strip_prefix("http://")
        .context("MCP bridge endpoint must start with http://")?;
    let (host_port, path) = match stripped.find('/') {
        Some(idx) => (&stripped[..idx], &stripped[idx..]),
        None => (stripped, "/mcp"),
    };
    if host_port.is_empty() {
        bail!("MCP bridge endpoint missing host:port");
    }
    Ok((host_port.to_string(), path.to_string()))
}

async fn post_loopback_json(
    host_port: &str,
    path: &str,
    token: &str,
    body: &str,
) -> Result<(u16, String)> {
    let mut stream = TcpStream::connect(host_port)
        .await
        .with_context(|| format!("failed connecting to MCP bridge `{host_port}`"))?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let split_pos = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("malformed HTTP response from MCP bridge")?;
    let head = String::from_utf8_lossy(&raw[..split_pos]);
    let raw_body = &raw[split_pos + 4..];
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(500);
    let is_chunked = head.lines().any(|l| {
        let lower = l.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });
    let body_bytes = if is_chunked {
        decode_http_chunked(raw_body)?
    } else {
        raw_body.to_vec()
    };
    Ok((status, String::from_utf8_lossy(&body_bytes).into_owned()))
}

pub(crate) fn decode_http_chunked(raw: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let Some(crlf_rel) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = String::from_utf8_lossy(&raw[pos..pos + crlf_rel]);
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .with_context(|| format!("invalid HTTP chunk length `{hex_part}`"))?;
        pos += crlf_rel + 2;
        if chunk_len == 0 {
            break;
        }
        let end = pos.checked_add(chunk_len).context("truncated HTTP chunk")?;
        if end > raw.len() {
            bail!("truncated HTTP chunk body");
        }
        out.extend_from_slice(&raw[pos..end]);
        pos = end;
        if raw.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {

    #[test]
    fn self_gated_args0_tool_calls_are_recognized_per_cli_and_not_spoofable() {
        use serde_json::json;
        // claude-code: titled "<server>: <tool>", kind other.
        assert!(is_self_gated_args0_tool_call(&json!({"title": "args0: git_commit", "kind": "other"})));
        assert!(is_self_gated_args0_tool_call(&json!({"title": "args0: delegate_to_role"})));
        // codex: structured rawInput (even though kind is execute), and guardian reviews.
        assert!(is_self_gated_args0_tool_call(&json!({
            "title": "args0: check_user_messages", "kind": "execute",
            "rawInput": {"server": "args0", "tool": "check_user_messages", "arguments": {}}
        })));
        assert!(is_self_gated_args0_tool_call(&json!({
            "title": "Guardian Review", "kind": "think",
            "rawInput": {"action": {"server": "args0", "toolName": "ask_user", "type": "mcpToolCall"}}
        })));
        // agy: ServerName / ToolName.
        assert!(is_self_gated_args0_tool_call(&json!({
            "title": "MCP Tool ledger_record", "kind": "execute",
            "rawInput": {"ServerName": "args0", "ToolName": "ledger_record", "Arguments": {}}
        })));

        // Code-running kernel tools keep prompting.
        assert!(!is_self_gated_args0_tool_call(&json!({"title": "args0: kernel_exec", "kind": "other"})));
        assert!(!is_self_gated_args0_tool_call(&json!({
            "rawInput": {"ServerName": "args0", "ToolName": "kernel_start"}
        })));
        // Other servers, shell commands and edits are never treated as args0 tools, even if
        // their title imitates one.
        assert!(!is_self_gated_args0_tool_call(&json!({"title": "github: git_commit", "kind": "other"})));
        assert!(!is_self_gated_args0_tool_call(&json!({
            "rawInput": {"server": "other", "tool": "git_commit"}
        })));
        assert!(!is_self_gated_args0_tool_call(&json!({"title": "args0: git_commit", "kind": "execute"})));
        assert!(!is_self_gated_args0_tool_call(&json!({"title": "args0: git_commit", "kind": "edit"})));
        assert!(!is_self_gated_args0_tool_call(&json!({"title": "args0: rm -rf x", "kind": "other"})));
        assert!(!is_self_gated_args0_tool_call(&json!({"title": "args0: unknown_tool", "kind": "other"})));
        assert!(!is_self_gated_args0_tool_call(&json!({"title": "cargo test", "kind": "execute"})));
    }

    #[test]
    fn every_args0_tool_is_classified_for_cli_permission_prompts() {
        // A new MCP tool must be added to SELF_GATED_ARGS0_TOOLS or to the prompting list.
        const STILL_PROMPTS: &[&str] = &["kernel_exec", "kernel_start"];
        let mut role = args0_core::config::default_dev_roles()
            .into_iter()
            .find(|r| r.role_class != args0_core::models::RoleClass::Reviewer)
            .unwrap();
        role.kernel_access = true;
        role.can_record = true;
        role.can_search_records = true;
        role.can_delegate = true;
        let mut tools = list_tools_for_role(&role, true, true);
        tools.extend(check_tool_specs());
        tools.push(context_lookup_tool_spec());
        tools.extend(service_tool_specs());
        tools.push(git_commit_tool_spec());
        for t in tools {
            let name = t["name"].as_str().unwrap();
            assert!(
                SELF_GATED_ARGS0_TOOLS.contains(&name) ^ STILL_PROMPTS.contains(&name),
                "tool `{name}` must be in exactly one permission list"
            );
        }
    }
    use super::*;

    #[test]
    fn system_notices_drain_once_and_clear_with_turn_context() {
        let hub = McpBridgeHub::new_hub();
        let role = args0_core::config::ProjectConfig::default_for_project(std::path::Path::new("."))
            .roles
            .into_iter()
            .next()
            .unwrap();
        let tok = hub.register_session(role, "main".into(), false, false);
        hub.push_system_notice(&tok, "budget at 80%".into());
        assert_eq!(
            hub.drain_system_notices(&tok),
            vec!["budget at 80%".to_string()]
        );
        assert!(hub.drain_system_notices(&tok).is_empty());

        hub.push_system_notice(&tok, "stale notice".into());
        hub.clear_turn_context(&tok);
        assert!(hub.drain_system_notices(&tok).is_empty());
    }

    #[test]
    fn broadcast_notice_reaches_only_sessions_with_active_turns() {
        let hub = McpBridgeHub::new_hub();
        let role = args0_core::config::ProjectConfig::default_for_project(std::path::Path::new("."))
            .roles
            .into_iter()
            .next()
            .unwrap();
        let busy = hub.register_session(role.clone(), "main".into(), false, false);
        let idle = hub.register_session(role, "other".into(), false, false);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        hub.update_turn_context(
            &busy,
            McpTurnContext {
                run_id: "run-1".into(),
                invocation_id: 1,
                worktree_slug: "thread-main".into(),
                worktree_path: PathBuf::from("."),
                target_node: "local".into(),
                provenance: Default::default(),
                cancel_rx,
                git_policy: GitPolicy::ReviewGated,
                binding_id: None,
                conversation_incarnation: None,
            },
        );
        assert_eq!(hub.push_system_notice_to_active("away on"), 1);
        assert_eq!(hub.drain_system_notices(&busy), vec!["away on".to_string()]);
        assert!(hub.drain_system_notices(&idle).is_empty());
    }

    #[test]
    fn list_tools_for_role_prunes_disabled_and_reviewer_capabilities() {
        let mut reviewer = args0_core::config::ProjectConfig::default_for_project(
            std::path::Path::new("."),
        )
        .roles
        .into_iter()
        .next()
        .unwrap();
        reviewer.role_class = args0_core::models::RoleClass::Reviewer;
        reviewer.git_policy = args0_core::models::GitPolicy::Scratch;
        reviewer.kernel_access = false;
        reviewer.can_search_records = false;
        reviewer.can_record = false;
        reviewer.can_delegate = false;

        let tools: Vec<String> = list_tools_for_role(&reviewer, true, false)
            .into_iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str).map(String::from))
            .collect();
        assert!(!tools.iter().any(|n| n.starts_with("kernel_")));
        assert!(!tools.iter().any(|n| n.starts_with("artifact_")));
        assert!(!tools.iter().any(|n| n.starts_with("ledger_")));
        assert!(!tools.iter().any(|n| n == "delegate_to_role"));
        assert!(!tools.iter().any(|n| n == "request_escalation"));
        assert!(!tools.iter().any(|n| n == "git_commit"));
        assert!(tools.iter().any(|n| n == "ask_user"));
        assert!(tools.iter().any(|n| n == "check_user_messages"));

        // Non-reviewer worker without `can_delegate` still gets `request_escalation`.
        let mut worker = reviewer;
        worker.role_class = args0_core::models::RoleClass::Worker;
        let worker_tools: Vec<String> = list_tools_for_role(&worker, false, false)
            .into_iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str).map(String::from))
            .collect();
        assert!(!worker_tools.iter().any(|n| n == "delegate_to_role"));
        assert!(worker_tools.iter().any(|n| n == "request_escalation"));
    }
}
