use crate::kernel::{KernelHostCtx, KernelManager};
use crate::mcp::{McpBridgeHub, RemoteMcpProxy};
use crate::runner::protocol::{
    detect_hardware_info, read_frame, verify_auth_token, write_frame, Hello, HelloAck,
    HubStreamFrame, RunnerDispatchOutcome, RunnerDispatchRequest, RunnerKernelOp,
    RunnerKernelReply, RunnerNodeStatus, RunnerRequest, RunnerResponse, RunnerStreamEvent,
    RunnerStreamFrame, RUNNER_CAP_TOOL_ISOLATION, RUNNER_PROTOCOL_VERSION,
};
use crate::state::{LiveSessionEntry, SessionPool, WorktreeLockPool};
use anyhow::{bail, Context, Result};
use args0_acp::client::{
    binary_exists, probe_availability, resolve_effective_command,
    resolve_provider_isolation_for_cwd, AcpSession, PermissionDecision, PermissionRequest,
};
use args0_acp::worktree::WorktreeManager;
use args0_core::config::ProjectConfig;
use args0_core::interaction::{QuestionPrompt, QuestionResponse};
use args0_core::models::{GitPolicy, SessionMode};
use chrono::Utc;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch, Mutex as AsyncMutex};
use uuid::Uuid;

pub struct RunnerDaemonState {
    pub node_name: String,
    pub project_root: PathBuf,
    pub data_dir: PathBuf,
    pub config: ProjectConfig,
    pub worktrees: WorktreeManager,
    pub sessions: Arc<SessionPool>,
    pub worktree_locks: Arc<WorktreeLockPool>,
    pub kernel: Arc<KernelManager>,
    pub mcp: Arc<McpBridgeHub>,
    pub auth_token: Option<String>,
    pub active_runs: Arc<AtomicUsize>,
    pub active_run_ids: Arc<Mutex<HashSet<String>>>,
}

impl RunnerDaemonState {
    pub fn new(
        node_name: String,
        project_root: PathBuf,
        data_dir: PathBuf,
        config: ProjectConfig,
        auth_token: Option<String>,
    ) -> Self {
        let worktrees = WorktreeManager::new(&project_root, data_dir.join("worktrees"));
        let mcp = McpBridgeHub::new_remote_runner();
        let sessions = Arc::new(SessionPool::with_mcp(Arc::downgrade(&mcp)));
        let worktree_locks = Arc::new(WorktreeLockPool::default());
        Self {
            node_name,
            project_root,
            data_dir,
            config,
            worktrees,
            sessions,
            worktree_locks,
            kernel: Arc::new(KernelManager::new()),
            mcp,
            auth_token: auth_token
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            active_runs: Arc::new(AtomicUsize::new(0)),
            active_run_ids: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    async fn delete_conversation(&self, id: &str, incarnation: Option<&str>) -> Result<()> {
        let target_owner = match incarnation.map(str::trim).filter(|s| !s.is_empty()) {
            Some(inc) => format!("{id}#{inc}"),
            None => id.to_owned(),
        };
        self.sessions.reset_conversation_sessions(&target_owner, None, None).await;
        for slug in self.worktrees.list_scratch_worktree_slugs() {
            let owned = || self.worktrees.scratch_owner(&slug)
                .is_some_and(|(owner, _)| owner == target_owner);
            if !owned() {
                continue;
            }
            let _lock = self.worktree_locks.acquire(&slug, &Uuid::new_v4().to_string(), None).await;
            if owned() {
                let path = self.worktrees.resolve_scratch_worktree_path(&slug)?;
                self.sessions.reset_sessions_for_worktree(&path).await;
                self.worktrees.cleanup_worktree(&path).await?;
                if path.exists() {
                    bail!("remote scratch directory still present: {slug}");
                }
                self.worktrees.clear_scratch_owner(&slug);
            }
        }
        let _ = self.worktrees.cleanup_staged_attachments_all_worktrees(id);
        Ok(())
    }

    fn kernel_ctx(&self) -> KernelHostCtx<'_> {
        KernelHostCtx {
            project_root: &self.project_root,
            data_dir: &self.data_dir,
            config: &self.config.kernel,
            worktrees: &self.worktrees,
            node_id: &self.node_name,
        }
    }
}

struct ActiveRunGuard {
    count: Arc<AtomicUsize>,
    ids: Arc<Mutex<HashSet<String>>>,
    run_id: String,
}

impl Drop for ActiveRunGuard {
    fn drop(&mut self) {
        self.ids.lock().unwrap().remove(&self.run_id);
        self.count.fetch_sub(1, Ordering::SeqCst);
    }
}

pub async fn serve_runner_tcp(state: Arc<RunnerDaemonState>, listener: TcpListener) -> Result<()> {
    loop {
        let (stream, peer) = listener.accept().await?;
        let _ = stream.set_nodelay(true);
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            let (reader, writer) = tokio::io::split(stream);
            if let Err(err) = handle_runner_connection(st, reader, writer).await {
                tracing::warn!(peer = %peer, error = %err, "Runner TCP connection ended with error");
            }
        });
    }
}

