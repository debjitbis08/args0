use crate::mcp::McpTurnContext;
use crate::runner::protocol::{RunnerDispatchRequest, RunnerStreamEvent};
use crate::runner::{McpToolCallback, PermissionCallback, QuestionCallback, RunnerNode};
use crate::state::{
    ActiveRunState, ActiveRunView, AppState, LiveSessionEntry, PendingPermissionEntry,
    PendingPermissionView, PendingQuestionEntry, PendingQuestionView, ToolCallState,
};
use args0_acp::client::{
    binary_exists, resolve_effective_command, AcpEvent, AcpSession, PermissionDecision,
    PermissionRequest, ProviderCatalog,
};
use args0_acp::worktree::{thread_worktree_slug, TurnDiff};
use args0_core::config::{expand_worktree_env, ProjectConfig};
use args0_core::interaction::{
    extract_delegation_blocks, extract_question_blocks, DelegationProvenance, QaInteractionRecord,
    QuestionPrompt, QuestionResponse,
};
use args0_core::models::{
    GitPolicy, Message, MessageKind, Role, RoleClass, SessionMode, TokenUsage, Turn, WorktreeScope,
};
use args0_core::optimizer::{OptimizationPipeline, OptimizationReport};
use args0_core::packet::{
    assemble_packet_with_options, ContextPacket, PacketAssembleOptions, WorktreeContext,
};
use args0_core::parser::parse_tokens;
use args0_core::policy::normalize_rel_path;
use args0_core::verdict::{extract_explicit_verdict, extract_ledger_entries, extract_verdict};
use args0_store::db::{SavedAgentSession, TokenLedgerEntry};
use chrono::Utc;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

const MAX_PROJECT_MEMORY_BYTES: usize = 24_576;

struct PendingPermCleanup {
    state: AppState,
    request_id: String,
    run_id: String,
}

impl Drop for PendingPermCleanup {
    fn drop(&mut self) {
        let removed = self
            .state
            .pending_permissions
            .lock()
            .unwrap()
            .remove(&self.request_id)
            .is_some();
        if removed {
            self.state.broadcast_json(&serde_json::json!({
                "type": "permission_resolved",
                "request_id": self.request_id,
                "run_id": self.run_id,
            }));
        }
    }
}

struct PendingQuestionCleanup {
    state: AppState,
    request_id: String,
    run_id: String,
}

impl Drop for PendingQuestionCleanup {
    fn drop(&mut self) {
        let removed = self
            .state
            .pending_questions
            .lock()
            .unwrap()
            .remove(&self.request_id)
            .is_some();
        if removed {
            self.state.broadcast_json(&serde_json::json!({
                "type": "question_resolved",
                "request_id": self.request_id,
                "run_id": self.run_id,
            }));
        }
    }
}

pub fn spawn_dispatch(
    state: AppState,
    conversation_id: String,
    content: String,
    mode_override: Option<SessionMode>,
    runner_override: Option<String>,
) {
    spawn_dispatch_with_roles(
        state,
        conversation_id,
        content,
        None,
        mode_override,
        runner_override,
    );
}

