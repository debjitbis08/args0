use crate::state::{
    ActiveRunState, ActiveRunView, AppState, LiveSessionEntry, PendingPermissionEntry,
    PendingPermissionView, ToolCallState,
};
use args0_acp::client::{
    binary_exists, resolve_effective_command, AcpEvent, AcpSession, PermissionDecision,
    PermissionRequest, ProviderCatalog,
};
use args0_acp::worktree::TurnDiff;
use args0_core::config::ProjectConfig;
use args0_core::models::{
    stable_thread_window, GitPolicy, Message, MessageKind, Role, SessionMode, TokenUsage,
};
use args0_core::optimizer::OptimizationPipeline;
use args0_core::packet::assemble_packet_with_diffs;
use args0_core::parser::parse_tokens;
use args0_core::verdict::{extract_explicit_verdict, extract_ledger_entries, extract_verdict};
use args0_store::db::SavedAgentSession;
use chrono::Utc;
use serde_json::Value;
use std::collections::HashMap;
use tokio::sync::{oneshot, watch};
use uuid::Uuid;

const MAX_PROJECT_MEMORY_BYTES: usize = 8192;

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

pub fn spawn_dispatch(
    state: AppState,
    conversation_id: String,
    content: String,
    mode_override: Option<SessionMode>,
) {
    let cfg = state.config_snapshot();
    let parsed = parse_tokens(&content);
    let target_roles = if parsed.roles.is_empty() {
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
            let inv_id = inv_msg.id;
            tokio::spawn(async move {
                run_role_dispatch(st, conv, inv_id, role, text, refs, mode).await;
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

pub async fn run_role_dispatch(
    state: AppState,
    conversation_id: String,
    invocation_id: i64,
    role: Role,
    content: String,
    refs: Vec<i64>,
    mode_override: Option<SessionMode>,
) -> Option<Message> {
    let cfg = state.config_snapshot();
    let effective_mode = mode_override.unwrap_or_else(|| role.default_mode.clone());
    let run_id = Uuid::new_v4().to_string();
    let run8 = &run_id[..8];

    // Serialize turns targeting the same persistent `Continue` (conversation, role) session.
    let mut slot_guard = if effective_mode == SessionMode::Continue {
        let slot = state.sessions.slot(&conversation_id, &role.name);
        Some(slot.lock_owned().await)
    } else {
        None
    };

    let wt_slug = match role.git_policy {
        GitPolicy::Scratch => format!("scratch-{run8}"),
        GitPolicy::WorkspaceRepo => "workspace-repo".to_string(),
        GitPolicy::ReviewGated | GitPolicy::BranchAuto => {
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
    };

    let wt = match state
        .worktrees
        .prepare_worktree(&wt_slug, &role.git_policy)
        .await
    {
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
                &refs,
                format!("Failed preparing worktree `{wt_slug}`: {err}"),
            );
        }
    };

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

    // Assemble & optimize minimal #ID packet (including bounded referenced diffs).
    let ref_msgs = state.store.get_messages_by_ids(&refs).unwrap_or_default();
    let mut ref_diffs = HashMap::new();
    for m in &ref_msgs {
        if let Some(hash) = &m.diff_blob {
            if let Ok(bytes) = state.blobs.get(hash) {
                ref_diffs.insert(m.id, String::from_utf8_lossy(&bytes).into_owned());
            }
        }
    }
    let project_memory = load_project_memory(&state.project_root);
    let packet = assemble_packet_with_diffs(
        &role,
        project_memory.as_deref(),
        &content,
        &ref_msgs,
        &ref_diffs,
        cfg.optimizer.max_tool_output_chars,
    );
    let pipeline = OptimizationPipeline::from_config(&cfg.optimizer);
    let (opt_packet, opt_report) = match pipeline.run(packet).await {
        Ok(res) => res,
        Err(err) => {
            if wt.ephemeral {
                let _ = state.worktrees.cleanup_worktree(&wt.path).await;
            }
            return persist_failure_message(
                &state,
                &conversation_id,
                invocation_id,
                &role,
                &effective_mode,
                &run_id,
                &wt.slug,
                &refs,
                format!("Packet optimization failed: {err}"),
            );
        }
    };
    let packet_blob = state.blobs.put(opt_packet.user_prompt.as_bytes()).ok();

    let Some(spec) = resolve_effective_command(&cfg.acp, &role.provider) else {
        if wt.ephemeral {
            let _ = state.worktrees.cleanup_worktree(&wt.path).await;
        }
        return persist_failure_message(
            &state,
            &conversation_id,
            invocation_id,
            &role,
            &effective_mode,
            &run_id,
            &wt.slug,
            &refs,
            format!(
                "No ACP command configured for provider `{}` in `.args0/config.toml`.",
                role.provider.as_str()
            ),
        );
    };

    if !binary_exists(&spec.program) {
        if wt.ephemeral {
            let _ = state.worktrees.cleanup_worktree(&wt.path).await;
        }
        return persist_failure_message(
            &state,
            &conversation_id,
            invocation_id,
            &role,
            &effective_mode,
            &run_id,
            &wt.slug,
            &refs,
            format!(
                "ACP binary `{}` for @{} ({}) was not found in PATH. Install it or update `[acp]` in `.args0/config.toml`.",
                spec.program,
                role.name,
                role.provider.as_str()
            ),
        );
    }

    let (cancel_tx, cancel_rx) = watch::channel(false);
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
        status: "running".into(),
        text: String::new(),
        thinking: String::new(),
        tool_calls: Vec::new(),
        usage: None,
        started_at: Utc::now().timestamp(),
    };

    {
        let mut runs = state.active_runs.lock().unwrap();
        runs.insert(
            run_id.clone(),
            ActiveRunState {
                view: initial_view.clone(),
                cancel_tx,
            },
        );
    }
    state.broadcast_json(&serde_json::json!({
        "type": "run_started",
        "run": initial_view,
    }));

    // Acquire live session (Continue) or spawn fresh session.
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

    let (mut session, include_system, prior_turns) = match session_setup {
        Ok(res) => res,
        Err(err) => {
            remove_active_run(&state, &run_id);
            if wt.ephemeral {
                let _ = state.worktrees.cleanup_worktree(&wt.path).await;
            }
            let msg = persist_failure_message(
                &state,
                &conversation_id,
                invocation_id,
                &role,
                &effective_mode,
                &run_id,
                &wt.slug,
                &refs,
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

    let prompt_text = opt_packet.render_prompt(include_system, &prior_turns);
    let auto_approve = role
        .auto_approve_permissions
        .unwrap_or(cfg.acp.auto_approve_permissions);

    let run_id_evt = run_id.clone();
    let state_evt = state.clone();
    let run_id_perm = run_id.clone();
    let conv_perm = conversation_id.clone();
    let role_perm = role.name.clone();
    let state_perm = state.clone();

    let prompt_result = session
        .prompt(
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
        )
        .await;

    // Session lifecycle cleanup.
    let (final_text, stop_reason, mut usage, error_str) = match prompt_result {
        Ok(outcome) => {
            let cancelled = outcome.stop_reason == "cancelled";
            if effective_mode == SessionMode::Continue && !cancelled && session.is_alive() {
                if let Some(guard) = slot_guard.as_mut() {
                    **guard = Some(LiveSessionEntry {
                        session,
                        worktree_path: wt.path.clone(),
                    });
                } else {
                    session.close_session().await;
                    let _ = session.shutdown().await;
                }
            } else {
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

    let finished_view = remove_active_run(&state, &run_id);

    // Capture per-turn git diff.
    let turn_diff = if wt.is_git {
        if let Some(ref from_tree) = before_tree {
            match state.worktrees.snapshot_tree(&wt.path).await {
                Ok(to_tree) => state
                    .worktrees
                    .diff_trees(&wt.path, from_tree, &to_tree, wt.base_commit.clone())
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

    let (diff_blob, diff_meta) = extract_diff_blob(&state, turn_diff.as_ref());

    if wt.ephemeral {
        let _ = state.worktrees.cleanup_worktree(&wt.path).await;
    }

    let saved_estimate = (opt_report.chars_before.saturating_sub(opt_report.chars_after) / 4) as u64;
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
    meta.insert("run_id".into(), Value::String(run_id.clone()));
    meta.insert("invocation_id".into(), Value::from(invocation_id));
    meta.insert(
        "provider".into(),
        Value::String(role.provider.as_str().to_string()),
    );
    if let Some(ref model) = role.model {
        meta.insert("model".into(), Value::String(model.clone()));
    }
    if let Some(ref level) = role.thinking_level {
        meta.insert("thinking_level".into(), Value::String(level.clone()));
    }
    if let Some(ref mode) = role.agent_mode {
        meta.insert("agent_mode".into(), Value::String(mode.clone()));
    }
    if let Ok(mode_val) = serde_json::to_value(&effective_mode) {
        meta.insert("session_mode".into(), mode_val);
    }
    meta.insert("stop_reason".into(), Value::String(stop_reason.clone()));
    meta.insert("worktree".into(), Value::String(wt.slug.clone()));
    if let Some(ref base) = wt.base_commit {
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
    if let Some(view) = &finished_view {
        if !view.tool_calls.is_empty() {
            if let Ok(tcs) = serde_json::to_value(&view.tool_calls) {
                meta.insert("tool_calls".into(), tcs);
            }
        }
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

    if let Some(err) = error_str {
        meta.insert("error".into(), Value::String(err));
    }
    for (k, v) in diff_meta {
        meta.insert(k, v);
    }

    let stored = state
        .store
        .insert_message(
            &conversation_id,
            MessageKind::Result,
            Some(&role.name),
            &final_text,
            &refs,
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
                    &conversation_id,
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
) -> anyhow::Result<(AcpSession, bool, Vec<args0_core::models::Turn>)> {
    if *effective_mode == SessionMode::Continue {
        if let Some(guard) = slot_guard {
            if let Some(mut live) = guard.take() {
                if live.session.is_alive() && live.worktree_path == wt_path {
                    return Ok((live.session, false, Vec::new()));
                }
                live.session.close_session().await;
                let _ = live.session.shutdown().await;
            }
        }

        let mut session = AcpSession::spawn(spec, wt_path).await?;
        session.initialize().await?;

        let wt_str = wt_path.to_string_lossy().into_owned();
        if let Ok(Some(saved)) = state.store.get_agent_session(conversation_id, &role.name) {
            if saved.worktree_path == wt_str
                && saved.provider == role.provider.as_str()
                && session.supports_load_session()
                && session.load_session(&saved.acp_session_id, wt_path).await?
            {
                let applied = session.apply_role_config(role).await;
                maybe_update_catalog_from_session(state, role, &spec.program, &session, applied.as_ref());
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
                return Ok((session, false, Vec::new()));
            }
        }

        let init = session.new_session_detailed(wt_path).await?;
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
        let windowed = stable_thread_window(
            &turns,
            cfg.optimizer.max_thread_turns,
            cfg.optimizer.thread_step,
        )
        .to_vec();

        return Ok((session, true, windowed));
    }

    let mut session = AcpSession::spawn(spec, wt_path).await?;
    session.initialize().await?;
    session.new_session_detailed(wt_path).await?;
    let applied = session.apply_role_config(role).await;
    maybe_update_catalog_from_session(state, role, &spec.program, &session, applied.as_ref());
    Ok((session, true, Vec::new()))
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

fn remove_active_run(state: &AppState, run_id: &str) -> Option<ActiveRunView> {
    state
        .active_runs
        .lock()
        .unwrap()
        .remove(run_id)
        .map(|s| s.view)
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
    refs: &[i64],
    error_text: String,
) -> Option<Message> {
    let mut meta = HashMap::new();
    meta.insert("run_id".into(), Value::String(run_id.to_string()));
    meta.insert("invocation_id".into(), Value::from(invocation_id));
    meta.insert(
        "provider".into(),
        Value::String(role.provider.as_str().to_string()),
    );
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

fn load_project_memory(project_root: &std::path::Path) -> Option<String> {
    let path = project_root.join(".args0").join("memory.md");
    let raw = std::fs::read_to_string(path).ok()?;
    if raw.len() <= MAX_PROJECT_MEMORY_BYTES {
        return Some(raw);
    }
    let mut end = MAX_PROJECT_MEMORY_BYTES;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    Some(raw[..end].to_string())
}