pub async fn serve_runner_stdio(state: Arc<RunnerDaemonState>) -> Result<()> {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    handle_runner_connection(state, stdin, stdout).await
}

pub async fn handle_runner_connection<R, W>(
    state: Arc<RunnerDaemonState>,
    mut reader: R,
    mut writer: W,
) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let Some(hello) = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        read_frame::<_, Hello>(&mut reader),
    )
    .await
    .context("runner handshake read timed out")??
    else {
        return Ok(());
    };

    if !verify_auth_token(state.auth_token.as_deref(), hello.auth_token.as_deref()) {
        let _ = write_frame(
            &mut writer,
            &HelloAck {
                ok: false,
                protocol_version: RUNNER_PROTOCOL_VERSION.to_string(),
                error: Some("unauthorized: invalid runner auth token".into()),
                node_name: Some(state.node_name.clone()),
                capabilities: Vec::new(),
            },
        )
        .await;
        return Ok(());
    }

    write_frame(
        &mut writer,
        &HelloAck {
            ok: true,
            protocol_version: RUNNER_PROTOCOL_VERSION.to_string(),
            error: None,
            node_name: Some(state.node_name.clone()),
            capabilities: vec![RUNNER_CAP_TOOL_ISOLATION.to_string()],
        },
    )
    .await?;

    loop {
        let Some(req) = read_frame::<_, RunnerRequest>(&mut reader).await? else {
            break;
        };
        match req {
            RunnerRequest::Probe => {
                let status = build_daemon_status(&state).await;
                write_frame(&mut writer, &RunnerResponse::Probe(status)).await?;
            }
            RunnerRequest::DeleteConversation { conversation_id, conversation_incarnation } => {
                let response = match state.delete_conversation(&conversation_id, conversation_incarnation.as_deref()).await {
                    Ok(()) => RunnerResponse::Ok,
                    Err(err) => RunnerResponse::Error { message: err.to_string() },
                };
                write_frame(&mut writer, &response).await?;
            }
            RunnerRequest::ResetSession {
                conversation_id,
                role,
                binding_id,
            } => {
                state
                    .sessions
                    .reset_all_incarnations(&conversation_id, Some(&role), binding_id.as_deref())
                    .await;
                write_frame(&mut writer, &RunnerResponse::Ok).await?;
            }
            RunnerRequest::ListWorktrees => {
                let resp = match state.worktrees.list_worktrees().await {
                    Ok(worktrees) => RunnerResponse::Worktrees { worktrees },
                    Err(err) => RunnerResponse::Error {
                        message: err.to_string(),
                    },
                };
                write_frame(&mut writer, &resp).await?;
            }
            RunnerRequest::WorktreeStatus {
                slug,
                allowed_paths,
                ignore_paths,
            } => {
                let resp = match state
                    .worktrees
                    .worktree_status(&slug, &allowed_paths, &ignore_paths)
                    .await
                {
                    Ok(detail) => RunnerResponse::WorktreeStatus(detail),
                    Err(err) => RunnerResponse::Error {
                        message: err.to_string(),
                    },
                };
                write_frame(&mut writer, &resp).await?;
            }
            RunnerRequest::KernelOp(op) => {
                let resp = match handle_kernel_op(&state, op).await {
                    Ok(reply) => RunnerResponse::KernelReply(reply),
                    Err(err) => RunnerResponse::Error {
                        message: err.to_string(),
                    },
                };
                write_frame(&mut writer, &resp).await?;
            }
            RunnerRequest::Dispatch(dispatch_req) => {
                handle_dispatch(&state, reader, writer, dispatch_req).await?;
                break;
            }
        }
    }

    Ok(())
}