pub fn spawn_dispatch_with_roles(
    state: AppState,
    conversation_id: String,
    content: String,
    explicit_roles: Option<Vec<String>>,
    mode_override: Option<SessionMode>,
    runner_override: Option<String>,
) {
    let cfg = state.config_snapshot();
    let parsed = parse_tokens(&content);
    let mut explicit_target_roles: Vec<String> = Vec::new();
    if let Some(roles) = explicit_roles {
        for raw in roles {
            let cleaned = raw.trim().trim_start_matches('@').trim();
            if !cleaned.is_empty()
                && !explicit_target_roles
                    .iter()
                    .any(|r| r.eq_ignore_ascii_case(cleaned))
            {
                explicit_target_roles.push(cleaned.to_string());
            }
        }
    }
    let target_roles = if !explicit_target_roles.is_empty() {
        explicit_target_roles
    } else if parsed.roles.is_empty() {
        vec![cfg.default_role.clone()]
    } else {
        parsed.roles.clone()
    };

    let primary_role = target_roles.first().map(|s| s.as_str());
    let inv_msg = match state.store.insert_message(
        &conversation_id,
        MessageKind::Invocation,
        primary_role,
        &content,
        &parsed.refs,
        None,
        None,
        None,
        &HashMap::new(),
    ) {
        Ok(m) => m,
        Err(err) => {
            tracing::error!(error = %err, "Failed persisting invocation message");
            return;
        }
    };

    state.broadcast_json(&serde_json::json!({
        "type": "message",
        "message": inv_msg,
    }));

    for role_name in target_roles {
        if let Some(role) = cfg
            .roles
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case(&role_name))
            .cloned()
        {
            let st = state.clone();
            let conv = conversation_id.clone();
            let text = content.clone();
            let refs = parsed.refs.clone();
            let mode = mode_override.clone();
            let runner = runner_override.clone();
            let inv_id = inv_msg.id;
            tokio::spawn(async move {
                run_role_dispatch(st, conv, inv_id, role, text, refs, mode, runner).await;
            });
        } else {
            let valid_roles: Vec<String> = cfg.roles.iter().map(|r| format!("@{}", r.name)).collect();
            let err_text = format!(
                "Unknown role `@{role_name}`. Configured roles: {}",
                valid_roles.join(", ")
            );
            let mut meta = HashMap::new();
            meta.insert("error".into(), Value::Bool(true));
            meta.insert("invocation_id".into(), Value::from(inv_msg.id));
            if let Ok(err_msg) = state.store.insert_message(
                &conversation_id,
                MessageKind::Result,
                Some(&role_name),
                &err_text,
                &parsed.refs,
                None,
                None,
                None,
                &meta,
            ) {
                state.broadcast_json(&serde_json::json!({
                    "type": "message",
                    "message": err_msg,
                }));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_role_dispatch(
    state: AppState,
    conversation_id: String,
    invocation_id: i64,
    role: Role,
    content: String,
    refs: Vec<i64>,
    mode_override: Option<SessionMode>,
    runner_override: Option<String>,
) -> Option<Message> {
    run_role_dispatch_with_provenance(
        state,
        conversation_id,
        invocation_id,
        role,
        content,
        refs,
        mode_override,
        runner_override,
        DelegationProvenance::default(),
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub fn run_role_dispatch_with_provenance(
    state: AppState,
    conversation_id: String,
    invocation_id: i64,
    role: Role,
    content: String,
    refs: Vec<i64>,
    mode_override: Option<SessionMode>,
    runner_override: Option<String>,
    provenance: DelegationProvenance,
    run_id_override: Option<String>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Message>> + Send>> {
    Box::pin(async move {
    let cfg = state.config_snapshot();
    let is_delegated = provenance.delegation_depth > 0;
    let cold_reviewer_enforced =
        is_delegated && (role.role_class == RoleClass::Reviewer || role.default_mode == SessionMode::Fresh);
    let effective_mode = if cold_reviewer_enforced {
        SessionMode::Fresh
    } else {
        mode_override.unwrap_or_else(|| role.default_mode.clone())
    };
    let run_id = run_id_override.unwrap_or_else(|| Uuid::new_v4().to_string());
    let effective_chain_id = provenance
        .chain_id
        .clone()
        .unwrap_or_else(|| run_id.clone());
    let mut effective_provenance = provenance.clone();
    effective_provenance.chain_id = Some(effective_chain_id.clone());
    let run8 = &run_id[..8.min(run_id.len())];

    let target_node = runner_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            role.runner_node
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(|s| {
            if s.eq_ignore_ascii_case("local") {
                "local"
            } else {
                s
            }
        })
        .unwrap_or("local")
        .to_string();

    let effective_scope = role.effective_worktree_scope(cfg.worktree_scope);
    let wt_slug = match role.git_policy {
        GitPolicy::Scratch => format!("scratch-{run8}"),
        GitPolicy::WorkspaceRepo => "workspace-repo".to_string(),
        GitPolicy::ReviewGated | GitPolicy::BranchAuto => match effective_scope {
            WorktreeScope::Thread => thread_worktree_slug(&conversation_id),
            WorktreeScope::Role => {
                if effective_mode == SessionMode::Continue {
                    format!("{}-{}", conversation_id, role.name.to_ascii_lowercase())
                } else {
                    format!(
                        "{}-{}-{}",
                        conversation_id,
                        role.name.to_ascii_lowercase(),
                        run8
                    )
                }
            }
        },
    };

    if target_node != "local" {
        return run_remote_dispatch(
            &state,
            &cfg,
            &conversation_id,
            invocation_id,
            &role,
            effective_scope,
            &content,
            &refs,
            &effective_mode,
            &run_id,
            &wt_slug,
            &target_node,
            &effective_provenance,
            cold_reviewer_enforced,
        )
        .await;
    }

    // Lock order: acquire per-worktree lock BEFORE per-(conversation, role) session slot.
    let _wt_lock = if role.git_policy != GitPolicy::Scratch {
        Some(
            state
                .worktree_locks
                .acquire(&wt_slug, &run_id, effective_provenance.parent_run_id.as_deref())
                .await,
        )
    } else {
        None
    };

    // Serialize turns targeting the same persistent `Continue` (conversation, role) session.
    let mut slot_guard = if effective_mode == SessionMode::Continue {
        let slot = state.sessions.slot(&conversation_id, &role.name);
        Some(slot.lock_owned().await)
    } else {
        None
    };

    let wt_res = if role.git_policy == GitPolicy::Scratch {
        if let Some(src_slug) = resolve_scratch_source_worktree(&state, &conversation_id, &refs) {
            state
                .worktrees
                .prepare_scratch_from_worktree(&wt_slug, &src_slug)
                .await
        } else {
            state
                .worktrees
                .prepare_worktree(&wt_slug, &role.git_policy)
                .await
        }
    } else {
        state
            .worktrees
            .prepare_worktree(&wt_slug, &role.git_policy)
            .await
    };

    let wt = match wt_res {
        Ok(h) => h,
        Err(err) => {
            return persist_failure_message(
                &state,
                &conversation_id,
                invocation_id,
                &role,
                &effective_mode,
                &run_id,
                &wt_slug,
                "local",
                &refs,
                &effective_provenance,
                cold_reviewer_enforced,
                format!("Failed preparing worktree `{wt_slug}`: {err}"),
            );
        }
    };

    let expanded_env = expand_worktree_env(
        &cfg.worktree.env,
        &state.project_root,
        &state.data_dir,
        &wt.path,
        &wt.slug,
    );
    if let Some(target_dir) = expanded_env.get("CARGO_TARGET_DIR") {
        let p = Path::new(target_dir);
        if p.starts_with(&state.data_dir) {
            let _ = std::fs::create_dir_all(p);
        }
    }
    if let Err(err) = state
        .worktrees
        .hydrate_worktree(&wt, &cfg.worktree, &expanded_env)
        .await
    {
        if wt.ephemeral {
            let closing = crate::services::close_worktree(&state, &wt.slug).await;
            if closing.ready_for_removal(&wt.slug) {
                let _ = state.worktrees.cleanup_worktree(&wt.path).await;
            }
        }
        return persist_failure_message(
            &state,
            &conversation_id,
            invocation_id,
            &role,
            &effective_mode,
            &run_id,
            &wt.slug,
            "local",
            &refs,
            &effective_provenance,
            cold_reviewer_enforced,
            format!("Failed hydrating worktree `{}`: {err}", wt.slug),
        );
    }

    let before_tree = if wt.is_git {
        match state.worktrees.snapshot_tree(&wt.path).await {
            Ok(tree) => Some(tree),
            Err(err) => {
                tracing::warn!(worktree = %wt.slug, error = %err, "Failed snapshotting pre-turn worktree");
                None
            }
        }
    } else {
        None
    };

    let Some(mut spec) = resolve_effective_command(&cfg.acp, &role.provider) else {
        if wt.ephemeral {
            let closing = crate::services::close_worktree(&state, &wt.slug).await;
            if closing.ready_for_removal(&wt.slug) {
                let _ = state.worktrees.cleanup_worktree(&wt.path).await;
            }
        }
        return persist_failure_message(
            &state,
            &conversation_id,
            invocation_id,
            &role,
            &effective_mode,
            &run_id,
            &wt.slug,
            "local",
            &refs,
            &effective_provenance,
            cold_reviewer_enforced,
            format!(
                "No ACP command configured for provider `{}` in `.args0/config.toml`.",
                role.provider.as_str()
            ),
        );
    };

    for (k, v) in expanded_env {
        spec.env.entry(k).or_insert(v);
    }

    if !binary_exists(&spec.program) {
        if wt.ephemeral {
            let closing = crate::services::close_worktree(&state, &wt.slug).await;
            if closing.ready_for_removal(&wt.slug) {
                let _ = state.worktrees.cleanup_worktree(&wt.path).await;
            }
        }
        return persist_failure_message(
            &state,
            &conversation_id,
            invocation_id,
            &role,
            &effective_mode,
            &run_id,
            &wt.slug,
            "local",
            &refs,
            &effective_provenance,
            cold_reviewer_enforced,
            format!(
                "ACP binary `{}` for @{} ({}) was not found in PATH. Install it or update `[acp]` in `.args0/config.toml`.",
                spec.program,
                role.name,
                role.provider.as_str()
            ),
        );
    }

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let cancel_rx_mcp = cancel_tx.subscribe();
    let cancel_rx_q = cancel_tx.subscribe();
    let initial_view = ActiveRunView {
        run_id: run_id.clone(),
        conversation_id: conversation_id.clone(),
        invocation_id,
        role: role.name.clone(),
        provider: role.provider.as_str().to_string(),
        model: role.model.clone(),
        thinking_level: role.thinking_level.clone(),
        agent_mode: role.agent_mode.clone(),
        session_mode: effective_mode.clone(),
        worktree: wt.slug.clone(),
        runner_node: "local".into(),
        status: "running".into(),
        text: String::new(),
        thinking: String::new(),
        tool_calls: Vec::new(),
        usage: None,
        parent_run_id: effective_provenance.parent_run_id.clone(),
        delegated_by_message_id: effective_provenance.delegated_by_message_id,
        delegated_by_role: effective_provenance.delegated_by_role.clone(),
        delegation_depth: effective_provenance.delegation_depth,
        chain_id: Some(effective_chain_id.clone()),
        cold_reviewer_enforced,
        started_at: Utc::now().timestamp(),
    };

    {
        let mut runs = state.active_runs.lock().unwrap();
        runs.insert(
            run_id.clone(),
            ActiveRunState {
                view: initial_view.clone(),
                cancel_tx,
                qa_interactions: Vec::new(),
                delegations: Vec::new(),
                child_message_ids: Vec::new(),
                before_tree: before_tree.clone(),
            },
        );
    }
    state.broadcast_json(&serde_json::json!({
        "type": "run_started",
        "run": initial_view,
    }));

    // Acquire live session (Continue) or spawn fresh session (with role-gated MCP servers).
    let session_setup = acquire_or_spawn_session(
        &state,
        &cfg,
        &conversation_id,
        &role,
        &content,
        &effective_mode,
        &spec,
        &wt.path,
        slot_guard.as_mut(),
    )
    .await;

    let (
        mut session,
        include_system,
        raw_prior_turns,
        already_sent_refs,
        live_cache_hash,
        mcp_token,
    ) = match session_setup {
        Ok(res) => res,
        Err(err) => {
            remove_active_run(&state, &run_id);
            if wt.ephemeral {
                let closing = crate::services::close_worktree(&state, &wt.slug).await;
                if closing.ready_for_removal(&wt.slug) {
                    let _ = state.worktrees.cleanup_worktree(&wt.path).await;
                }
            }
            let msg = persist_failure_message(
                &state,
                &conversation_id,
                invocation_id,
                &role,
                &effective_mode,
                &run_id,
                &wt.slug,
                "local",
                &refs,
                &effective_provenance,
                cold_reviewer_enforced,
                format!("Failed starting ACP session for @{}: {err}", role.name),
            );
            state.broadcast_json(&serde_json::json!({
                "type": "run_finished",
                "run_id": run_id,
                "message_id": msg.as_ref().map(|m| m.id),
                "status": "error",
            }));
            return msg;
        }
    };

    if let Some(ref tok) = mcp_token {
        state.mcp.update_turn_context(
            tok,
            McpTurnContext {
                run_id: run_id.clone(),
                invocation_id,
                worktree_slug: wt.slug.clone(),
                worktree_path: wt.path.clone(),
                target_node: "local".into(),
                provenance: effective_provenance.clone(),
                cancel_rx: cancel_rx_mcp,
            },
        );
    }

    let prev_cache_hash = live_cache_hash.or_else(|| {
        state
            .store
            .last_cache_prefix_hash(&conversation_id, &role.name)
            .ok()
            .flatten()
    });

    let repo_branch = state
        .worktrees
        .repo_status()
        .await
        .ok()
        .and_then(|s| s.branch);
    let wt_ctx = WorktreeContext {
        slug: wt.slug.clone(),
        scope: effective_scope,
        git_policy: role.git_policy.clone(),
        repo_branch,
        snapshot_from_worktree: wt.snapshot_from_worktree.clone(),
    };

    // Assemble & optimize minimal #ID packet (including bounded referenced diffs & stepped window).
    let (opt_packet, opt_report) = match assemble_and_optimize_packet(
        &state,
        &cfg,
        &conversation_id,
        &role,
        &content,
        &refs,
        &effective_mode,
        include_system,
        raw_prior_turns,
        already_sent_refs.clone(),
        prev_cache_hash,
        Some(&wt_ctx),
        Some(&wt.path),
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            if let Some(ref tok) = mcp_token {
                state.mcp.clear_turn_context(tok);
                state.mcp.unregister_session(tok);
            }
            session.close_session().await;
            let _ = session.shutdown().await;
            remove_active_run(&state, &run_id);
            if wt.ephemeral {
                let closing = crate::services::close_worktree(&state, &wt.slug).await;
                if closing.ready_for_removal(&wt.slug) {
                    let _ = state.worktrees.cleanup_worktree(&wt.path).await;
                }
            }
            let msg = persist_failure_message(
                &state,
                &conversation_id,
                invocation_id,
                &role,
                &effective_mode,
                &run_id,
                &wt.slug,
                "local",
                &refs,
                &effective_provenance,
                cold_reviewer_enforced,
                format!("Packet optimization failed: {err}"),
            );
            state.broadcast_json(&serde_json::json!({
                "type": "run_finished",
                "run_id": run_id,
                "message_id": msg.as_ref().map(|m| m.id),
                "status": "error",
            }));
            return msg;
        }
    };

    let packet_blob = state.blobs.put(opt_packet.user_prompt.as_bytes()).ok();
    let prompt_text = opt_packet.render_effective_prompt();
    let auto_approve = role
        .auto_approve_permissions
        .unwrap_or(cfg.acp.auto_approve_permissions);

    let run_id_evt = run_id.clone();
    let state_evt = state.clone();
    let run_id_perm = run_id.clone();
    let conv_perm = conversation_id.clone();
    let role_perm = role.name.clone();
    let state_perm = state.clone();
    let run_id_q = run_id.clone();
    let conv_q = conversation_id.clone();
    let role_q = role.name.clone();
    let state_q = state.clone();

    let prompt_result = session
        .prompt_with_callbacks(
            &prompt_text,
            cancel_rx,
            |evt| handle_acp_event(&state_evt, &run_id_evt, evt),
            |req| {
                let state_c = state_perm.clone();
                let run_id_c = run_id_perm.clone();
                let conv_c = conv_perm.clone();
                let role_c = role_perm.clone();
                async move {
                    resolve_permission(
                        &state_c,
                        &run_id_c,
                        &conv_c,
                        &role_c,
                        auto_approve,
                        req,
                    )
                    .await
                }
            },
            |q_prompt| {
                let state_c = state_q.clone();
                let run_id_c = run_id_q.clone();
                let conv_c = conv_q.clone();
                let role_c = role_q.clone();
                let c_rx = cancel_rx_q.clone();
                async move {
                    resolve_question(
                        &state_c,
                        &run_id_c,
                        &conv_c,
                        &role_c,
                        "acp_elicit",
                        q_prompt,
                        c_rx,
                    )
                    .await
                }
            },
        )
        .await;

    if let Some(ref tok) = mcp_token {
        state.mcp.clear_turn_context(tok);
    }

    // Session lifecycle cleanup.
    let (final_text, stop_reason, usage, error_str) = match prompt_result {
        Ok(outcome) => {
            let cancelled = outcome.stop_reason == "cancelled";
            if effective_mode == SessionMode::Continue && !cancelled && session.is_alive() {
                if let Some(guard) = slot_guard.as_mut() {
                    let mut merged_refs = already_sent_refs;
                    for (id, fp) in &opt_packet.context.ref_fingerprints {
                        merged_refs.insert(*id, fp.clone());
                    }
                    **guard = Some(LiveSessionEntry {
                        session,
                        worktree_path: wt.path.clone(),
                        sent_ref_hashes: merged_refs,
                        last_cache_prefix_hash: opt_report.cache_prefix_hash.clone(),
                        mcp_session_token: mcp_token,
                        kernel_enabled: cfg.kernel.enabled,
                        artifacts_enabled: cfg.artifacts.enabled,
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
                if effective_mode == SessionMode::Continue {
                    let _ = state
                        .store
                        .delete_agent_session(&conversation_id, &role.name);
                }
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
            if effective_mode == SessionMode::Continue {
                let _ = state
                    .store
                    .delete_agent_session(&conversation_id, &role.name);
            }
            let partial = {
                let runs = state.active_runs.lock().unwrap();
                runs.get(&run_id)
                    .map(|r| r.view.text.clone())
                    .unwrap_or_default()
            };
            let msg = if partial.trim().is_empty() {
                format!("[ACP Error] {err}")
            } else {
                format!("{}\n\n[ACP Error] {err}", partial.trim_end())
            };
            (msg, "error".to_string(), None, Some(err.to_string()))
        }
    };

    let finished_state = remove_active_run(&state, &run_id);
    let effective_before_tree = finished_state
        .as_ref()
        .and_then(|fs| fs.before_tree.clone())
        .or(before_tree);

    // Capture per-turn git diff.
    let turn_diff = if wt.is_git {
        if let Some(ref from_tree) = effective_before_tree {
            match state.worktrees.snapshot_tree(&wt.path).await {
                Ok(to_tree) => state
                    .worktrees
                    .diff_trees_filtered(
                        &wt.path,
                        from_tree,
                        &to_tree,
                        wt.base_commit.clone(),
                        &cfg.ignore_paths,
                    )
                    .await
                    .ok(),
                Err(err) => {
                    tracing::warn!(worktree = %wt.slug, error = %err, "Failed snapshotting post-turn worktree");
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    if wt.ephemeral {
        let closing = crate::services::close_worktree(&state, &wt.slug).await;
        if closing.ready_for_removal(&wt.slug) {
            let _ = state.worktrees.cleanup_worktree(&wt.path).await;
        }
    }

    finalize_turn_output(
        &state,
        &cfg,
        &conversation_id,
        invocation_id,
        &role,
        &effective_mode,
        &run_id,
        &wt.slug,
        wt.base_commit,
        wt.snapshot_from_worktree,
        "local",
        &refs,
        packet_blob,
        &opt_report,
        final_text,
        stop_reason,
        usage,
        turn_diff,
        error_str,
        finished_state,
        &effective_provenance,
        cold_reviewer_enforced,
    )
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_remote_dispatch(
    state: &AppState,
    cfg: &ProjectConfig,
    conversation_id: &str,
    invocation_id: i64,
    role: &Role,
    effective_scope: WorktreeScope,
    content: &str,
    refs: &[i64],
    effective_mode: &SessionMode,
    run_id: &str,
    wt_slug: &str,
    target_node: &str,
    provenance: &DelegationProvenance,
    cold_reviewer_enforced: bool,
) -> Option<Message> {
    let Some(runner) = state.runners.get_remote(target_node) else {
        return persist_failure_message(
            state,
            conversation_id,
            invocation_id,
            role,
            effective_mode,
            run_id,
            wt_slug,
            target_node,
            refs,
            provenance,
            cold_reviewer_enforced,
            format!("Runner node `{target_node}` is not configured in `.args0/config.toml`."),
        );
    };

    if !runner.config().enabled {
        return persist_failure_message(
            state,
            conversation_id,
            invocation_id,
            role,
            effective_mode,
            run_id,
            wt_slug,
            target_node,
            refs,
            provenance,
            cold_reviewer_enforced,
            format!("Runner node `{target_node}` is currently disabled."),
        );
    }

    let raw_prior_turns = if *effective_mode == SessionMode::Continue {
        let mut turns = state
            .store
            .list_role_turns(conversation_id, &role.name, 0)
            .unwrap_or_default();
        if turns
            .last()
            .is_some_and(|t| t.role == "user" && t.content == content)
        {
            turns.pop();
        }
        turns
    } else {
        Vec::new()
    };

    let prev_cache_hash = state
        .store
        .last_cache_prefix_hash(conversation_id, &role.name)
        .ok()
        .flatten();

    let remote_scratch_src = if role.git_policy == GitPolicy::Scratch {
        resolve_remote_scratch_source_hint(state, conversation_id, refs)
    } else {
        None
    };
    let repo_branch = state
        .worktrees
        .repo_status()
        .await
        .ok()
        .and_then(|s| s.branch);
    let wt_ctx = WorktreeContext {
        slug: wt_slug.to_string(),
        scope: effective_scope,
        git_policy: role.git_policy.clone(),
        repo_branch,
        snapshot_from_worktree: None,
    };

    let (opt_packet, opt_report) = match assemble_and_optimize_packet(
        state,
        cfg,
        conversation_id,
        role,
        content,
        refs,
        effective_mode,
        true,
        raw_prior_turns,
        HashMap::new(),
        prev_cache_hash,
        Some(&wt_ctx),
        None,
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            return persist_failure_message(
                state,
                conversation_id,
                invocation_id,
                role,
                effective_mode,
                run_id,
                wt_slug,
                target_node,
                refs,
                provenance,
                cold_reviewer_enforced,
                format!("Packet optimization failed: {err}"),
            );
        }
    };

    let packet_blob = state.blobs.put(opt_packet.user_prompt.as_bytes()).ok();
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let cancel_rx_q = cancel_tx.subscribe();
    let cancel_rx_mcp = cancel_tx.subscribe();
    let initial_view = ActiveRunView {
        run_id: run_id.to_string(),
        conversation_id: conversation_id.to_string(),
        invocation_id,
        role: role.name.clone(),
        provider: role.provider.as_str().to_string(),
        model: role.model.clone(),
        thinking_level: role.thinking_level.clone(),
        agent_mode: role.agent_mode.clone(),
        session_mode: effective_mode.clone(),
        worktree: wt_slug.to_string(),
        runner_node: target_node.to_string(),
        status: "running".into(),
        text: String::new(),
        thinking: String::new(),
        tool_calls: Vec::new(),
        usage: None,
        parent_run_id: provenance.parent_run_id.clone(),
        delegated_by_message_id: provenance.delegated_by_message_id,
        delegated_by_role: provenance.delegated_by_role.clone(),
        delegation_depth: provenance.delegation_depth,
        chain_id: provenance.chain_id.clone(),
        cold_reviewer_enforced,
        started_at: Utc::now().timestamp(),
    };

    {
        let mut runs = state.active_runs.lock().unwrap();
        runs.insert(
            run_id.to_string(),
            ActiveRunState {
                view: initial_view.clone(),
                cancel_tx,
                qa_interactions: Vec::new(),
                delegations: Vec::new(),
                child_message_ids: Vec::new(),
                before_tree: None,
            },
        );
    }
    state.broadcast_json(&serde_json::json!({
        "type": "run_started",
        "run": initial_view,
    }));

    let (evt_tx, mut evt_rx) = mpsc::unbounded_channel::<RunnerStreamEvent>();
    let state_evt = state.clone();
    let run_id_evt = run_id.to_string();
    let evt_task = tokio::spawn(async move {
        while let Some(ev) = evt_rx.recv().await {
            handle_acp_event(&state_evt, &run_id_evt, ev.into_acp_event());
        }
    });

    let auto_approve = role
        .auto_approve_permissions
        .unwrap_or(cfg.acp.auto_approve_permissions);
    let state_perm = state.clone();
    let run_id_perm = run_id.to_string();
    let conv_perm = conversation_id.to_string();
    let role_perm = role.name.clone();
    let perm_handler: PermissionCallback = Arc::new(move |req| {
        let s = state_perm.clone();
        let rid = run_id_perm.clone();
        let cid = conv_perm.clone();
        let rn = role_perm.clone();
        Box::pin(async move { resolve_permission(&s, &rid, &cid, &rn, auto_approve, req).await })
    });

    let state_q = state.clone();
    let run_id_q = run_id.to_string();
    let conv_q = conversation_id.to_string();
    let role_q = role.name.clone();
    let question_handler: QuestionCallback = Arc::new(move |prompt| {
        let s = state_q.clone();
        let rid = run_id_q.clone();
        let cid = conv_q.clone();
        let rn = role_q.clone();
        let crx = cancel_rx_q.clone();
        Box::pin(async move {
            resolve_question(&s, &rid, &cid, &rn, "acp_elicit", prompt, crx).await
        })
    });

    let state_mcp = state.clone();
    let run_id_mcp = run_id.to_string();
    let conv_mcp = conversation_id.to_string();
    let role_mcp = role.clone();
    let wt_slug_mcp = wt_slug.to_string();
    let node_mcp = target_node.to_string();
    let prov_mcp = provenance.clone();
    let kernel_enabled = cfg.kernel.enabled;
    let artifacts_enabled = cfg.artifacts.enabled;
    let mcp_handler: McpToolCallback = Arc::new(move |tool_name, arguments, worktree_path| {
        let s = state_mcp.clone();
        let rid = run_id_mcp.clone();
        let cid = conv_mcp.clone();
        let role = role_mcp.clone();
        let wt_slug = wt_slug_mcp.clone();
        let node = node_mcp.clone();
        let prov = prov_mcp.clone();
        let crx = cancel_rx_mcp.clone();
        Box::pin(async move {
            let turn = McpTurnContext {
                run_id: rid,
                invocation_id,
                worktree_slug: wt_slug,
                worktree_path: PathBuf::from(worktree_path),
                target_node: node,
                provenance: prov,
                cancel_rx: crx,
            };
            match crate::mcp::execute_hub_tool(
                &s,
                &role,
                &cid,
                kernel_enabled,
                artifacts_enabled,
                &turn,
                &tool_name,
                arguments,
            )
            .await
            {
                Ok(val) => serde_json::json!({ "ok": val }),
                Err(err) => serde_json::json!({ "error": err }),
            }
        })
    });

    let req = RunnerDispatchRequest {
        run_id: run_id.to_string(),
        conversation_id: conversation_id.to_string(),
        role: role.clone(),
        effective_mode: effective_mode.clone(),
        wt_slug: wt_slug.to_string(),
        packet: opt_packet,
        command_fallback: resolve_effective_command(&cfg.acp, &role.provider),
        auto_approve,
        mcp_enabled: cfg.mcp.enabled,
        mcp_transport: cfg.mcp.transport,
        kernel_enabled: cfg.kernel.enabled,
        artifacts_enabled: cfg.artifacts.enabled,
        parent_run_id: provenance.parent_run_id.clone(),
        scratch_source_worktree: remote_scratch_src,
    };

    let remote_res = runner
        .execute_dispatch(
            req,
            cancel_rx,
            evt_tx,
            perm_handler,
            question_handler,
            mcp_handler,
        )
        .await;
    let _ = evt_task.await;
    let finished_state = remove_active_run(state, run_id);

    let (final_text, stop_reason, usage, turn_diff, base_commit, effective_wt, error_str) =
        match remote_res {
            Ok(outcome) => (
                outcome.full_text,
                outcome.stop_reason,
                outcome.usage,
                outcome.turn_diff,
                outcome.base_commit,
                outcome.worktree_slug,
                outcome.error,
            ),
            Err(err) => {
                let partial = finished_state
                    .as_ref()
                    .map(|s| s.view.text.clone())
                    .unwrap_or_default();
                let msg = if partial.trim().is_empty() {
                    format!("[Runner `{target_node}` Error] {err}")
                } else {
                    format!("{}\n\n[Runner `{target_node}` Error] {err}", partial.trim_end())
                };
                (
                    msg,
                    "error".to_string(),
                    None,
                    None,
                    None,
                    wt_slug.to_string(),
                    Some(err.to_string()),
                )
            }
        };

    finalize_turn_output(
        state,
        cfg,
        conversation_id,
        invocation_id,
        role,
        effective_mode,
        run_id,
        &effective_wt,
        base_commit,
        None,
        target_node,
        refs,
        packet_blob,
        &opt_report,
        final_text,
        stop_reason,
        usage,
        turn_diff,
        error_str,
        finished_state,
        provenance,
        cold_reviewer_enforced,
    )
}

#[allow(clippy::too_many_arguments)]
async fn assemble_and_optimize_packet(
    state: &AppState,
    cfg: &ProjectConfig,
    conversation_id: &str,
    role: &Role,
    content: &str,
    refs: &[i64],
    effective_mode: &SessionMode,
    include_system: bool,
    raw_prior_turns: Vec<Turn>,
    already_sent_refs: HashMap<i64, String>,
    prev_cache_prefix_hash: Option<String>,
    worktree_ctx: Option<&WorktreeContext>,
    worktree_root: Option<&Path>,
) -> anyhow::Result<(ContextPacket, OptimizationReport)> {
    let ref_msgs = state.store.get_messages_by_ids(refs).unwrap_or_default();
    let mut ref_diffs = HashMap::new();
    for m in &ref_msgs {
        if let Some(hash) = &m.diff_blob {
            if let Ok(bytes) = state.blobs.get(hash) {
                ref_diffs.insert(m.id, String::from_utf8_lossy(&bytes).into_owned());
            }
        }
    }
    let project_memory = load_project_memory(worktree_root, &state.project_root, &cfg.context_files);
    let max_diff_inline = if cfg.optimizer.enable_diff_compaction {
        0
    } else {
        cfg.optimizer.max_tool_output_chars
    };
    let mut packet = assemble_packet_with_options(
        role,
        project_memory.as_deref(),
        content,
        &ref_msgs,
        &ref_diffs,
        max_diff_inline,
        worktree_ctx,
        PacketAssembleOptions {
            profile: cfg.profile,
            kernel_enabled: cfg.kernel.enabled,
            artifacts_enabled: cfg.artifacts.enabled,
        },
    );
    packet.include_system = include_system;
    packet.history_turns = raw_prior_turns;
    packet.context.conversation_id = Some(conversation_id.to_string());
    packet.context.session_mode = Some(effective_mode.clone());
    packet.context.already_sent_refs = already_sent_refs;
    packet.context.prev_cache_prefix_hash = prev_cache_prefix_hash;

    let pipeline = OptimizationPipeline::from_config(&cfg.optimizer);
    let (opt_packet, opt_report) = pipeline.run(packet).await?;
    if opt_report.external_plugin_fallback {
        tracing::warn!(
            role = %role.name,
            "External optimizer plugin failed; falling back to built-in optimized packet"
        );
    }
    Ok((opt_packet, opt_report))
}

#[allow(clippy::too_many_arguments)]
fn finalize_turn_output(
    state: &AppState,
    cfg: &ProjectConfig,
    conversation_id: &str,
    invocation_id: i64,
    role: &Role,
    effective_mode: &SessionMode,
    run_id: &str,
    wt_slug: &str,
    base_commit: Option<String>,
    snapshot_from_worktree: Option<String>,
    runner_node: &str,
    refs: &[i64],
    packet_blob: Option<String>,
    opt_report: &OptimizationReport,
    final_text: String,
    stop_reason: String,
    mut usage: Option<TokenUsage>,
    turn_diff: Option<TurnDiff>,
    error_str: Option<String>,
    finished_state: Option<ActiveRunState>,
    provenance: &DelegationProvenance,
    cold_reviewer_enforced: bool,
) -> Option<Message> {
    let (diff_blob, diff_meta) = extract_diff_blob(state, turn_diff.as_ref());

    let saved_estimate = opt_report.saved_tokens_estimate;
    if let Some(ref mut u) = usage {
        u.saved_tokens_estimate = saved_estimate;
    } else if saved_estimate > 0 {
        usage = Some(TokenUsage {
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            saved_tokens_estimate: saved_estimate,
        });
    }

    let mut meta = HashMap::new();
    meta.insert("run_id".into(), Value::String(run_id.to_string()));
    meta.insert("invocation_id".into(), Value::from(invocation_id));
    meta.insert(
        "provider".into(),
        Value::String(role.provider.as_str().to_string()),
    );
    meta.insert("runner_node".into(), Value::String(runner_node.to_string()));
    if let Some(ref model) = role.model {
        meta.insert("model".into(), Value::String(model.clone()));
    }
    if let Some(ref level) = role.thinking_level {
        meta.insert("thinking_level".into(), Value::String(level.clone()));
    }
    if let Some(ref mode) = role.agent_mode {
        meta.insert("agent_mode".into(), Value::String(mode.clone()));
    }
    if let Ok(mode_val) = serde_json::to_value(effective_mode) {
        meta.insert("session_mode".into(), mode_val);
    }
    meta.insert("stop_reason".into(), Value::String(stop_reason.clone()));
    meta.insert("worktree".into(), Value::String(wt_slug.to_string()));
    if let Some(ref src) = snapshot_from_worktree {
        meta.insert("snapshot_from_worktree".into(), Value::String(src.clone()));
    }
    if let Some(ref base) = base_commit {
        meta.insert("base_commit".into(), Value::String(base.clone()));
    }
    if let Some(pb) = packet_blob {
        meta.insert("packet_blob".into(), Value::String(pb));
    }
    meta.insert(
        "packet_chars_before".into(),
        Value::from(opt_report.chars_before as u64),
    );
    meta.insert(
        "packet_chars_after".into(),
        Value::from(opt_report.chars_after as u64),
    );
    meta.insert(
        "cache_prefix_reused".into(),
        Value::Bool(opt_report.cache_prefix_reused),
    );
    meta.insert(
        "external_plugin_used".into(),
        Value::Bool(opt_report.external_plugin_used),
    );
    if opt_report.external_plugin_fallback {
        meta.insert("external_plugin_fallback".into(), Value::Bool(true));
    }
    if let Ok(opt_val) = serde_json::to_value(opt_report) {
        meta.insert("optimization".into(), opt_val);
    }
    if let Some(ref pid) = provenance.parent_run_id {
        meta.insert("parent_run_id".into(), Value::String(pid.clone()));
    }
    if let Some(mid) = provenance.delegated_by_message_id {
        meta.insert("delegated_by_message_id".into(), Value::from(mid));
    }
    if let Some(ref by_role) = provenance.delegated_by_role {
        meta.insert("delegated_by_role".into(), Value::String(by_role.clone()));
    }
    if provenance.delegation_depth > 0 {
        meta.insert(
            "delegation_depth".into(),
            Value::from(provenance.delegation_depth as u64),
        );
    }
    if let Some(ref cid) = provenance.chain_id {
        meta.insert("chain_id".into(), Value::String(cid.clone()));
    }
    if cold_reviewer_enforced {
        meta.insert("cold_reviewer_enforced".into(), Value::Bool(true));
    }

    let mut child_message_ids: Vec<i64> = Vec::new();
    if let Some(fs) = finished_state {
        if !fs.view.tool_calls.is_empty() {
            if let Ok(tcs) = serde_json::to_value(&fs.view.tool_calls) {
                meta.insert("tool_calls".into(), tcs);
            }
        }
        if !fs.qa_interactions.is_empty() {
            if let Ok(qas) = serde_json::to_value(&fs.qa_interactions) {
                meta.insert("qa_interactions".into(), qas);
            }
        }
        if !fs.delegations.is_empty() {
            meta.insert("delegations".into(), Value::Array(fs.delegations));
        }
        child_message_ids = fs.child_message_ids;
    }

    let is_clean_completion = error_str.is_none() && stop_reason != "cancelled";
    let verdict = if is_clean_completion {
        if role.want_verdict {
            let parsed = extract_verdict(&final_text);
            if parsed.is_none() {
                meta.insert("verdict_missing".into(), Value::Bool(true));
            }
            parsed
        } else {
            extract_explicit_verdict(&final_text)
        }
    } else {
        None
    };

    let turn_end_questions = if is_clean_completion {
        let qs = extract_question_blocks(&final_text);
        if !qs.is_empty() {
            if let Ok(val) = serde_json::to_value(&qs) {
                meta.insert("questions".into(), val);
            }
        }
        qs
    } else {
        Vec::new()
    };
    let _ = turn_end_questions;

    let turn_end_delegations = if is_clean_completion && role.can_delegate {
        let dels = extract_delegation_blocks(&final_text);
        if !dels.is_empty() {
            if let Ok(val) = serde_json::to_value(&dels) {
                meta.insert("delegation_proposals".into(), val);
            }
        }
        dels
    } else {
        Vec::new()
    };

    if let Some(err) = error_str {
        meta.insert("error".into(), Value::String(err));
    }
    for (k, v) in diff_meta {
        meta.insert(k, v);
    }

    let stored = state
        .store
        .insert_message(
            conversation_id,
            MessageKind::Result,
            Some(&role.name),
            &final_text,
            refs,
            verdict.as_ref(),
            diff_blob.as_deref(),
            usage.as_ref(),
            &meta,
        )
        .ok();

    if let Some(ref msg) = stored {
        state.broadcast_json(&serde_json::json!({
            "type": "message",
            "message": msg,
        }));

        for child_id in child_message_ids {
            if let Ok(Some(patched)) = state.store.update_delegated_by_message(child_id, msg.id) {
                state.broadcast_json(&serde_json::json!({
                    "type": "message_updated",
                    "message": patched,
                }));
            }
        }

        let usage_for_cost = usage.clone().unwrap_or(TokenUsage {
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            saved_tokens_estimate: opt_report.saved_tokens_estimate,
        });
        let (cost_usd, saved_cost_usd) = cfg.optimizer.estimate_cost_usd(
            role.provider.as_str(),
            role.model.as_deref(),
            &usage_for_cost,
        );
        let session_mode_str = match effective_mode {
            SessionMode::Fresh => "fresh",
            SessionMode::Continue => "continue",
        };
        let ledger_entry = TokenLedgerEntry {
            id: 0,
            message_id: Some(msg.id),
            conversation_id: conversation_id.to_string(),
            role: role.name.clone(),
            provider: role.provider.as_str().to_string(),
            model: role.model.clone(),
            runner_node: runner_node.to_string(),
            session_mode: session_mode_str.to_string(),
            input_tokens: usage_for_cost.input_tokens,
            output_tokens: usage_for_cost.output_tokens,
            cached_tokens: usage_for_cost.cached_tokens,
            chars_before: opt_report.chars_before,
            chars_after: opt_report.chars_after,
            saved_tokens_estimate: opt_report.saved_tokens_estimate,
            history_turns_before: opt_report.history_turns_before,
            history_turns_after: opt_report.history_turns_after,
            cache_prefix_hash: opt_report.cache_prefix_hash.clone(),
            cache_prefix_reused: opt_report.cache_prefix_reused,
            stages: opt_report.stage_metrics.clone(),
            external_plugin_used: opt_report.external_plugin_used,
            external_plugin_fallback: opt_report.external_plugin_fallback,
            cost_equivalent_usd: cost_usd,
            saved_cost_equivalent_usd: saved_cost_usd,
            parent_run_id: provenance.parent_run_id.clone(),
            delegated_by_message_id: provenance.delegated_by_message_id,
            delegation_depth: provenance.delegation_depth,
            chain_id: provenance.chain_id.clone(),
            created_at: msg.created_at,
        };
        if state.store.insert_token_ledger(&ledger_entry).is_ok() {
            state.broadcast_json(&serde_json::json!({
                "type": "token_metrics_updated",
                "conversation_id": conversation_id,
            }));
        }

        if role.can_record && is_clean_completion {
            for entry in extract_ledger_entries(&final_text) {
                let mut entry_refs = vec![msg.id];
                for r in entry.refs {
                    if !entry_refs.contains(&r) {
                        entry_refs.push(r);
                    }
                }
                let mut entry_meta = entry.meta;
                entry_meta.insert("auto_recorded".into(), Value::Bool(true));
                entry_meta.insert("source_message_id".into(), Value::from(msg.id));
                if let Some(ref title) = entry.title {
                    entry_meta.insert("title".into(), Value::String(title.clone()));
                }
                if !entry.tags.is_empty() {
                    if let Ok(tags_val) = serde_json::to_value(&entry.tags) {
                        entry_meta.insert("tags".into(), tags_val);
                    }
                }
                if let Ok(ledger_msg) = state.store.insert_message(
                    conversation_id,
                    entry.kind,
                    Some(&role.name),
                    &entry.content,
                    &entry_refs,
                    None,
                    None,
                    None,
                    &entry_meta,
                ) {
                    state.broadcast_json(&serde_json::json!({
                        "type": "message",
                        "message": ledger_msg,
                    }));
                }
            }
        }

        if !turn_end_delegations.is_empty() {
            crate::delegation::handle_turn_end_delegations(
                state,
                cfg,
                conversation_id,
                msg,
                role,
                run_id,
                provenance,
                turn_end_delegations,
            );
        }
    }

    if diff_blob.is_some() {
        state.broadcast_json(&serde_json::json!({
            "type": "worktrees_updated",
        }));
    }

    state.broadcast_json(&serde_json::json!({
        "type": "run_finished",
        "run_id": run_id,
        "message_id": stored.as_ref().map(|m| m.id),
        "status": stop_reason,
    }));

    stored
}

#[allow(clippy::too_many_arguments)]
async fn acquire_or_spawn_session(
    state: &AppState,
    cfg: &ProjectConfig,
    conversation_id: &str,
    role: &Role,
    current_prompt: &str,
    effective_mode: &SessionMode,
    spec: &args0_core::config::AcpCommandSpec,
    wt_path: &std::path::Path,
    slot_guard: Option<&mut tokio::sync::OwnedMutexGuard<Option<LiveSessionEntry>>>,
) -> anyhow::Result<(
    AcpSession,
    bool,
    Vec<Turn>,
    HashMap<i64, String>,
    Option<String>,
    Option<String>,
)> {
    if *effective_mode == SessionMode::Continue {
        if let Some(guard) = slot_guard {
            if let Some(mut live) = guard.take() {
                let mcp_matches = if cfg.mcp.enabled {
                    live.mcp_session_token.is_some()
                        && live.kernel_enabled == cfg.kernel.enabled
                        && live.artifacts_enabled == cfg.artifacts.enabled
                } else {
                    live.mcp_session_token.is_none()
                };
                if live.session.is_alive() && live.worktree_path == wt_path && mcp_matches {
                    return Ok((
                        live.session,
                        false,
                        Vec::new(),
                        live.sent_ref_hashes,
                        live.last_cache_prefix_hash,
                        live.mcp_session_token,
                    ));
                }
                if let Some(ref tok) = live.mcp_session_token {
                    state.mcp.unregister_session(tok);
                }
                live.session.close_session().await;
                let _ = live.session.shutdown().await;
            }
        }

        let mut session = AcpSession::spawn(spec, wt_path).await?;
        session.initialize().await?;

        let mut mcp_token: Option<String> = None;
        let mcp_servers = if cfg.mcp.enabled {
            let tok = state.mcp.register_session(
                role.clone(),
                conversation_id.to_string(),
                cfg.kernel.enabled,
                cfg.artifacts.enabled,
            );
            let mspec = match state
                .mcp
                .build_mcp_server_spec(&tok, cfg.mcp.transport, session.supports_http_mcp())
                .await
            {
                Ok(s) => s,
                Err(err) => {
                    state.mcp.unregister_session(&tok);
                    let _ = session.shutdown().await;
                    return Err(err);
                }
            };
            mcp_token = Some(tok);
            vec![mspec]
        } else {
            Vec::new()
        };

        let wt_str = wt_path.to_string_lossy().into_owned();
        if let Ok(Some(saved)) = state.store.get_agent_session(conversation_id, &role.name) {
            if saved.worktree_path == wt_str
                && saved.provider == role.provider.as_str()
                && session.supports_load_session()
                && session
                    .load_session_with_mcp(&saved.acp_session_id, wt_path, &mcp_servers)
                    .await
                    .unwrap_or(false)
            {
                let applied = session.apply_role_config(role).await;
                maybe_update_catalog_from_session(
                    state,
                    role,
                    &spec.program,
                    &session,
                    applied.as_ref(),
                );
                let _ = state.store.upsert_agent_session(&SavedAgentSession {
                    conversation_id: conversation_id.to_string(),
                    role: role.name.clone(),
                    provider: role.provider.as_str().to_string(),
                    acp_session_id: session
                        .session_id
                        .clone()
                        .unwrap_or(saved.acp_session_id),
                    worktree_path: wt_str,
                    updated_at: Utc::now().timestamp(),
                });
                return Ok((session, false, Vec::new(), HashMap::new(), None, mcp_token));
            }
        }

        let init = match session.new_session_with_mcp(wt_path, &mcp_servers).await {
            Ok(i) => i,
            Err(err) => {
                if let Some(ref tok) = mcp_token {
                    state.mcp.unregister_session(tok);
                }
                let _ = session.shutdown().await;
                return Err(err);
            }
        };
        let sid = init.session_id.clone();
        let applied = session.apply_role_config(role).await;
        maybe_update_catalog_from_session(state, role, &spec.program, &session, applied.as_ref());

        let _ = state.store.upsert_agent_session(&SavedAgentSession {
            conversation_id: conversation_id.to_string(),
            role: role.name.clone(),
            provider: role.provider.as_str().to_string(),
            acp_session_id: sid,
            worktree_path: wt_str,
            updated_at: Utc::now().timestamp(),
        });

        let mut turns = state
            .store
            .list_role_turns(conversation_id, &role.name, 0)
            .unwrap_or_default();
        if turns
            .last()
            .is_some_and(|t| t.role == "user" && t.content == current_prompt)
        {
            turns.pop();
        }

        return Ok((session, true, turns, HashMap::new(), None, mcp_token));
    }

    let mut session = AcpSession::spawn(spec, wt_path).await?;
    session.initialize().await?;
    let mut mcp_token: Option<String> = None;
    let mcp_servers = if cfg.mcp.enabled {
        let tok = state.mcp.register_session(
            role.clone(),
            conversation_id.to_string(),
            cfg.kernel.enabled,
            cfg.artifacts.enabled,
        );
        let mspec = match state
            .mcp
            .build_mcp_server_spec(&tok, cfg.mcp.transport, session.supports_http_mcp())
            .await
        {
            Ok(s) => s,
            Err(err) => {
                state.mcp.unregister_session(&tok);
                let _ = session.shutdown().await;
                return Err(err);
            }
        };
        mcp_token = Some(tok);
        vec![mspec]
    } else {
        Vec::new()
    };

    if let Err(err) = session.new_session_with_mcp(wt_path, &mcp_servers).await {
        if let Some(ref tok) = mcp_token {
            state.mcp.unregister_session(tok);
        }
        let _ = session.shutdown().await;
        return Err(err);
    }
    let applied = session.apply_role_config(role).await;
    maybe_update_catalog_from_session(state, role, &spec.program, &session, applied.as_ref());
    Ok((session, true, Vec::new(), HashMap::new(), None, mcp_token))
}

fn maybe_update_catalog_from_session(
    state: &AppState,
    role: &Role,
    program: &str,
    session: &AcpSession,
    init: Option<&args0_acp::client::SessionInitInfo>,
) {
    let Some(init) = init else {
        return;
    };
    if init.config_options.is_empty() && init.models.is_empty() && init.modes.is_empty() {
        return;
    }
    let has_overrides = role.model.is_some()
        || role.thinking_level.is_some()
        || role.agent_mode.is_some()
        || !role.acp_config.is_empty();
    let provider_key = role.provider.as_str();
    let already_probed = state
        .provider_catalogs
        .lock()
        .unwrap()
        .get(provider_key)
        .is_some_and(|c| c.probed && c.error.is_none());
    if already_probed && has_overrides {
        return;
    }
    let cat = ProviderCatalog::from_session_init(provider_key, program, &session.agent_info, init);
    state.set_catalog(cat.clone());
    state.broadcast_json(&serde_json::json!({
        "type": "provider_catalog",
        "catalog": cat,
    }));
}

fn handle_acp_event(state: &AppState, run_id: &str, evt: AcpEvent) {
    match evt {
        AcpEvent::TextDelta { text } => {
            if let Some(run) = state.active_runs.lock().unwrap().get_mut(run_id) {
                run.view.text.push_str(&text);
            }
            state.broadcast_json(&serde_json::json!({
                "type": "run_delta",
                "run_id": run_id,
                "channel": "text",
                "text": text,
            }));
        }
        AcpEvent::ThinkingDelta { text } => {
            if let Some(run) = state.active_runs.lock().unwrap().get_mut(run_id) {
                run.view.thinking.push_str(&text);
            }
            state.broadcast_json(&serde_json::json!({
                "type": "run_delta",
                "run_id": run_id,
                "channel": "thinking",
                "text": text,
            }));
        }
        AcpEvent::ToolCall {
            tool_call_id,
            title,
            kind,
            status,
            input,
        } => {
            let tc = ToolCallState {
                tool_call_id,
                title,
                kind,
                status,
                input,
                output: Value::Null,
            };
            {
                let mut runs = state.active_runs.lock().unwrap();
                if let Some(run) = runs.get_mut(run_id) {
                    if let Some(existing) = run
                        .view
                        .tool_calls
                        .iter_mut()
                        .find(|t| !tc.tool_call_id.is_empty() && t.tool_call_id == tc.tool_call_id)
                    {
                        *existing = tc.clone();
                    } else {
                        run.view.tool_calls.push(tc.clone());
                    }
                }
            }
            state.broadcast_json(&serde_json::json!({
                "type": "run_tool_call",
                "run_id": run_id,
                "tool_call": tc,
            }));
        }
        AcpEvent::ToolCallUpdate {
            tool_call_id,
            status,
            title,
            output,
        } => {
            {
                let mut runs = state.active_runs.lock().unwrap();
                if let Some(run) = runs.get_mut(run_id) {
                    if let Some(existing) = run
                        .view
                        .tool_calls
                        .iter_mut()
                        .find(|t| !tool_call_id.is_empty() && t.tool_call_id == tool_call_id)
                    {
                        if let Some(ref s) = status {
                            existing.status = s.clone();
                        }
                        if let Some(ref t) = title {
                            existing.title = t.clone();
                        }
                        if !output.is_null() {
                            existing.output = output.clone();
                        }
                    } else {
                        run.view.tool_calls.push(ToolCallState {
                            tool_call_id: tool_call_id.clone(),
                            title: title.clone().unwrap_or_else(|| "tool".into()),
                            kind: None,
                            status: status.clone().unwrap_or_else(|| "in_progress".into()),
                            input: Value::Null,
                            output: output.clone(),
                        });
                    }
                }
            }
            state.broadcast_json(&serde_json::json!({
                "type": "run_tool_update",
                "run_id": run_id,
                "tool_call_id": tool_call_id,
                "status": status,
                "title": title,
                "output": output,
            }));
        }
        AcpEvent::Usage { usage } => {
            if let Some(run) = state.active_runs.lock().unwrap().get_mut(run_id) {
                run.view.usage = Some(usage.clone());
            }
            state.broadcast_json(&serde_json::json!({
                "type": "run_usage",
                "run_id": run_id,
                "usage": usage,
            }));
        }
        AcpEvent::Completed { .. } | AcpEvent::RawNotification { .. } => {}
    }
}

async fn resolve_permission(
    state: &AppState,
    run_id: &str,
    conversation_id: &str,
    role_name: &str,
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
    let view = PendingPermissionView {
        request_id: request_id.clone(),
        run_id: run_id.to_string(),
        conversation_id: conversation_id.to_string(),
        role: role_name.to_string(),
        tool_call: req.tool_call,
        options: req.options,
    };

    {
        let mut perms = state.pending_permissions.lock().unwrap();
        perms.insert(
            request_id.clone(),
            PendingPermissionEntry {
                view: view.clone(),
                tx,
            },
        );
    }

    let _cleanup = PendingPermCleanup {
        state: state.clone(),
        request_id: request_id.clone(),
        run_id: run_id.to_string(),
    };

    state.broadcast_json(&serde_json::json!({
        "type": "permission_request",
        "permission": view,
    }));

    match rx.await {
        Ok(decision) => decision,
        Err(_) => PermissionDecision::Cancelled,
    }
}

pub async fn resolve_question(
    state: &AppState,
    run_id: &str,
    conversation_id: &str,
    role_name: &str,
    source: &str,
    prompt: QuestionPrompt,
    mut cancel_rx: watch::Receiver<bool>,
) -> QuestionResponse {
    if *cancel_rx.borrow() {
        return QuestionResponse::Cancelled;
    }

    let request_id = Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    let view = PendingQuestionView {
        request_id: request_id.clone(),
        run_id: run_id.to_string(),
        conversation_id: conversation_id.to_string(),
        role: role_name.to_string(),
        source: source.to_string(),
        prompt: prompt.clone(),
        created_at: Utc::now().timestamp(),
    };

    {
        let mut qs = state.pending_questions.lock().unwrap();
        qs.insert(
            request_id.clone(),
            PendingQuestionEntry {
                view: view.clone(),
                tx,
            },
        );
    }

    let _cleanup = PendingQuestionCleanup {
        state: state.clone(),
        request_id: request_id.clone(),
        run_id: run_id.to_string(),
    };

    state.broadcast_json(&serde_json::json!({
        "type": "question_request",
        "question": view,
    }));

    let resp = tokio::select! {
        r = rx => r.unwrap_or(QuestionResponse::Cancelled),
        changed = cancel_rx.changed() => {
            if changed.is_ok() && *cancel_rx.borrow() {
                QuestionResponse::Cancelled
            } else {
                QuestionResponse::Cancelled
            }
        }
    };

    let record = QaInteractionRecord {
        request_id: request_id.clone(),
        source: source.to_string(),
        prompt,
        response: resp.clone(),
        answered_at: Utc::now().timestamp(),
    };
    if let Some(run) = state.active_runs.lock().unwrap().get_mut(run_id) {
        run.qa_interactions.push(record);
    }

    resp
}

fn remove_active_run(state: &AppState, run_id: &str) -> Option<ActiveRunState> {
    state.active_runs.lock().unwrap().remove(run_id)
}

fn extract_diff_blob(
    state: &AppState,
    turn_diff: Option<&TurnDiff>,
) -> (Option<String>, HashMap<String, Value>) {
    let mut meta = HashMap::new();
    let Some(diff) = turn_diff else {
        return (None, meta);
    };
    if diff.unified_diff.trim().is_empty() {
        return (None, meta);
    }
    let blob = match state.blobs.put(diff.unified_diff.as_bytes()) {
        Ok(hash) => Some(hash),
        Err(err) => {
            tracing::warn!(error = %err, "Failed storing diff blob");
            None
        }
    };
    if let Ok(files_val) = serde_json::to_value(&diff.files) {
        meta.insert("diff_files".into(), files_val);
    }
    meta.insert("diff_additions".into(), Value::from(diff.total_additions));
    meta.insert("diff_deletions".into(), Value::from(diff.total_deletions));
    (blob, meta)
}

#[allow(clippy::too_many_arguments)]
fn persist_failure_message(
    state: &AppState,
    conversation_id: &str,
    invocation_id: i64,
    role: &Role,
    effective_mode: &SessionMode,
    run_id: &str,
    wt_slug: &str,
    runner_node: &str,
    refs: &[i64],
    provenance: &DelegationProvenance,
    cold_reviewer_enforced: bool,
    error_text: String,
) -> Option<Message> {
    let mut meta = HashMap::new();
    meta.insert("run_id".into(), Value::String(run_id.to_string()));
    meta.insert("invocation_id".into(), Value::from(invocation_id));
    meta.insert(
        "provider".into(),
        Value::String(role.provider.as_str().to_string()),
    );
    meta.insert("runner_node".into(), Value::String(runner_node.to_string()));
    if let Some(ref model) = role.model {
        meta.insert("model".into(), Value::String(model.clone()));
    }
    if let Some(ref level) = role.thinking_level {
        meta.insert("thinking_level".into(), Value::String(level.clone()));
    }
    if let Some(ref mode) = role.agent_mode {
        meta.insert("agent_mode".into(), Value::String(mode.clone()));
    }
    if let Ok(mode_val) = serde_json::to_value(effective_mode) {
        meta.insert("session_mode".into(), mode_val);
    }
    meta.insert("stop_reason".into(), Value::String("error".into()));
    meta.insert("worktree".into(), Value::String(wt_slug.to_string()));
    meta.insert("error".into(), Value::String(error_text.clone()));
    if let Some(ref pid) = provenance.parent_run_id {
        meta.insert("parent_run_id".into(), Value::String(pid.clone()));
    }
    if let Some(mid) = provenance.delegated_by_message_id {
        meta.insert("delegated_by_message_id".into(), Value::from(mid));
    }
    if let Some(ref by_role) = provenance.delegated_by_role {
        meta.insert("delegated_by_role".into(), Value::String(by_role.clone()));
    }
    if provenance.delegation_depth > 0 {
        meta.insert(
            "delegation_depth".into(),
            Value::from(provenance.delegation_depth as u64),
        );
    }
    if let Some(ref cid) = provenance.chain_id {
        meta.insert("chain_id".into(), Value::String(cid.clone()));
    }
    if cold_reviewer_enforced {
        meta.insert("cold_reviewer_enforced".into(), Value::Bool(true));
    }

    let stored = state
        .store
        .insert_message(
            conversation_id,
            MessageKind::Result,
            Some(&role.name),
            &error_text,
            refs,
            None,
            None,
            None,
            &meta,
        )
        .ok();
    if let Some(ref msg) = stored {
        state.broadcast_json(&serde_json::json!({
            "type": "message",
            "message": msg,
        }));
    }
    stored
}

fn resolve_scratch_source_worktree(
    state: &AppState,
    conversation_id: &str,
    refs: &[i64],
) -> Option<String> {
    let is_valid_source = |slug: &str| {
        !slug.is_empty()
            && slug != "workspace-repo"
            && !slug.starts_with("scratch-")
            && state.worktrees.resolve_worktree_path(slug).is_ok()
    };

    if !refs.is_empty() {
        let ref_msgs = state.store.get_messages_by_ids(refs).unwrap_or_default();
        for m in ref_msgs.iter().rev() {
            if m.diff_blob.is_some() {
                if let Some(slug) = m.meta.get("worktree").and_then(Value::as_str) {
                    if is_valid_source(slug) {
                        return Some(slug.to_string());
                    }
                }
            }
        }
        for m in ref_msgs.iter().rev() {
            if let Some(slug) = m.meta.get("worktree").and_then(Value::as_str) {
                if is_valid_source(slug) {
                    return Some(slug.to_string());
                }
            }
        }
    }

    let thread_slug = thread_worktree_slug(conversation_id);
    if state.worktrees.resolve_worktree_path(&thread_slug).is_ok() {
        return Some(thread_slug);
    }
    None
}

fn resolve_remote_scratch_source_hint(
    state: &AppState,
    conversation_id: &str,
    refs: &[i64],
) -> Option<String> {
    let is_valid_name =
        |slug: &str| !slug.is_empty() && slug != "workspace-repo" && !slug.starts_with("scratch-");
    if !refs.is_empty() {
        let ref_msgs = state.store.get_messages_by_ids(refs).unwrap_or_default();
        for m in ref_msgs.iter().rev() {
            if m.diff_blob.is_some() {
                if let Some(slug) = m.meta.get("worktree").and_then(Value::as_str) {
                    if is_valid_name(slug) {
                        return Some(slug.to_string());
                    }
                }
            }
        }
        for m in ref_msgs.iter().rev() {
            if let Some(slug) = m.meta.get("worktree").and_then(Value::as_str) {
                if is_valid_name(slug) {
                    return Some(slug.to_string());
                }
            }
        }
    }
    Some(thread_worktree_slug(conversation_id))
}

pub(crate) fn load_project_memory(
    worktree_root: Option<&Path>,
    project_root: &Path,
    extra_context_files: &[String],
) -> Option<String> {
    let mut candidates = vec![
        ".args0/memory.md".to_string(),
        "AGENTS.md".to_string(),
        "CLAUDE.md".to_string(),
    ];
    for raw in extra_context_files {
        let trimmed = raw.trim().replace('\\', "/");
        if trimmed.is_empty() || trimmed.contains('\0') {
            continue;
        }
        let raw_path = Path::new(&trimmed);
        if raw_path.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            continue;
        }
        let norm = normalize_rel_path(&trimmed);
        if norm.is_empty()
            || norm == ".git"
            || norm.starts_with(".git/")
            || candidates.iter().any(|existing| existing == &norm)
        {
            continue;
        }
        candidates.push(norm);
    }

    let mut seen_canonical: HashSet<PathBuf> = HashSet::new();
    let mut sections = Vec::new();
    for rel in candidates {
        let wt_candidate = worktree_root.map(|w| w.join(&rel)).filter(|p| p.is_file());
        let repo_candidate = project_root.join(&rel);
        let chosen = if let Some(wp) = wt_candidate {
            wp
        } else if repo_candidate.is_file() {
            repo_candidate
        } else {
            continue;
        };

        let canon = chosen.canonicalize().unwrap_or_else(|_| chosen.clone());
        if !seen_canonical.insert(canon) {
            continue;
        }

        let Ok(raw) = std::fs::read_to_string(&chosen) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        sections.push(format!("### {rel}\n{trimmed}"));
    }

    if sections.is_empty() {
        return None;
    }

    let combined = sections.join("\n\n");
    if combined.len() <= MAX_PROJECT_MEMORY_BYTES {
        return Some(combined);
    }
    let mut end = MAX_PROJECT_MEMORY_BYTES;
    while end > 0 && !combined.is_char_boundary(end) {
        end -= 1;
    }
    Some(combined[..end].to_string())
}