async fn build_daemon_status(state: &RunnerDaemonState) -> RunnerNodeStatus {
    let wt_count = state
        .worktrees
        .list_worktrees()
        .await
        .map(|w| w.len())
        .unwrap_or(0);
    let (kernel_running, kernel_forks) = state.kernel.summary_snapshot();
    let active_runs = state.active_runs.load(Ordering::SeqCst);
    let active_run_ids: Vec<String> = state.active_run_ids.lock().unwrap().iter().cloned().collect();
    let hardware = detect_hardware_info().await;
    RunnerNodeStatus {
        id: state.node_name.clone(),
        name: state.node_name.clone(),
        online: true,
        is_local: false,
        latency_ms: Some(0),
        project_root: Some(state.project_root.to_string_lossy().into_owned()),
        hardware: Some(hardware),
        acp: Some(probe_availability(&state.config.acp)),
        worktree_count: wt_count,
        kernel_running,
        kernel_forks,
        active_runs,
        active_run_ids: Some(active_run_ids),
        error: None,
        checked_at: Utc::now().timestamp(),
    }
}

async fn handle_kernel_op(state: &RunnerDaemonState, op: RunnerKernelOp) -> Result<RunnerKernelReply> {
    let ctx = state.kernel_ctx();
    match op {
        RunnerKernelOp::Status => Ok(RunnerKernelReply::Status(
            state.kernel.status_with_ctx(&ctx).await,
        )),
        RunnerKernelOp::Start {
            python_bin,
            worktree,
        } => Ok(RunnerKernelReply::Status(
            state
                .kernel
                .start_with_ctx(&ctx, python_bin, worktree)
                .await?,
        )),
        RunnerKernelOp::Restart {
            python_bin,
            worktree,
        } => Ok(RunnerKernelReply::Status(
            state
                .kernel
                .restart_with_ctx(&ctx, python_bin, worktree)
                .await?,
        )),
        RunnerKernelOp::Stop => Ok(RunnerKernelReply::Status(
            state.kernel.stop_with_ctx(&ctx).await,
        )),
        RunnerKernelOp::Exec {
            fork_id,
            code,
            timeout_secs,
        } => Ok(RunnerKernelReply::Exec(
            state
                .kernel
                .exec_with_ctx(&ctx, fork_id, code, timeout_secs)
                .await?,
        )),
        RunnerKernelOp::CreateFork { label } => {
            let (fork, _) = state.kernel.create_fork_with_ctx(&ctx, label).await?;
            Ok(RunnerKernelReply::Fork(fork))
        }
        RunnerKernelOp::CloseFork { fork_id } => {
            let _ = state.kernel.close_fork_with_ctx(&ctx, &fork_id).await?;
            Ok(RunnerKernelReply::Ok)
        }
        RunnerKernelOp::PromoteBindings { fork_id, names } => {
            let (res, _) = state
                .kernel
                .promote_bindings_with_ctx(&ctx, &fork_id, names)
                .await?;
            Ok(RunnerKernelReply::Promote(res))
        }
        RunnerKernelOp::InspectBinding { fork_id, name } => Ok(RunnerKernelReply::Inspect(
            state
                .kernel
                .inspect_binding_with_ctx(fork_id.as_deref(), &name)
                .await?,
        )),
        RunnerKernelOp::MarkCellRecorded {
            cell_id,
            message_id,
        } => {
            state.kernel.set_cell_message_id(&cell_id, message_id).await;
            Ok(RunnerKernelReply::Ok)
        }
    }
}

async fn handle_dispatch<R, W>(
    state: &RunnerDaemonState,
    mut reader: R,
    writer: W,
    req: RunnerDispatchRequest,
) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    state.active_runs.fetch_add(1, Ordering::SeqCst);
    state.active_run_ids.lock().unwrap().insert(req.run_id.clone());
    let _active_guard = ActiveRunGuard {
        count: Arc::clone(&state.active_runs),
        ids: Arc::clone(&state.active_run_ids),
        run_id: req.run_id.clone(),
    };
    let writer_arc = Arc::new(AsyncMutex::new(writer));

    let outcome_res = execute_daemon_dispatch(state, &mut reader, &writer_arc, req).await;
    let frame = match outcome_res {
        Ok(outcome) => RunnerStreamFrame::Finished(outcome),
        Err(err) => RunnerStreamFrame::Error {
            message: err.to_string(),
        },
    };
    let mut w = writer_arc.lock().await;
    write_frame(&mut *w, &frame).await
}

async fn execute_daemon_dispatch<R, W>(
    state: &RunnerDaemonState,
    reader: &mut R,
    writer_arc: &Arc<AsyncMutex<W>>,
    req: RunnerDispatchRequest,
) -> Result<RunnerDispatchOutcome>
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send + 'static,
{
    // The hub computes the slug (deterministic `scratch_worktree_slug` for Scratch roles),
    // so hub and runner agree on worktree identity and Fresh -> Continue can resume.
    let effective_slug = req.wt_slug.clone();
    let session_conv_key = match req.conversation_incarnation.as_deref() {
        Some(inc) if !inc.is_empty() => format!("{}#{inc}", req.conversation_id),
        _ => req.conversation_id.clone(),
    };
    if req.role.git_policy == GitPolicy::Scratch
        && effective_slug != args0_acp::worktree::scratch_worktree_slug(&req.conversation_id, &req.role.name)
    {
        bail!("invalid remote scratch slug {effective_slug}");
    }

    // Lock order (matches local dispatch): worktree lock, then session reset / slot.
    let mut _wt_lock = Some(if req.role.git_policy == GitPolicy::Scratch {
        state
            .worktree_locks
            .acquire(&effective_slug, &req.run_id, req.parent_run_id.as_deref())
            .await
    } else {
        let kind = if req.read_only {
            crate::state::WorktreeLeaseKind::ReadOnly
        } else {
            crate::state::WorktreeLeaseKind::ExclusiveWrite {
                carved_to_children: Vec::new(),
            }
        };
        state
            .worktree_locks
            .acquire_lease(
                &effective_slug,
                &req.run_id,
                req.parent_run_id.as_deref(),
                &req.role.name,
                false,
                0,
                kind,
                None,
                None,
                |_| {},
            )
            .await
            .map_err(|e| anyhow::anyhow!("remote worktree lease failed: {e}"))?
    });

    let binding_id = req
        .binding_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();
    let req_config_sig = req.role.materialized_config_signature_with_isolation(
        &req.role.default_binding(),
        &req.tool_isolation,
    );

    let fresh = req.effective_mode == SessionMode::Fresh;
    if fresh {
        state.sessions.reset_session(&session_conv_key, &req.role.name, None).await;
    }
    if req.role.git_policy == GitPolicy::Scratch {
        if let Some((owner, role)) = state.worktrees.scratch_owner(&effective_slug) {
            if !(owner == req.conversation_id || owner.starts_with(&format!("{}#", req.conversation_id)))
                || !role.eq_ignore_ascii_case(&req.role.name)
            {
                bail!("remote scratch ownership mismatch for {effective_slug}");
            }
            // A missed deletion must turn even Continue into a cold snapshot.
            let gen_matches = req.scratch_generation.is_none_or(|expected| {
                state.worktrees.scratch_owner_generation(&effective_slug) == Some(expected)
            });
            if fresh || owner != session_conv_key || !gen_matches {
                if owner != session_conv_key {
                    state.sessions.reset_session(&session_conv_key, &req.role.name, None).await;
                }
                state.sessions.reset_session(&owner, &req.role.name, None).await;
                if let Ok(path) = state.worktrees.resolve_scratch_worktree_path(&effective_slug) {
                    state.worktrees.cleanup_worktree(&path).await?;
                    if path.exists() {
                        bail!("remote scratch directory still present: {effective_slug}");
                    }
                    state.worktrees.clear_scratch_owner(&effective_slug);
                }
            }
        }
    }

    // Serialize turns on the same (conversation, role, binding) session; Fresh turns park
    // their session here too so a later Continue can resume it.
    let mut slot_guard = {
        let slot = state
            .sessions
            .slot(&session_conv_key, &req.role.name, &binding_id);
        Some(slot.lock_owned().await)
    };

    let reused_scratch = if req.role.git_policy == GitPolicy::Scratch
        && req.effective_mode == SessionMode::Continue
    {
        state
            .worktrees
            .reuse_existing_scratch(&effective_slug, &session_conv_key, &req.role.name, req.scratch_generation)
            .await?
    } else {
        None
    };

    let _prepare_lock = state.worktree_locks.prepare_lock(&effective_slug).await;
    let wt = if let Some(existing) = reused_scratch {
        Ok(existing)
    } else if req.role.git_policy == GitPolicy::Scratch {
        if let Some(ref src) = req.scratch_source_worktree {
            state
                .worktrees
                .prepare_scratch_from_worktree(&effective_slug, src)
                .await
        } else {
            state
                .worktrees
                .prepare_worktree(&effective_slug, &req.role.git_policy)
                .await
        }
    } else {
        state
            .worktrees
            .prepare_worktree(&effective_slug, &req.role.git_policy)
            .await
    }
    .with_context(|| format!("failed preparing remote worktree `{effective_slug}`"))?;

    if req.role.git_policy == GitPolicy::Scratch && wt.freshly_created {
        let recorded = match req.scratch_generation {
            Some(generation) => state.worktrees.record_scratch_owner_with_generation(
                &wt.slug, &session_conv_key, &req.role.name, generation,
            ),
            None => state.worktrees.record_scratch_owner(&wt.slug, &session_conv_key, &req.role.name),
        };
        if let Err(err) = recorded {
            let _ = state.worktrees.cleanup_worktree(&wt.path).await;
            return Err(err.context("failed recording remote scratch owner"));
        }
    }

    let mut expanded_env = args0_core::config::expand_worktree_env(
        &state.config.worktree.env,
        &state.project_root,
        &state.data_dir,
        &wt.path,
        &wt.slug,
    );
    expanded_env
        .entry("GIT_OPTIONAL_LOCKS".to_string())
        .or_insert_with(|| "0".to_string());
    if let Some(target_dir) = expanded_env.get("CARGO_TARGET_DIR") {
        let p = std::path::Path::new(target_dir);
        if p.starts_with(&state.data_dir) {
            let _ = std::fs::create_dir_all(p);
        }
    }
    if let Err(err) = state
        .worktrees
        .hydrate_worktree(&wt, &state.config.worktree, &expanded_env)
        .await
    {
        if wt.ephemeral && wt.freshly_created {
            let _ = state.worktrees.cleanup_worktree(&wt.path).await;
        }
        return Err(err.context(format!("failed hydrating remote worktree `{effective_slug}`")));
    }
    drop(_prepare_lock);

    let before_tree = if wt.is_git {
        state.worktrees.snapshot_tree(&wt.path).await.ok()
    } else {
        None
    };

    let remote_spec = resolve_effective_command(&state.config.acp, &req.role.provider);
    let spec_choice = match (remote_spec, req.command_fallback.clone()) {
        (Some(rs), Some(fb)) => {
            if binary_exists(&rs.program) {
                Some(rs)
            } else if binary_exists(&fb.program) {
                Some(fb)
            } else {
                Some(rs)
            }
        }
        (Some(rs), None) => Some(rs),
        (None, fb) => fb,
    };
    let mut spec = match spec_choice {
        Some(s) => s,
        None => {
            if wt.ephemeral && wt.freshly_created {
                let _ = state.worktrees.cleanup_worktree(&wt.path).await;
            }
            bail!(
                "No ACP command configured for provider `{}` on runner `{}`",
                req.role.provider.as_str(),
                state.node_name
            );
        }
    };

    if !binary_exists(&spec.program) {
        if wt.ephemeral && wt.freshly_created {
            let _ = state.worktrees.cleanup_worktree(&wt.path).await;
        }
        bail!(
            "ACP binary `{}` for @{} ({}) was not found on runner `{}`",
            spec.program,
            req.role.name,
            req.role.provider.as_str(),
            state.node_name
        );
    }

    for (k, v) in expanded_env {
        spec.env.entry(k).or_insert(v);
    }

    let (mut session, reused_live_session, mcp_token, prev_turn_count) =
        if req.effective_mode == SessionMode::Continue {
            let existing = slot_guard.as_mut().and_then(|g| g.take());
            if let Some(mut live) = existing {
                let mcp_matches = if req.mcp_enabled {
                    live.mcp_session_token.is_some()
                        && live.kernel_enabled == req.kernel_enabled
                        && live.artifacts_enabled == req.artifacts_enabled
                } else {
                    live.mcp_session_token.is_none()
                };
                if !(req.role.git_policy == GitPolicy::Scratch && wt.freshly_created)
                    && live.session.is_alive()
                    && live.worktree_path == wt.path
                    && live.config_signature == req_config_sig
                    && live.command == spec
                    && mcp_matches
                {
                    (live.session, true, live.mcp_session_token, live.turn_count)
                } else {
                    if let Some(ref old_tok) = live.mcp_session_token {
                        state.mcp.unregister_session(old_tok);
                    }
                    live.session.close_session().await;
                    let _ = live.session.shutdown().await;
                    let (sess, tok) =
                        spawn_daemon_acp_session(state, &req, &spec, &wt.path).await?;
                    (sess, false, tok, 0)
                }
            } else {
                let (sess, tok) = spawn_daemon_acp_session(state, &req, &spec, &wt.path).await?;
                (sess, false, tok, 0)
            }
        } else {
            let (sess, tok) = spawn_daemon_acp_session(state, &req, &spec, &wt.path).await?;
            (sess, false, tok, 0)
        };

    let prompt_text = if reused_live_session {
        req.packet.user_prompt.clone()
    } else if req.effective_mode == SessionMode::Continue {
        req.packet.render_prompt(true, &req.packet.history_turns)
    } else {
        req.packet.render_prompt(true, &[])
    };

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let pending_perms: Arc<Mutex<HashMap<String, oneshot::Sender<PermissionDecision>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let pending_questions: Arc<Mutex<HashMap<String, oneshot::Sender<QuestionResponse>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let pending_mcp_calls: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    if let Some(ref tok) = mcp_token {
        let w_arc = Arc::clone(writer_arc);
        let calls_map = Arc::clone(&pending_mcp_calls);
        let wt_str = wt.path.to_string_lossy().into_owned();
        let wt_locks = Arc::clone(&state.worktree_locks);
        let wt_slug_lock = wt.slug.clone();
        let run_id_lock = req.run_id.clone();
        let is_non_scratch = req.role.git_policy != GitPolicy::Scratch;
        let proxy: RemoteMcpProxy = Arc::new(move |tool_name, arguments| {
            let w_arc = Arc::clone(&w_arc);
            let calls = Arc::clone(&calls_map);
            let wt_path = wt_str.clone();
            let wt_locks = Arc::clone(&wt_locks);
            let wt_slug_lock = wt_slug_lock.clone();
            let run_id_lock = run_id_lock.clone();
            Box::pin(async move {
                let yield_guard = if is_non_scratch && tool_name == "delegate_to_role" {
                    wt_locks.yield_for_child(&wt_slug_lock, &run_id_lock)
                } else {
                    None
                };
                let call_id = Uuid::new_v4().to_string();
                let (tx, rx) = oneshot::channel();
                calls.lock().unwrap().insert(call_id.clone(), tx);
                let send_ok = {
                    let mut w = w_arc.lock().await;
                    write_frame(
                        &mut *w,
                        &RunnerStreamFrame::McpToolCall {
                            call_id: call_id.clone(),
                            tool_name,
                            arguments,
                            worktree_path: wt_path,
                        },
                    )
                    .await
                    .is_ok()
                };
                if !send_ok {
                    calls.lock().unwrap().remove(&call_id);
                    return serde_json::json!({"error": "failed forwarding MCP tool call to Hub"});
                }
                let res = match rx.await {
                    Ok(val) => val,
                    Err(_) => {
                        calls.lock().unwrap().remove(&call_id);
                        serde_json::json!({"error": "MCP tool call cancelled"})
                    }
                };
                if let Some(yg) = yield_guard {
                    yg.resume().await;
                }
                res
            })
        });
        state.mcp.attach_remote_proxy(tok, proxy);
    }

    // Pump ACP events to Hub sequentially before Finished is sent.
    let (evt_tx, mut evt_rx) = mpsc::unbounded_channel::<RunnerStreamEvent>();
    let writer_evt = Arc::clone(writer_arc);
    let evt_forwarder = tokio::spawn(async move {
        while let Some(ev) = evt_rx.recv().await {
            let mut w = writer_evt.lock().await;
            if write_frame(&mut *w, &RunnerStreamFrame::Event { event: ev })
                .await
                .is_err()
            {
                break;
            }
        }
    });

    // Concurrently pump incoming Hub frames (permission/question responses, MCP tool results & cancel) while prompt runs.
    let pending_for_reader = Arc::clone(&pending_perms);
    let pending_q_for_reader = Arc::clone(&pending_questions);
    let cancel_for_reader = cancel_tx.clone();
    let prompt_res = {
        let prompt_future = session.prompt_with_callbacks(
            &prompt_text,
            cancel_rx,
            |evt| {
                if let Some(se) = RunnerStreamEvent::from_acp_event(evt) {
                    let _ = evt_tx.send(se);
                }
            },
            |perm_req| {
                let w_arc = Arc::clone(writer_arc);
                let pending = Arc::clone(&pending_for_reader);
                let auto_approve = req.auto_approve;
                async move {
                    resolve_remote_permission(w_arc, pending, auto_approve, perm_req).await
                }
            },
            |q_prompt| {
                let w_arc = Arc::clone(writer_arc);
                let pending = Arc::clone(&pending_q_for_reader);
                async move { resolve_remote_question(w_arc, pending, q_prompt).await }
            },
        );

        tokio::pin!(prompt_future);
        let mut hub_closed = false;
        loop {
            tokio::select! {
                res = &mut prompt_future => break res,
                frame_res = read_frame::<_, HubStreamFrame>(reader), if !hub_closed => {
                    match frame_res {
                        Ok(Some(HubStreamFrame::PermissionResponse { request_id, decision })) => {
                            if let Some(tx) = pending_perms.lock().unwrap().remove(&request_id) {
                                let _ = tx.send(decision);
                            }
                        }
                        Ok(Some(HubStreamFrame::QuestionResponse { request_id, response })) => {
                            if let Some(tx) = pending_questions.lock().unwrap().remove(&request_id) {
                                let _ = tx.send(response);
                            }
                        }
                        Ok(Some(HubStreamFrame::McpToolResult { call_id, result })) => {
                            if let Some(tx) = pending_mcp_calls.lock().unwrap().remove(&call_id) {
                                let _ = tx.send(result);
                            }
                        }
                        Ok(Some(HubStreamFrame::Cancel)) => {
                            let _ = cancel_for_reader.send(true);
                            pending_questions.lock().unwrap().clear();
                            pending_mcp_calls.lock().unwrap().clear();
                        }
                        Ok(None) | Err(_) => {
                            hub_closed = true;
                            let _ = cancel_for_reader.send(true);
                            pending_questions.lock().unwrap().clear();
                            pending_mcp_calls.lock().unwrap().clear();
                        }
                    }
                }
            }
        }
    };

    if let Some(ref tok) = mcp_token {
        state.mcp.clear_turn_context(tok);
    }

    drop(evt_tx);
    let _ = evt_forwarder.await;

    let (full_text, stop_reason, usage, error_str) = match prompt_res {
        Ok(outcome) => {
            let cancelled = outcome.stop_reason == "cancelled";
            if !cancelled && prev_turn_count == 0 {
                let first_input_tokens = outcome.usage.as_ref().map(|u| u.input_tokens).unwrap_or(0);
                let first_cache_read_tokens = outcome
                    .usage
                    .as_ref()
                    .map(|u| u.cache_read_tokens)
                    .unwrap_or(0);
                let first_cache_creation_tokens = outcome
                    .usage
                    .as_ref()
                    .map(|u| u.cache_creation_tokens)
                    .unwrap_or(0);
                tracing::info!(
                    role = %req.role.name,
                    provider = req.role.provider.as_str(),
                    tool_isolation_mode = req.tool_isolation.mode.as_str(),
                    input_tokens = first_input_tokens,
                    cache_read_tokens = first_cache_read_tokens,
                    cache_creation_tokens = first_cache_creation_tokens,
                    "Remote first-turn baseline token usage"
                );
            }
            if !cancelled && session.is_alive() {
                if let Some(guard) = slot_guard.as_mut() {
                    let last_input_tokens = outcome.usage.as_ref().map(|u| u.input_tokens).unwrap_or(0);
                    let last_cached_tokens = outcome.usage.as_ref().map(|u| u.cached_tokens).unwrap_or(0);
                    let current_thinking_level = session.current_thinking_level();
                    let finished_at_ms = chrono::Utc::now().timestamp_millis();
                    **guard = Some(LiveSessionEntry {
                        conversation_incarnation: req.conversation_incarnation.clone().unwrap_or_default(),
                        session,
                        binding_id: binding_id.clone(),
                        provider: req.role.provider.as_str().to_string(),
                        config_signature: req_config_sig.clone(),
                        command: spec.clone(),
                        worktree_path: wt.path.clone(),
                        sent_ref_hashes: HashMap::new(),
                        last_cache_prefix_hash: None,
                        mcp_session_token: mcp_token,
                        kernel_enabled: req.kernel_enabled,
                        artifacts_enabled: req.artifacts_enabled,
                        last_used_at_ms: finished_at_ms,
                        last_turn_finished_at_ms: finished_at_ms,
                        last_input_tokens,
                        last_cached_tokens,
                        turn_count: prev_turn_count.saturating_add(1),
                        current_thinking_level,
                        last_turn_stepped_down: false,
                        last_slice_id: None,
                        // Remote runner turns don't record cold resumes.
                        pending_long_tool_rotation: false,
                    });
                } else {
                    if let Some(ref tok) = mcp_token {
                        state.mcp.unregister_session(tok);
                    }
                    session.close_session().await;
                    let _ = session.shutdown().await;
                }
            } else {
                if let Some(ref tok) = mcp_token {
                    state.mcp.unregister_session(tok);
                }
                session.close_session().await;
                let _ = session.shutdown().await;
            }
            let text = if cancelled {
                if outcome.full_text.trim().is_empty() {
                    "[Cancelled]".to_string()
                } else {
                    format!("{}\n\n[Cancelled]", outcome.full_text.trim_end())
                }
            } else {
                outcome.full_text
            };
            (text, outcome.stop_reason, outcome.usage, None)
        }
        Err(err) => {
            if let Some(ref tok) = mcp_token {
                state.mcp.unregister_session(tok);
            }
            session.close_session().await;
            let _ = session.shutdown().await;
            (
                format!("[ACP Error] {err}"),
                "error".to_string(),
                None,
                Some(err.to_string()),
            )
        }
    };

    if let Some(ref mut g) = _wt_lock {
        g.mark_finalized();
    }
    let turn_diff = if wt.is_git {
        if let Some(ref from_tree) = before_tree {
            match state.worktrees.snapshot_tree(&wt.path).await {
                Ok(to_tree) => state
                    .worktrees
                    .diff_trees_filtered(
                        &wt.path,
                        from_tree,
                        &to_tree,
                        wt.base_commit.clone(),
                        &state.config.ignore_paths,
                    )
                    .await
                    .ok(),
                Err(_) => None,
            }
        } else {
            None
        }
    } else {
        None
    };

    // Scratch snapshots stay parked for Continue / follow-ups; the next Fresh turn rotates them.

    Ok(RunnerDispatchOutcome {
        full_text,
        stop_reason,
        usage,
        turn_diff,
        worktree_slug: wt.slug,
        base_commit: wt.base_commit,
        error: error_str,
        reused_live_session,
    })
}

async fn resolve_remote_permission<W: AsyncWrite + Unpin>(
    writer_arc: Arc<AsyncMutex<W>>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<PermissionDecision>>>>,
    auto_approve: bool,
    req: PermissionRequest,
) -> PermissionDecision {
    if auto_approve {
        if let Some(opt) = req
            .options
            .iter()
            .find(|o| o.kind == "allow_once" || o.kind == "allow_always")
            .or_else(|| req.options.first())
        {
            return PermissionDecision::Selected {
                option_id: opt.option_id.clone(),
            };
        }
        return PermissionDecision::Cancelled;
    }

    let request_id = Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    pending.lock().unwrap().insert(request_id.clone(), tx);

    let send_ok = {
        let mut w = writer_arc.lock().await;
        write_frame(
            &mut *w,
            &RunnerStreamFrame::PermissionRequest {
                request_id: request_id.clone(),
                request: req,
            },
        )
        .await
        .is_ok()
    };

    if !send_ok {
        pending.lock().unwrap().remove(&request_id);
        return PermissionDecision::Cancelled;
    }

    match rx.await {
        Ok(decision) => decision,
        Err(_) => {
            pending.lock().unwrap().remove(&request_id);
            PermissionDecision::Cancelled
        }
    }
}

async fn spawn_daemon_acp_session(
    state: &RunnerDaemonState,
    req: &RunnerDispatchRequest,
    spec: &args0_core::config::AcpCommandSpec,
    wt_path: &std::path::Path,
) -> Result<(AcpSession, Option<String>)> {
    let iso = resolve_provider_isolation_for_cwd(
        &req.role.provider,
        spec,
        &req.tool_isolation,
        Some(wt_path),
    );
    tracing::debug!(
        role = %req.role.name,
        provider = req.role.provider.as_str(),
        tool_isolation_mode = req.tool_isolation.mode.as_str(),
        extra_args = iso.extra_args.len(),
        has_session_meta = iso.session_meta.is_some(),
        "Spawning remote ACP session with tool isolation"
    );
    let mut sess = AcpSession::spawn_with_extra_args(spec, wt_path, &iso.extra_args).await?;
    sess.initialize().await?;
    let mut mcp_token = None;
    let mcp_servers = if req.mcp_enabled {
        let tok = state.mcp.register_session(
            req.role.clone(),
            req.conversation_id.clone(),
            req.kernel_enabled,
            req.artifacts_enabled,
        );
        let spec = state
            .mcp
            .build_mcp_server_spec(&tok, req.mcp_transport, sess.supports_http_mcp())
            .await?;
        mcp_token = Some(tok);
        vec![spec]
    } else {
        Vec::new()
    };
    let mcp_servers = [mcp_servers, iso.mcp_servers.clone()].concat();

    if let Err(err) = sess
        .new_session_with_mcp_and_meta(wt_path, &mcp_servers, iso.session_meta.as_ref())
        .await
    {
        if let Some(ref tok) = mcp_token {
            state.mcp.unregister_session(tok);
        }
        return Err(err);
    }
    let _ = sess.apply_role_config(&req.role).await;
    Ok((sess, mcp_token))
}

async fn resolve_remote_question<W: AsyncWrite + Unpin>(
    writer_arc: Arc<AsyncMutex<W>>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<QuestionResponse>>>>,
    prompt: QuestionPrompt,
) -> QuestionResponse {
    let request_id = Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    pending.lock().unwrap().insert(request_id.clone(), tx);

    let send_ok = {
        let mut w = writer_arc.lock().await;
        write_frame(
            &mut *w,
            &RunnerStreamFrame::QuestionRequest {
                request_id: request_id.clone(),
                prompt,
            },
        )
        .await
        .is_ok()
    };

    if !send_ok {
        pending.lock().unwrap().remove(&request_id);
        return QuestionResponse::Cancelled;
    }

    match rx.await {
        Ok(resp) => resp,
        Err(_) => {
            pending.lock().unwrap().remove(&request_id);
            QuestionResponse::Cancelled
        }
    }
}
