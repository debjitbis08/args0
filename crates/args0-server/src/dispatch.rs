pub(crate) mod relations_live;
use relations_live::{changed_paths_since, dirty_paths, live_relations, RelationObservation, RelationStatus};
use args0_core::entry_points::{append_relation_rows, bare_symbol_name, ChangeSide, ChangedSymbol, RelationIndex};
use crate::repo_index::AnalysisPathPolicy;
use crate::evidence_cache;
use crate::mcp::McpTurnContext;
use crate::runner::protocol::{RunnerDispatchRequest, RunnerStreamEvent};
use crate::runner::{McpToolCallback, McpToolReply, PermissionCallback, QuestionCallback, RunnerNode};
use crate::state::{
    ActiveRunState, ActiveRunView, AppState, ColdResume, LiveSessionEntry, PendingPermissionEntry,
    PendingPermissionView, PendingQuestionEntry, PendingQuestionView, ToolCallState,
};
use args0_acp::client::{
    binary_exists, encode_base64, resolve_effective_command, resolve_provider_isolation_for_cwd,
    AcpEvent, AcpSession, PermissionDecision, PermissionRequest, PromptContentBlock,
    ProviderCatalog,
};
use args0_acp::worktree::{scratch_worktree_slug, thread_worktree_slug, TurnDiff};
use args0_core::config::{expand_worktree_env, ProjectConfig};
use args0_core::entry_points::{
    assign_entry_point_experiment, build_thread_working_set,
    evaluate_entry_points, extract_prompt_query, extract_symbols, score_turn_outcome, TargetBasis,
    TurnOutcomeMetrics, EntryPointExperimentArm, build_strategy_review_card,
    EntryPointMode, EntryPointPlan, IndexedFile, RepoAnalysisSnapshot, ReviewEntryFile,
};
use args0_core::git_diff::split_unified_diff_sections;
use args0_core::interaction::{
    extract_delegation_blocks, extract_question_blocks, DelegationProvenance, QaInteractionRecord,
    QuestionPrompt, QuestionResponse,
};
use args0_core::models::{
    AttachmentKind, GitPolicy, Message, MessageAttachment, MessageKind, ReviewSlot, ReviewStrategy,
    Role, RoleClass, SessionMode, TokenUsage, Turn, VerdictSchema, WorktreeScope,
};
use args0_core::optimizer::{OptimizationPipeline, OptimizationReport};
use args0_core::packet::{
    assemble_packet_with_options, format_worktree_prepack, ContextPacket, PacketAssembleOptions,
    ReviewerPrepack, WorktreeContext,
};
use args0_core::parser::parse_tokens;
use args0_core::policy::normalize_rel_path;
use args0_core::verdict::{extract_explicit_verdict, extract_ledger_entries, extract_verdict};
use args0_store::db::{SavedAgentSession, TokenLedgerEntry};
use chrono::Utc;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

const MAX_PROJECT_MEMORY_BYTES: usize = 24_576;

struct PendingPermCleanup {
    state: AppState,
    request_id: String,
    run_id: String,
    /// Why the prompt went away without a user answer (e.g. `timeout`, `withdrawn`).
    reason: Option<&'static str>,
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
                // `withdrawn` = the agent (or turn) gave up on it before the user answered.
                "reason": self.reason.unwrap_or("withdrawn"),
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

/// Forgets a deferred cancel for a run that ends without registering (e.g. it failed
/// while preparing its worktree).
struct PendingCancelCleanup {
    state: AppState,
    run_id: String,
}

impl Drop for PendingCancelCleanup {
    fn drop(&mut self) {
        self.state.forget_pending_cancel(&self.run_id);
    }
}

/// Holds one "turn in flight" count on a thread's [`crate::thread_queue::ThreadQueue`].
/// Foreground turns block every queued message; background delegated turns block only their
/// own role. Take the count synchronously *before* spawning a turn so the thread never looks
/// idle between one turn ending and a turn it spawned starting.
pub struct ThreadBusyGuard {
    state: AppState,
    conversation_id: String,
    background_role: Option<String>,
}

impl ThreadBusyGuard {
    pub fn enter(state: &AppState, conversation_id: &str) -> Self {
        state.thread_queue.enter(conversation_id);
        Self {
            state: state.clone(),
            conversation_id: conversation_id.to_string(),
            background_role: None,
        }
    }

    /// Marks a delegated child as background work. It keeps the thread active without
    /// preventing messages for other roles from dispatching after the requester finishes.
    pub fn enter_background(state: &AppState, conversation_id: &str, role: &str) -> Self {
        state.thread_queue.enter_background(conversation_id, role);
        Self {
            state: state.clone(),
            conversation_id: conversation_id.to_string(),
            background_role: Some(role.to_string()),
        }
    }

    /// Wraps a foreground busy count the queue already took (from `admit` / `exit`).
    fn adopt(state: &AppState, conversation_id: &str) -> Self {
        Self {
            state: state.clone(),
            conversation_id: conversation_id.to_string(),
            background_role: None,
        }
    }
}

impl Drop for ThreadBusyGuard {
    fn drop(&mut self) {
        let coalesce = self
            .state
            .config_snapshot()
            .optimizer
            .session
            .coalesce_queued_messages;
        let next = if let Some(role) = self.background_role.as_deref() {
            self.state.thread_queue.exit_background_with_coalesce(
                &self.conversation_id,
                role,
                coalesce,
            )
        } else {
            self.state
                .thread_queue
                .exit_with_coalesce(&self.conversation_id, coalesce)
        };
        let Some(next) = next else {
            return;
        };
        let guard = ThreadBusyGuard::adopt(&self.state, &self.conversation_id);
        broadcast_thread_queue(&self.state, &self.conversation_id);
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let st = self.state.clone();
                handle.spawn(async move { dispatch_queued(st, next, guard) });
            }
            Err(_) => tracing::warn!(
                conversation = %self.conversation_id,
                "Dropping queued message: no async runtime to dispatch it"
            ),
        }
    }
}

/// Broadcasts the current queued messages for one thread.
/// The `revision` is read together with the items, so clients can drop updates that arrive
/// out of order.
pub fn broadcast_thread_queue(state: &AppState, conversation_id: &str) {
    let (revision, queue) = state.thread_queue.list(conversation_id);
    state.broadcast_json(&serde_json::json!({
        "type": "queue_updated",
        "conversation_id": conversation_id,
        "revision": revision,
        "queue": queue,
    }));
}

/// Broadcasts and, if the thread had gone idle, dispatches after a claim was released.
fn handle_released_claim(state: &AppState, released: crate::thread_queue::Released) {
    let Some(conv) = released.conversation_id else {
        return;
    };
    broadcast_thread_queue(state, &conv);
    if let Some(next) = released.dispatch_now {
        let guard = ThreadBusyGuard::adopt(state, &conv);
        dispatch_queued(state.clone(), next, guard);
    }
}

pub(crate) fn dispatch_queued_now(state: AppState, msg: crate::thread_queue::QueuedMessage) {
    let busy = ThreadBusyGuard::enter(&state, &msg.conversation_id);
    dispatch_queued(state, msg, busy);
}

fn dispatch_queued(
    state: AppState,
    msg: crate::thread_queue::QueuedMessage,
    reserved: ThreadBusyGuard,
) {
    spawn_dispatch_inner(
        state,
        msg.conversation_id,
        msg.conversation_incarnation,
        msg.content,
        msg.explicit_roles,
        msg.mode,
        msg.runner_node,
        msg.tier,
        msg.binding_id,
        msg.attachments,
        msg.scratch,
        Some(reserved),
    );
}

/// Entry point for user-originated messages: runs now if the thread is idle, otherwise
/// queues the message (FIFO per thread) until every in-flight turn in the thread is done.
/// Queued messages are not persisted until they are dispatched.
pub fn submit_user_dispatch(
    state: AppState,
    conversation_id: String,
    content: String,
    explicit_roles: Option<Vec<String>>,
    mode_override: Option<SessionMode>,
    runner_override: Option<String>,
    deliver_mid_turn: bool,
) {
    submit_user_dispatch_with_route(
        state,
        conversation_id,
        content,
        explicit_roles,
        mode_override,
        runner_override,
        None,
        None,
        deliver_mid_turn,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn submit_user_dispatch_with_route(
    state: AppState,
    conversation_id: String,
    content: String,
    explicit_roles: Option<Vec<String>>,
    mode_override: Option<SessionMode>,
    runner_override: Option<String>,
    tier: Option<args0_core::models::ModelTier>,
    binding_id: Option<String>,
    deliver_mid_turn: bool,
) {
    submit_user_dispatch_with_attachments(
        state,
        conversation_id,
        content,
        explicit_roles,
        mode_override,
        runner_override,
        tier,
        binding_id,
        Vec::new(),
        deliver_mid_turn,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn submit_user_dispatch_with_attachments(
    state: AppState,
    conversation_id: String,
    content: String,
    explicit_roles: Option<Vec<String>>,
    mode_override: Option<SessionMode>,
    runner_override: Option<String>,
    tier: Option<args0_core::models::ModelTier>,
    binding_id: Option<String>,
    attachments: Vec<MessageAttachment>,
    deliver_mid_turn: bool,
) {
    let conversation_incarnation = state
        .store
        .get_conversation(&conversation_id)
        .ok()
        .flatten()
        .map(|c| c.incarnation);
    // Messages carrying attachments always run as their own turn (mid-turn steer is text-only).
    let effective_deliver_mid_turn = deliver_mid_turn && attachments.is_empty();
    let msg = crate::thread_queue::QueuedMessage {
        id: Uuid::new_v4().to_string(),
        conversation_id: conversation_id.clone(),
        content,
        explicit_roles,
        mode: mode_override,
        runner_node: runner_override,
        tier,
        binding_id,
        attachments,
        queued_at: Utc::now().timestamp_millis(),
        deliver_mid_turn: effective_deliver_mid_turn,
        seq: 0, // assigned by `admit`
        scratch: None,
        conversation_incarnation,
    };
    let default_role = state.config_snapshot().default_role;
    let run_now = state.thread_queue.admit_with_default_role(msg, &default_role);
    finish_admit(state, &conversation_id, run_now);
}

/// Broadcasts the updated queue and, if a queue mutation (cancel/update/invalidation)
/// unblocked the front message, dispatches it with the busy reservation already taken.
pub(crate) fn finish_queue_mutation(
    state: AppState,
    conversation_id: &str,
    dispatch_now: Option<crate::thread_queue::QueuedMessage>,
) {
    broadcast_thread_queue(&state, conversation_id);
    if let Some(next) = dispatch_now {
        let guard = ThreadBusyGuard::adopt(&state, conversation_id);
        dispatch_queued(state, next, guard);
    }
}

/// Completes `ThreadQueue::admit`: dispatches the message it handed back, if any, else
/// broadcasts the updated queue.
pub(crate) fn finish_admit(
    state: AppState,
    conversation_id: &str,
    run_now: Option<crate::thread_queue::QueuedMessage>,
) {
    match run_now {
        Some(run_now) => {
            let guard = ThreadBusyGuard::adopt(&state, conversation_id);
            dispatch_queued(state, run_now, guard);
        }
        None => broadcast_thread_queue(&state, conversation_id),
    }
}

/// Roles a queued message would be dispatched to (same rule as `spawn_dispatch_inner`).
fn queued_target_roles(msg: &crate::thread_queue::QueuedMessage, default_role: &str) -> Vec<String> {
    if let Some(roles) = msg.explicit_roles.as_ref().filter(|r| !r.is_empty()) {
        return roles
            .iter()
            .map(|r| r.trim().trim_start_matches('@').trim().to_string())
            .collect();
    }
    let parsed = parse_tokens(&msg.content);
    if parsed.roles.is_empty() {
        vec![default_role.to_string()]
    } else {
        parsed.roles
    }
}

/// Whether a queued message can be delivered into a running turn of `running_role`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn mid_turn_injection(
    msg: &crate::thread_queue::QueuedMessage,
    running_role: &str,
    default_role: &str,
) -> crate::thread_queue::Injection {
    mid_turn_injection_for_run(msg, running_role, None, None, default_role)
}

/// Whether a queued message can be delivered into a running turn of `(running_role, binding_id, tier)`.
pub(crate) fn mid_turn_injection_for_run(
    msg: &crate::thread_queue::QueuedMessage,
    running_role: &str,
    running_binding_id: Option<&str>,
    running_tier: Option<args0_core::models::ModelTier>,
    default_role: &str,
) -> crate::thread_queue::Injection {
    use crate::thread_queue::Injection;
    let targets = queued_target_roles(msg, default_role);
    if !targets.iter().any(|r| r.eq_ignore_ascii_case(running_role)) {
        return Injection::Skip;
    }
    let binding_mismatch = msg.binding_id.as_deref().is_some_and(|wanted| {
        !running_binding_id.is_some_and(|running| running.eq_ignore_ascii_case(wanted))
    });
    let tier_mismatch = msg
        .tier
        .is_some_and(|wanted| !running_tier.is_some_and(|running| running == wanted));
    let overrides = msg.runner_node.is_some()
        || msg.mode.as_ref().is_some_and(|m| *m != SessionMode::Continue)
        || binding_mismatch
        || tier_mismatch;
    if !msg.deliver_mid_turn || !msg.attachments.is_empty() || targets.len() > 1 || overrides {
        return Injection::Block;
    }
    Injection::Deliver
}

/// Queued user messages claimed for delivery into a running turn. Dropping it without
/// [`MidTurnDelivery::confirm`] (the tool result never went out, the request was dropped,
/// the remote write failed) puts the messages back at the front of the queue.
pub struct MidTurnDelivery {
    state: AppState,
    claim_id: u64,
    messages: Vec<crate::thread_queue::QueuedMessage>,
    role: String,
    via_tool: String,
    can_lookup_ids: bool,
    settled: bool,
}

impl MidTurnDelivery {
    /// Call right before sending: `true` hands the claim to the caller's transport (the run
    /// ending can no longer requeue it; confirm or drop this to settle it), `false` means it
    /// was released or cleared and the plain result must be sent instead.
    pub fn begin_transmit(&self) -> bool {
        self.state.thread_queue.begin_transmit(self.claim_id)
    }

    /// Text shown to the agent (appended to the tool result).
    pub fn notice(&self) -> String {
        format_mid_turn_notice(&self.messages, self.can_lookup_ids)
    }

    /// Result value for `check_user_messages`.
    pub fn inbox_value(&self) -> Value {
        serde_json::json!({
            "messages": self.messages.iter().map(|m| m.content.clone()).collect::<Vec<_>>(),
            "note": self.notice(),
        })
    }

    /// Call once the tool result carrying the messages has been handed to the transport.
    /// Records each message in the thread as a note delivered mid-turn.
    pub fn confirm(mut self) {
        self.settled = true;
        let Some(crate::thread_queue::Confirmed { claim, dispatch_now }) =
            self.state.thread_queue.confirm_claim(self.claim_id)
        else {
            // Released first (its run ended): the messages are queued again.
            tracing::warn!(via = %self.via_tool, "Mid-turn delivery confirmed after its claim was released");
            return;
        };
        for m in &claim.messages {
            let parsed = parse_tokens(&m.content);
            let mut meta = HashMap::new();
            meta.insert("mid_turn_delivery".into(), Value::Bool(true));
            meta.insert("delivered_to_role".into(), Value::String(self.role.clone()));
            meta.insert("delivered_to_run".into(), Value::String(claim.run_id.clone()));
            meta.insert("delivered_via".into(), Value::String(self.via_tool.clone()));
            match self.state.store.insert_message(
                &claim.conversation_id,
                MessageKind::Note,
                None,
                &m.content,
                &parsed.refs,
                None,
                None,
                None,
                &meta,
            ) {
                Ok(note) => self
                    .state
                    .broadcast_json(&serde_json::json!({ "type": "message", "message": note })),
                Err(err) => tracing::error!(
                    conversation = %claim.conversation_id,
                    run = %claim.run_id,
                    error = %err,
                    "Delivered a user message mid-turn but failed to record it in the thread"
                ),
            }
        }
        tracing::info!(
            conversation = %claim.conversation_id,
            run = %claim.run_id,
            count = claim.messages.len(),
            via = %self.via_tool,
            "Delivered queued user message(s) mid-turn"
        );
        // This claim may have been holding the thread after its run ended; resume draining.
        handle_released_claim(
            &self.state,
            crate::thread_queue::Released {
                conversation_id: Some(claim.conversation_id),
                dispatch_now,
            },
        );
    }
}

impl crate::runner::PendingDelivery for MidTurnDelivery {
    fn begin_transmit(&self) -> bool {
        MidTurnDelivery::begin_transmit(self)
    }

    fn settle(self: Box<Self>, sent: bool) {
        if sent {
            self.confirm();
        }
        // Otherwise dropping it requeues the messages.
    }
}

/// Builds the remote-runner reply for a hub tool result, folding in a mid-turn delivery
/// (remote runners render the whole value as the tool result, so this also works with
/// runners that predate mid-turn delivery).
pub(crate) fn remote_tool_reply(
    tool_name: &str,
    res: std::result::Result<Value, String>,
    delivery: Option<MidTurnDelivery>,
) -> McpToolReply {
    let plain = |r: std::result::Result<Value, String>| match r {
        Ok(val) => serde_json::json!({ "ok": val }),
        Err(err) => serde_json::json!({ "error": err }),
    };
    let Some(d) = delivery else {
        return McpToolReply::plain(plain(res));
    };
    let value = if is_inbox_tool(tool_name) {
        serde_json::json!({ "ok": d.inbox_value() })
    } else {
        match &res {
            Ok(val) => serde_json::json!({ "ok": {
                "result": val,
                "args0_user_message": d.notice(),
            } }),
            Err(err) => serde_json::json!({ "error": format!("{err}\n\n{}", d.notice()) }),
        }
    };
    McpToolReply {
        value,
        fallback: Some(plain(res)),
        delivery: Some(Box::new(d)),
    }
}

impl Drop for MidTurnDelivery {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        tracing::warn!(via = %self.via_tool, "Mid-turn delivery not sent; returning message(s) to the queue");
        let released = self.state.thread_queue.release_claim(self.claim_id);
        handle_released_claim(&self.state, released);
    }
}

/// Claims queued user messages for delivery into `run_id`, if that run can unambiguously
/// receive them: it is active and not cancelled, it is the only active run of its role in
/// the thread, and it isn't a cold-reviewer run (which only sees explicitly cited refs).
/// Every delivery path (tool results, `check_user_messages`, local and remote) uses this.
pub fn claim_mid_turn_messages(
    state: &AppState,
    conversation_id: &str,
    role: &Role,
    run_id: &str,
    via_tool: &str,
) -> Option<MidTurnDelivery> {
    let default_role = state.config_snapshot().default_role;
    // Held while claiming so the run can't end (and release its claims) in between.
    let runs = state.active_runs.lock().unwrap();
    let run = runs.get(run_id)?;
    if *run.cancel_tx.borrow()
        || run.view.cold_reviewer_enforced
        || run.view.ephemeral_session
        || run.view.conversation_id != conversation_id
    {
        return None;
    }
    let same_role_runs = runs
        .values()
        .filter(|r| {
            r.view.conversation_id == conversation_id
                && !r.view.ephemeral_session
                && r.view.role.eq_ignore_ascii_case(&role.name)
        })
        .count();
    if same_role_runs != 1 {
        return None;
    }
    let running_binding = run.view.binding_id.clone();
    let running_tier = run.view.tier;
    let (claim_id, messages) = state
        .thread_queue
        .claim_for_injection(conversation_id, run_id, |m| {
            mid_turn_injection_for_run(
                m,
                &role.name,
                running_binding.as_deref(),
                running_tier,
                &default_role,
            )
        })?;
    drop(runs);
    broadcast_thread_queue(state, conversation_id);
    Some(MidTurnDelivery {
        state: state.clone(),
        claim_id,
        messages,
        role: role.name.clone(),
        via_tool: via_tool.to_string(),
        can_lookup_ids: role.can_search_records,
        settled: false,
    })
}

/// The text an agent sees for messages delivered mid-turn.
pub fn format_mid_turn_notice(
    msgs: &[crate::thread_queue::QueuedMessage],
    can_lookup_ids: bool,
) -> String {
    let (what, pronoun) = if msgs.len() == 1 {
        ("a new message".to_string(), "it")
    } else {
        (format!("{} new messages", msgs.len()), "them")
    };
    let mut out = format!(
        "[args0 user message] The user sent {what} while you were working. Treat {pronoun} as updated instructions from the user and take {pronoun} into account before continuing."
    );
    if can_lookup_ids {
        out.push_str(" Look up any #IDs with `ledger_get`.");
    }
    for (i, m) in msgs.iter().enumerate() {
        out.push_str(&format!("\n\n--- message {} ---\n{}", i + 1, m.content.trim()));
    }
    out
}

/// `check_user_messages` returns delivered messages as its own result; every other tool
/// carries them as an extra notice.
pub fn is_inbox_tool(tool_name: &str) -> bool {
    tool_name == "check_user_messages"
}

#[cfg_attr(not(test), allow(dead_code))]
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

/// Dispatches immediately, bypassing the thread queue (turns still wait for the
/// worktree / session locks). User messages should go through [`submit_user_dispatch`].
pub fn spawn_dispatch_with_roles(
    state: AppState,
    conversation_id: String,
    content: String,
    explicit_roles: Option<Vec<String>>,
    mode_override: Option<SessionMode>,
    runner_override: Option<String>,
) {
    spawn_dispatch_inner(
        state,
        conversation_id,
        None,
        content,
        explicit_roles,
        mode_override,
        runner_override,
        None,
        None,
        Vec::new(),
        None,
        None,
    );
}

fn persist_invocation(
    state: &AppState,
    conversation_id: &str,
    expected_incarnation: Option<&str>,
    primary_role: Option<&str>,
    content: &str,
    refs: &[i64],
    attachments: &[MessageAttachment],
) -> Option<(Message, String)> {
    let mut meta: HashMap<String, Value> = HashMap::new();
    if !attachments.is_empty() {
        if let Ok(val) = serde_json::to_value(attachments) {
            meta.insert("attachments".to_string(), val);
        }
    }
    let (inv_msg, incarnation) = match expected_incarnation {
        Some(inc) => match state.store.insert_message_for_incarnation(
            conversation_id,
            inc,
            MessageKind::Invocation,
            primary_role,
            content,
            refs,
            None,
            None,
            None,
            &meta,
        ) {
            Ok(Some(m)) => (m, inc.to_owned()),
            Ok(None) => return None,
            Err(err) => {
                tracing::error!(error = %err, "Failed persisting invocation message");
                return None;
            }
        },
        None => match state.store.insert_message_with_incarnation(
            conversation_id,
            MessageKind::Invocation,
            primary_role,
            content,
            refs,
            None,
            None,
            None,
            &meta,
        ) {
            Ok(Some((m, inc))) => (m, inc),
            Ok(None) => return None,
            Err(err) => {
                tracing::error!(error = %err, "Failed persisting invocation message");
                return None;
            }
        },
    };

    state.broadcast_json(&serde_json::json!({
        "type": "message",
        "message": inv_msg,
    }));

    // Threads created without a title are named from their first prompt.
    crate::thread_title::name_new_thread(state, conversation_id, content);

    Some((inv_msg, incarnation))
}

/// Reviewers without an explicit strategy, in declared order (never completion
/// order). Their positions become `ReviewSlot`s for strategy allocation.
fn review_group(roles: &[Role], target_roles: &[String]) -> Vec<String> {
    let mut group: Vec<String> = Vec::new();
    for role in target_roles
        .iter()
        .filter_map(|name| roles.iter().find(|r| r.name.eq_ignore_ascii_case(name)))
        .filter(|r| r.role_class == RoleClass::Reviewer && r.review_strategy.is_none())
    {
        if !group.contains(&role.name) {
            group.push(role.name.clone());
        }
    }
    group
}

/// `reserved` is the busy count a queued message was admitted with. It is released when
/// this returns, after each role's turn has taken its own count.
#[allow(clippy::too_many_arguments)]
fn spawn_dispatch_inner(
    state: AppState,
    conversation_id: String,
    expected_incarnation: Option<String>,
    content: String,
    explicit_roles: Option<Vec<String>>,
    mode_override: Option<SessionMode>,
    runner_override: Option<String>,
    requested_tier: Option<args0_core::models::ModelTier>,
    explicit_binding_id: Option<String>,
    attachments: Vec<MessageAttachment>,
    expected_scratch: Option<(String, u64)>,
    reserved: Option<ThreadBusyGuard>,
) {
    // Scratch results have one explicit recipient. Serialize even invocation persistence
    // with rotation, including when SendQueuedNow bypasses the busy queue.
    if let Some((slug, generation)) = expected_scratch {
        let Some([name]) = explicit_roles.as_deref() else { return };
        let Some(role) = state.config_snapshot().roles.iter().find(|r|
            r.name.eq_ignore_ascii_case(name) && r.git_policy == GitPolicy::Scratch
        ).cloned() else { return };
        if scratch_worktree_slug(&conversation_id, &role.name) != slug
            || !crate::checks::is_scratch_generation_current(&state, &slug, generation)
        {
            tracing::info!(%slug, "dropping stale queued scratch result");
            return;
        }
        tokio::spawn(async move {
            let _reserved = reserved;
            let run_id = Uuid::new_v4().to_string();
            let guard = state.worktree_locks.acquire(&slug, &run_id, None).await;
            if !crate::checks::is_scratch_generation_current(&state, &slug, generation) {
                tracing::info!(%slug, "dropping scratch result after rotation");
                return;
            }
            let refs = parse_tokens(&content).refs;
            let Some((inv, incarnation)) = persist_invocation(
                &state,
                &conversation_id,
                expected_incarnation.as_deref(),
                Some(&role.name),
                &content,
                &refs,
                &attachments,
            ) else {
                return;
            };
            let prov = DelegationProvenance { requested_tier, explicit_binding_id, ..Default::default() };
            dispatch_single_role(
                state,
                conversation_id,
                Some(incarnation),
                inv.id,
                role,
                content,
                refs,
                mode_override,
                runner_override,
                prov,
                Some(run_id),
                Some(guard),
            )
            .await;
        });
        return;
    }
    let _reserved = reserved;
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
    let Some((inv_msg, incarnation)) = persist_invocation(
        &state,
        &conversation_id,
        expected_incarnation.as_deref(),
        primary_role,
        &content,
        &parsed.refs,
        &attachments,
    ) else {
        return;
    };

    let review_group = review_group(&cfg.roles, &target_roles);
    for role_name in target_roles {
        if let Some(role) = cfg
            .roles
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case(&role_name))
            .cloned()
        {
            let st = state.clone();
            let conv = conversation_id.clone();
            let inc = incarnation.clone();
            let text = content.clone();
            let refs = parsed.refs.clone();
            let mode = mode_override.clone();
            let runner = runner_override.clone();
            let inv_id = inv_msg.id;
            let parsed_target = parsed
                .role_targets
                .iter()
                .find(|t| t.role.eq_ignore_ascii_case(&role.name));
            let prov = DelegationProvenance {
                requested_tier: requested_tier.or_else(|| parsed_target.and_then(|t| t.tier)),
                explicit_binding_id: explicit_binding_id
                    .clone()
                    .or_else(|| parsed_target.and_then(|t| t.binding_id.clone())),
                review_slot: review_group
                    .iter()
                    .position(|name| *name == role.name)
                    .map(|index| ReviewSlot { index, size: review_group.len() }),
                ..Default::default()
            };
            let busy = ThreadBusyGuard::enter(&state, &conversation_id);
            tokio::spawn(async move {
                let _busy = busy;
                run_role_dispatch_with_incarnation(
                    st,
                    conv,
                    Some(inc),
                    inv_id,
                    role,
                    text,
                    refs,
                    mode,
                    runner,
                    prov,
                    None,
                )
                .await;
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
            if let Ok(Some(err_msg)) = state.store.insert_message_for_incarnation(
                &conversation_id,
                &incarnation,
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

#[allow(clippy::too_many_arguments, dead_code)]
pub fn run_role_dispatch(
    state: AppState,
    conversation_id: String,
    invocation_id: i64,
    role: Role,
    content: String,
    refs: Vec<i64>,
    mode_override: Option<SessionMode>,
    runner_override: Option<String>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Message>> + Send>> {
    run_role_dispatch_with_incarnation(
        state,
        conversation_id,
        None,
        invocation_id,
        role,
        content,
        refs,
        mode_override,
        runner_override,
        DelegationProvenance::default(),
        None,
    )
}

#[allow(clippy::too_many_arguments, dead_code)]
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
    run_role_dispatch_with_incarnation(
        state,
        conversation_id,
        None,
        invocation_id,
        role,
        content,
        refs,
        mode_override,
        runner_override,
        provenance,
        run_id_override,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_role_dispatch_with_incarnation(
    state: AppState,
    conversation_id: String,
    expected_incarnation: Option<String>,
    invocation_id: i64,
    role: Role,
    content: String,
    refs: Vec<i64>,
    mode_override: Option<SessionMode>,
    runner_override: Option<String>,
    provenance: DelegationProvenance,
    run_id_override: Option<String>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Message>> + Send>> {
    dispatch_single_role(
        state,
        conversation_id,
        expected_incarnation,
        invocation_id,
        role,
        content,
        refs,
        mode_override,
        runner_override,
        provenance,
        run_id_override,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn dispatch_single_role(
    state: AppState,
    conversation_id: String,
    expected_incarnation: Option<String>,
    invocation_id: i64,
    role: Role,
    content: String,
    refs: Vec<i64>,
    mode_override: Option<SessionMode>,
    runner_override: Option<String>,
    provenance: DelegationProvenance,
    run_id_override: Option<String>,
    scratch_guard: Option<crate::state::WorktreeLockGuard>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Message>> + Send>> {
    // Taken at call time (not first poll) so a caller that spawns this future keeps the
    // thread active without a gap and binds ownership to the admitted incarnation. Delegated
    // children are background work: once their requester is done, unrelated roles can run.
    let busy = if provenance.delegation_depth > 0 {
        ThreadBusyGuard::enter_background(&state, &conversation_id, &role.name)
    } else {
        ThreadBusyGuard::enter(&state, &conversation_id)
    };
    let captured_incarnation = expected_incarnation.or_else(|| {
        state
            .store
            .get_conversation(&conversation_id)
            .ok()
            .flatten()
            .map(|c| c.incarnation)
    });
    Box::pin(async move {
    let _busy = busy;
    let conversation_incarnation = captured_incarnation?;
    if !state
        .store
        .conversation_matches_incarnation(&conversation_id, &conversation_incarnation)
        .unwrap_or(false)
    {
        return None;
    }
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
    let _pending_cancel = PendingCancelCleanup {
        state: state.clone(),
        run_id: run_id.clone(),
    };
    let effective_chain_id = provenance
        .chain_id
        .clone()
        .unwrap_or_else(|| run_id.clone());
    let mut effective_provenance = provenance.clone();
    effective_provenance.chain_id = Some(effective_chain_id.clone());
    let run8 = &run_id[..8.min(run_id.len())];

    let now_ms = Utc::now().timestamp_millis();
    let warm_bindings = state
        .sessions
        .warm_bindings_for_role(&conversation_id, Some(&conversation_incarnation), &role.name);
    let saved_sessions = state
        .store
        .list_agent_sessions(&conversation_id, &role.name)
        .unwrap_or_default();
    let thread_binding_ids =
        crate::routing::collect_thread_binding_ids(&warm_bindings, &saved_sessions);
    let author_families = if role.role_class == RoleClass::Reviewer {
        let reviewer_roles: Vec<String> = cfg
            .roles
            .iter()
            .filter(|r| r.role_class == RoleClass::Reviewer)
            .map(|r| r.name.clone())
            .collect();
        state
            .store
            .recent_thread_author_families(&conversation_id, &reviewer_roles, 8)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let quotas_snapshot = state.provider_quotas.lock().unwrap().clone();
    let cooled_down_bindings = state.active_binding_cooldowns_for_role(&role, now_ms);
    let route_req = crate::routing::RouteRequest {
        explicit_binding_id: effective_provenance.explicit_binding_id.clone(),
        requested_tier: effective_provenance.requested_tier,
        effective_mode: effective_mode.clone(),
        allow_failover_on_explicit: false,
        slice_id: effective_provenance.slice_id.clone(),
        is_new_slice: effective_provenance.is_new_slice,
        warm_bindings,
        thread_binding_ids: thread_binding_ids.clone(),
        author_families: author_families.clone(),
        cooled_down_bindings,
        exclude_binding_ids: Vec::new(),
        now_ms,
        excluded_tier: effective_provenance.excluded_peer_tier,
    };
    let mut resolved = match crate::routing::resolve_role_binding(
        &role,
        &route_req,
        |provider, binding_runner| {
            if role.models.is_empty() {
                return true;
            }
            let effective_runner = runner_override
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| binding_runner.map(str::trim).filter(|s| !s.is_empty()))
                .or_else(|| role.runner_node.as_deref().map(str::trim).filter(|s| !s.is_empty()));
            if effective_runner.is_some_and(|n| !n.eq_ignore_ascii_case("local")) {
                return true;
            }
            resolve_effective_command(&cfg.acp, provider)
                .is_some_and(|s| binary_exists(&s.program))
        },
        &quotas_snapshot,
        &cfg.optimizer.session,
        &crate::routing::DeterministicScorer,
    ) {
        Ok(r) => r,
        Err(err_msg) => {
            return persist_failure_message(
                &state,
                &conversation_id,
                Some(&conversation_incarnation),
                invocation_id,
                &role,
                &effective_mode,
                &run_id,
                "route-error",
                "local",
                &refs,
                &effective_provenance,
                cold_reviewer_enforced,
                match effective_provenance.excluded_peer_tier {
                    Some(t) => format!(
                        "{err_msg} (peer-delegation guard excluded `{}` bindings: the delegating role already runs on that tier; implement in-thread or pick another tier)",
                        t.as_str()
                    ),
                    None => err_msg,
                },
            );
        }
    };
    let orig_role = role;
    let mut active_binding = resolved.binding.clone();
    let mut binding_config_sig = orig_role
        .materialized_config_signature_with_isolation(&active_binding, &cfg.acp.tool_isolation);
    let mut role = orig_role.materialize(&active_binding);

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
        GitPolicy::Scratch => scratch_worktree_slug(&conversation_id, &role.name),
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

    let fresh = effective_mode == SessionMode::Fresh;
    let scratch = role.git_policy == GitPolicy::Scratch;
    let is_ephemeral_session = is_delegated
        && !scratch
        && (fresh
            || !effective_provenance.write_paths.is_empty()
            || effective_provenance.read_only);
    // Queue admission lets Planner respond while a child is working. Asking for the
    // default exclusive lease here would serialize them again. Keep this turn read-only
    // through finalization, even if the writer finishes before Planner does.
    if !is_delegated
        && role.name.eq_ignore_ascii_case("Planner")
        && effective_scope == WorktreeScope::Thread
        && matches!(role.git_policy, GitPolicy::ReviewGated | GitPolicy::BranchAuto)
        && state.worktree_locks.has_active_writers(&wt_slug)
    {
        effective_provenance.read_only = true;
    }
    let lease_kind = classify_worktree_lease(
        &role,
        effective_scope,
        &content,
        is_delegated,
        &effective_provenance,
    );
    let lease_mode_label = if scratch {
        None
    } else {
        Some(lease_kind.mode_label().to_string())
    };
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let cancel_rx_mcp = cancel_tx.subscribe();
    let cancel_rx_q = cancel_tx.subscribe();

    // Scratch dispatch holds an exclusive hub lock (including through remote turns) so
    // rotations and cleanups cannot race. Non-scratch runs (both local and remote) acquire
    // a typed FIFO worktree lease (`ReadOnly`, `ScopedWrite`, or `ExclusiveWrite`).
    let mut _wt_lock = match scratch_guard {
        Some(guard) => Some(guard),
        None if scratch => Some(
            state
                .worktree_locks
                .acquire(&wt_slug, &run_id, effective_provenance.parent_run_id.as_deref())
                .await,
        ),
        None => {
            if state
                .pending_cancels
                .lock()
                .unwrap()
                .contains(run_id.as_str())
            {
                let _ = cancel_tx.send(true);
            }
            let wait_timeout = (cfg.workflow.lease_wait_timeout_secs > 0)
                .then(|| std::time::Duration::from_secs(cfg.workflow.lease_wait_timeout_secs));
            let remote_fence_ms =
                (cfg.workflow.remote_fence_timeout_secs.saturating_mul(1000)) as i64;
            let state_wait = state.clone();
            let run_id_wait = run_id.clone();
            match state
                .worktree_locks
                .acquire_lease(
                    &wt_slug,
                    &run_id,
                    effective_provenance.parent_run_id.as_deref(),
                    &role.name,
                    target_node != "local",
                    remote_fence_ms,
                    lease_kind.clone(),
                    wait_timeout,
                    Some(cancel_rx.clone()),
                    move |blockers| {
                        state_wait.broadcast_json(&serde_json::json!({
                            "type": "run_waiting_for_lease",
                            "run_id": run_id_wait,
                            "waiting_on_runs": blockers,
                        }));
                    },
                )
                .await
            {
                Ok(guard) => {
                    if target_node != "local" {
                        guard.set_remote_runner_node(&target_node);
                    }
                    Some(guard)
                }
                Err(err) => {
                    state.forget_pending_cancel(&run_id);
                    let err_msg = match err {
                        crate::state::LeaseAcquireError::Cancelled => {
                            CANCELLED_BEFORE_START.to_string()
                        }
                        other => format!("Could not acquire worktree lease on `{wt_slug}`: {other}"),
                    };
                    let msg = persist_failure_message(
                        &state,
                        &conversation_id,
                        Some(&conversation_incarnation),
                        invocation_id,
                        &role,
                        &effective_mode,
                        &run_id,
                        &wt_slug,
                        &target_node,
                        &refs,
                        &effective_provenance,
                        cold_reviewer_enforced,
                        err_msg,
                    );
                    state.broadcast_json(&serde_json::json!({
                        "type": "run_finished",
                        "run_id": run_id,
                        "message_id": msg.as_ref().map(|m| m.id),
                        "status": "cancelled",
                    }));
                    return msg;
                }
            }
        }
    };
    if !state
        .store
        .conversation_matches_incarnation(&conversation_id, &conversation_incarnation)
        .unwrap_or(false)
    {
        if let Some(ref mut g) = _wt_lock {
            g.mark_finalized();
        }
        return None;
    }
    if fresh && !is_ephemeral_session {
        state.sessions.reset_session(&conversation_id, &role.name, None).await;
        let _ = state.store.delete_agent_session_for_incarnation(
            &conversation_id, &conversation_incarnation, &role.name, None,
        );
    }
    let current_gen = if scratch && fresh {
        match crate::checks::rotate_scratch_generation(&state, &conversation_id, &wt_slug) {
            Ok(generation) => generation,
            Err(error) => {
                let err_text = format!(
                    "Failed to persist scratch snapshot generation for `{wt_slug}`: {error}"
                );
                let mut meta = HashMap::new();
                meta.insert("error".into(), Value::Bool(true));
                meta.insert("invocation_id".into(), Value::from(invocation_id));
                if let Ok(Some(err_msg)) = state.store.insert_message_for_incarnation(
                    &conversation_id,
                    &conversation_incarnation,
                    MessageKind::Result,
                    Some(&role.name),
                    &err_text,
                    &refs,
                    None,
                    None,
                    None,
                    &meta,
                ) {
                    state.broadcast_json(&serde_json::json!({
                        "type": "message",
                        "message": err_msg,
                    }));
                    return Some(err_msg);
                }
                return None;
            }
        }
    } else if scratch {
        crate::checks::current_scratch_generation(&state, &wt_slug)
    } else {
        0
    };
    if target_node != "local" {
        return run_remote_dispatch(
            &state,
            &cfg,
            &conversation_id,
            &conversation_incarnation,
            invocation_id,
            &role,
            &resolved,
            effective_scope,
            &content,
            &refs,
            &effective_mode,
            &run_id,
            &wt_slug,
            &target_node,
            &effective_provenance,
            cold_reviewer_enforced,
            &lease_kind,
            &mut _wt_lock,
        )
        .await;
    }

    let scratch_owner_key = format!("{conversation_id}#{conversation_incarnation}");
    if scratch {
        if let Ok(path) = state.worktrees.resolve_scratch_worktree_path(&wt_slug) {
            let owner = state.worktrees.scratch_owner(&wt_slug);
            let verified = owner.as_ref().is_some_and(|(id, name)| {
                (id == &conversation_id || id.starts_with(&format!("{conversation_id}#")))
                    && name.eq_ignore_ascii_case(&role.name)
            });
            let stale = owner.as_ref().is_none_or(|(id, _)| id != &scratch_owner_key)
                || state.worktrees.scratch_owner_generation(&wt_slug) != Some(current_gen);
            let failure = if !verified {
                Some(format!("Refusing to rotate unverified scratch worktree {wt_slug}"))
            } else if fresh || stale {
                if !fresh {
                    state.sessions.reset_session(&conversation_id, &role.name, None).await;
                    let _ = state.store.delete_agent_session_for_incarnation(
                        &conversation_id, &conversation_incarnation, &role.name, None,
                    );
                }
                let closing = crate::services::close_worktree(&state, &wt_slug).await;
                if !closing.ready_for_removal(&wt_slug) {
                    Some(format!(
                        "Refusing to rotate scratch worktree `{wt_slug}`: its services failed to stop ({})",
                        closing.services_stopped().err().unwrap_or("unknown error")
                    ))
                } else if let Err(err) = state.worktrees.cleanup_worktree(&path).await {
                    Some(format!("Failed removing scratch worktree {wt_slug}: {err}"))
                } else if path.exists() {
                    Some(format!("Failed removing scratch worktree {wt_slug}: directory still present"))
                } else {
                    state.worktrees.clear_scratch_owner(&wt_slug);
                    None
                }
            } else {
                None
            };
            if let Some(msg) = failure {
                return persist_failure_message(
                    &state, &conversation_id, Some(&conversation_incarnation), invocation_id, &role, &effective_mode, &run_id,
                    &wt_slug, "local", &refs, &effective_provenance, cold_reviewer_enforced, msg,
                );
            }
        }
    }

    // Ephemeral parallel slices acquire a bounded per-thread slice permit (`max_parallel_slices_per_thread`)
    // and bypass `SessionPool::slot` so N disjoint slices run simultaneously without wiping or
    // serializing on the warm `Continue` session.
    let _slice_permit = if is_ephemeral_session {
        match state
            .slice_permits
            .acquire(
                &conversation_id,
                &run_id,
                cfg.workflow.max_parallel_slices_per_thread,
                Some(cancel_rx.clone()),
            )
            .await
        {
            Some(p) => Some(p),
            None => {
                if let Some(ref mut g) = _wt_lock {
                    g.mark_finalized();
                }
                state.forget_pending_cancel(&run_id);
                let msg = persist_failure_message(
                    &state,
                    &conversation_id,
                    Some(&conversation_incarnation),
                    invocation_id,
                    &role,
                    &effective_mode,
                    &run_id,
                    &wt_slug,
                    "local",
                    &refs,
                    &effective_provenance,
                    cold_reviewer_enforced,
                    CANCELLED_BEFORE_START.to_string(),
                );
                state.broadcast_json(&serde_json::json!({
                    "type": "run_finished",
                    "run_id": run_id,
                    "message_id": msg.as_ref().map(|m| m.id),
                    "status": "cancelled",
                }));
                return msg;
            }
        }
    } else {
        None
    };

    // Serialize turns targeting the same (conversation, role, binding) warm session.
    let mut slot_guard = if is_ephemeral_session {
        None
    } else {
        let slot = state
            .sessions
            .slot(&conversation_id, &role.name, &active_binding.id);
        Some(slot.lock_owned().await)
    };

    let _prepare_lock = state.worktree_locks.prepare_lock(&wt_slug).await;
    let wt_res = if role.git_policy == GitPolicy::Scratch {
        let reused = if effective_mode == SessionMode::Continue {
            match state.worktrees.reuse_existing_scratch(&wt_slug, &scratch_owner_key, &role.name, Some(current_gen)).await {
                Ok(opt) => opt,
                Err(err) => {
                    tracing::warn!(
                        worktree = %wt_slug,
                        error = %err,
                        "Failed reusing existing scratch worktree; preparing fresh snapshot"
                    );
                    None
                }
            }
        } else {
            None
        };
        if let Some(existing) = reused {
            Ok(existing)
        } else if let Some(src_slug) = resolve_scratch_source_worktree(&state, &conversation_id, &refs) {
            prepare_scratch_with_requester_overlay(
                &state,
                &wt_slug,
                &src_slug,
                effective_provenance.parent_run_id.as_deref(),
            )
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
        Ok(h) => {
            if role.git_policy == GitPolicy::Scratch && h.freshly_created {
                if let Err(err) = state
                    .worktrees
                    .record_scratch_owner_with_generation(&h.slug, &scratch_owner_key, &role.name, current_gen)
                {
                    let _ = state.worktrees.cleanup_worktree(&h.path).await;
                    return persist_failure_message(
                        &state, &conversation_id, Some(&conversation_incarnation), invocation_id, &role, &effective_mode, &run_id,
                        &wt_slug, "local", &refs, &effective_provenance, cold_reviewer_enforced,
                        format!("Failed recording scratch owner: {err}"),
                    );
                }
            }
            h
        }
        Err(err) => {
            return persist_failure_message(
                &state,
                &conversation_id,
                Some(&conversation_incarnation),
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

    let mut expanded_env = expand_worktree_env(
        &cfg.worktree.env,
        &state.project_root,
        &state.data_dir,
        &wt.path,
        &wt.slug,
    );
    expanded_env
        .entry("GIT_OPTIONAL_LOCKS".to_string())
        .or_insert_with(|| "0".to_string());
    if let Some(target_dir) = expanded_env.get("CARGO_TARGET_DIR") {
        let p = Path::new(target_dir);
        if p.starts_with(&state.data_dir) {
            let _ = std::fs::create_dir_all(p);
        }
    }
    if wt.freshly_created && !scratch {
        state.worktree_locks.bump_checkout_generation(&wt.slug);
    }
    let (checkout_gen, already_prepared) = state.worktree_locks.preparation_status(&wt.slug);
    if scratch || wt.freshly_created || !already_prepared {
        if let Err(err) = state
            .worktrees
            .hydrate_worktree(&wt, &cfg.worktree, &expanded_env)
            .await
        {
            if let Some(ref mut g) = _wt_lock {
                g.mark_finalized();
            }
            if wt.ephemeral && wt.freshly_created {
                let closing = crate::services::close_worktree(&state, &wt.slug).await;
                if closing.ready_for_removal(&wt.slug) {
                    let _ = state.worktrees.cleanup_worktree(&wt.path).await;
                }
            }
            return persist_failure_message(
                &state,
                &conversation_id,
                Some(&conversation_incarnation),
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
    }

    // Seed `canonical_tree` AFTER hydration under `finalize_lock`, strictly before starting
    // the ACP session (`#887 B4`, `#895 Major 4`, `#906`).
    let (before_tree, turn_start_disk_tree) = if wt.is_git && !scratch {
        let mut canon = state.worktree_locks.finalize_lock(&wt.slug).await;
        let (cur_checkout_gen, cur_epoch) = state.worktree_locks.baseline_epoch_status(&wt.slug);
        let siblings = state.worktree_locks.sibling_writer_leases(&wt.slug, &run_id);
        let needs_seed = canon.canonical_tree.is_none()
            || canon.seeded_checkout_generation != cur_checkout_gen
            || canon.seeded_baseline_epoch != cur_epoch
            || (lease_kind.is_writer() && !canon.seeded_by_active_writer);
        let mut freshly_snapshotted = None;
        if needs_seed {
            if siblings.is_empty() {
                match state
                    .worktrees
                    .snapshot_tree_with_shadow(&wt.slug, &wt.path, cur_checkout_gen)
                    .await
                {
                    Ok(tree) => {
                        freshly_snapshotted = Some(tree.clone());
                        canon.canonical_tree = Some(tree);
                        canon.seeded_checkout_generation = cur_checkout_gen;
                        canon.seeded_baseline_epoch = cur_epoch;
                        canon.seeded_by_active_writer = lease_kind.is_writer();
                    }
                    Err(err) => {
                        tracing::warn!(worktree = %wt.slug, error = %err, "Failed seeding canonical_tree");
                    }
                }
            } else if canon.canonical_tree.is_none() {
                state.worktree_locks.request_resync_when_writers_drain(&wt.slug);
            }
        }
        let start_disk = if matches!(
            lease_kind,
            crate::state::WorktreeLeaseKind::ReadOnly
                | crate::state::WorktreeLeaseKind::ScopedWrite { .. }
        ) {
            match freshly_snapshotted {
                Some(t) => Some(t),
                None => state
                    .worktrees
                    .snapshot_tree_with_shadow(&wt.slug, &wt.path, cur_checkout_gen)
                    .await
                    .ok(),
            }
        } else {
            freshly_snapshotted
        };
        if !already_prepared {
            state.worktree_locks.mark_prepared(&wt.slug, checkout_gen);
        }
        (canon.canonical_tree.clone(), start_disk)
    } else if wt.is_git {
        match state.worktrees.snapshot_tree(&wt.path).await {
            Ok(tree) => (Some(tree.clone()), Some(tree)),
            Err(err) => {
                tracing::warn!(worktree = %wt.slug, error = %err, "Failed snapshotting pre-turn scratch worktree");
                (None, None)
            }
        }
    } else {
        if !already_prepared {
            state.worktree_locks.mark_prepared(&wt.slug, checkout_gen);
        }
        (None, None)
    };
    drop(_prepare_lock);

    // Register drop-safe unfinalized reconciler on `_wt_lock` (`#887 M2`, `#895 Major 2`):
    // if this future is cancelled/dropped mid-turn, `session` (inner local, `.kill_on_drop(true)`)
    // terminates FIRST, then `_wt_lock::drop` synchronously builds `FinalizingCleanupGuard` and
    // spawns async `canonical_tree` reconciliation before releasing the lease!
    if !scratch && wt.is_git && lease_kind.is_writer() {
        if let Some(ref mut guard) = _wt_lock {
            let st_drop = state.clone();
            let slug_drop = wt.slug.clone();
            let path_drop = wt.path.clone();
            let run_drop = run_id.clone();
            guard.set_unfinalized_reconciler(move |mut cleanup_guard| {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        if reconcile_aborted_writer_lease(
                            &st_drop,
                            &slug_drop,
                            &path_drop,
                            &run_drop,
                        )
                        .await
                        .is_ok()
                        {
                            cleanup_guard.mark_reconciled();
                        }
                    });
                }
            });
        }
    }

    let Some(mut spec) = resolve_effective_command(&cfg.acp, &role.provider) else {
        if wt.ephemeral && wt.freshly_created {
            let closing = crate::services::close_worktree(&state, &wt.slug).await;
            if closing.ready_for_removal(&wt.slug) {
                let _ = state.worktrees.cleanup_worktree(&wt.path).await;
            }
        }
        return persist_failure_message(
            &state,
            &conversation_id,
            Some(&conversation_incarnation),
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

    for (k, v) in &expanded_env {
        spec.env.entry(k.clone()).or_insert_with(|| v.clone());
    }

    if !binary_exists(&spec.program) {
        if wt.ephemeral && wt.freshly_created {
            let closing = crate::services::close_worktree(&state, &wt.slug).await;
            if closing.ready_for_removal(&wt.slug) {
                let _ = state.worktrees.cleanup_worktree(&wt.path).await;
            }
        }
        return persist_failure_message(
            &state,
            &conversation_id,
            Some(&conversation_incarnation),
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

    let cb_cancel_tx = cancel_tx.clone();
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
        binding_id: Some(active_binding.id.clone()),
        tier: Some(active_binding.tier),
        family: Some(resolved.effective_family.clone()),
        selection_reason: Some(resolved.selection_reason.as_str().to_string()),
        routing_warnings: resolved.warnings.clone(),
        cold_resumes: Vec::new(),
        qa_interactions: Vec::new(),
        last_usage_at_ms: None,
        cache_ttl_ms: cfg.optimizer.session.cache_ttl_ms(role.provider.as_str()),
        prior_input_tokens: 0,
        started_at: Utc::now().timestamp(),
        lease_mode: lease_mode_label,
        write_paths: effective_provenance.write_paths.clone(),
        waiting_on_runs: Vec::new(),
        ephemeral_session: is_ephemeral_session,
    };

    let cancelled_before_start = state.register_active_run(
        &run_id,
        ActiveRunState {
            view: initial_view.clone(),
            cancel_tx,
            delegations: Vec::new(),
            child_message_ids: Vec::new(),
            before_tree: before_tree.clone(),
            turn_start_disk_tree,
            git_commits: Vec::new(),
            escalation_request: None,
            evidenced_write_paths: HashMap::new(),
            pre_transfer_diffs: Vec::new(),
            lease_violations: Vec::new(),
        },
    );
    state.broadcast_json(&serde_json::json!({
        "type": "run_started",
        "run": initial_view,
    }));
    if cancelled_before_start {
        remove_active_run(&state, &run_id);
        if wt.ephemeral && wt.freshly_created {
            let closing = crate::services::close_worktree(&state, &wt.slug).await;
            if closing.ready_for_removal(&wt.slug) {
                let _ = state.worktrees.cleanup_worktree(&wt.path).await;
            }
        }
        let msg = persist_failure_message(
            &state,
            &conversation_id,
            Some(&conversation_incarnation),
            invocation_id,
            &role,
            &effective_mode,
            &run_id,
            &wt.slug,
            "local",
            &refs,
            &effective_provenance,
            cold_reviewer_enforced,
            CANCELLED_BEFORE_START.to_string(),
        );
        state.broadcast_json(&serde_json::json!({
            "type": "run_finished",
            "run_id": run_id,
            "message_id": msg.as_ref().map(|m| m.id),
            "status": "cancelled",
        }));
        return msg;
    }

    // A Continue turn whose upstream session went stale (provider answers 404 NOT_FOUND) is
    // evicted and retried once on a freshly spawned session; see `stale_session_action`.
    // Similarly, a zero-progress rate-limit/quota failure can fail over once to a healthy
    // fallback binding when `auto_failover_on_zero_progress_rate_limit` is enabled.
    let mut stale_retry_used = false;
    let mut rate_limit_failover_used = false;
    let (
        mut session,
        already_sent_refs,
        mcp_token,
        opt_packet,
        opt_report,
        entry_point_observation,
        packet_blob,
        prompt_result,
        stale_hint,
        prev_turn_count,
        rotation_reason,
        estimated_prefill_avoided,
        cold_cache_warning,
        effective_thinking_level,
        thinking_scale_reason,
        circuit_breaker_reason,
    ) = loop {
        let is_automated = effective_provenance.delegation_depth > 0
            || effective_provenance.parent_run_id.is_some();
        // Acquire live session (Continue) or spawn fresh session (with role-gated MCP servers).
        let spawn_mode = if is_ephemeral_session || (scratch && wt.freshly_created) {
            &SessionMode::Fresh
        } else {
            &effective_mode
        };
        let session_setup = acquire_or_spawn_session(
            &state,
            &cfg,
            &conversation_id,
            &conversation_incarnation,
            &role,
            &active_binding.id,
            &binding_config_sig,
            &content,
            spawn_mode,
            &spec,
            &wt.path,
            slot_guard.as_mut(),
            is_automated,
        )
        .await;

        let AcquiredSession {
            mut session,
            include_system,
            raw_prior_turns,
            already_sent_refs,
            live_cache_prefix_hash: live_cache_hash,
            mcp_token,
            prev_turn_count,
            rotation_reason,
            estimated_prefill_avoided,
            cold_cache_warning,
            prev_turn_stepped_down,
            prev_input_tokens: _,
        } = match session_setup {
            Ok(res) => {
                if let Some(run) = state.active_runs.lock().unwrap().get_mut(&run_id) {
                    run.view.prior_input_tokens = res.prev_input_tokens;
                }
                res
            }
            Err(err) => {
                remove_active_run(&state, &run_id);
                if wt.ephemeral && wt.freshly_created {
                    let closing = crate::services::close_worktree(&state, &wt.slug).await;
                    if closing.ready_for_removal(&wt.slug) {
                        let _ = state.worktrees.cleanup_worktree(&wt.path).await;
                    }
                }
                let msg = persist_failure_message(
                    &state,
                    &conversation_id,
                    Some(&conversation_incarnation),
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

        if let Some(ref mut guard) = _wt_lock {
            guard.set_kill_handle(session.kill_handle());
        }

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
                    cancel_rx: cancel_rx_mcp.clone(),
                    git_policy: role.git_policy.clone(),
                    binding_id: Some(active_binding.id.clone()),
                    conversation_incarnation: Some(conversation_incarnation.clone()),
                },
            );
        }

        let isolated_review = cold_reviewer_enforced || role.role_class == RoleClass::Reviewer;
        let prev_cache_hash = live_cache_hash.or_else(|| {
            if isolated_review {
                return None;
            }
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
            lease_mode: build_prompt_lease_mode(&state, &wt.slug, &run_id, scratch),
        };

        // Assemble & optimize minimal #ID packet (including bounded referenced diffs & stepped window).
        let (opt_packet, opt_report, entry_point_observation) = match assemble_and_optimize_packet(
            &state,
            &cfg,
            &conversation_id,
            &role,
            &content,
            &refs,
            &effective_mode,
            include_system,
            isolated_review,
            effective_provenance.review_slot,
            raw_prior_turns,
            rotation_reason.map(|reason| (reason, estimated_prefill_avoided)),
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
                if wt.ephemeral && wt.freshly_created {
                    let closing = crate::services::close_worktree(&state, &wt.slug).await;
                    if closing.ready_for_removal(&wt.slug) {
                        let _ = state.worktrees.cleanup_worktree(&wt.path).await;
                    }
                }
                let msg = persist_failure_message(
                    &state,
                    &conversation_id,
                    Some(&conversation_incarnation),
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
        let mut prompt_text = opt_packet.render_effective_prompt();

        // Re-materialize any previously evicted attachments for this conversation into the
        // worktree, and prepare multimodal image blocks + staged document references for this turn.
        let _ = state.rematerialize_conversation_attachments(&wt.path, &conversation_id);
        let turn_attachments: Vec<MessageAttachment> = state
            .store
            .get_message(invocation_id)
            .ok()
            .flatten()
            .map(|m| m.attachments())
            .unwrap_or_default();
        let supports_image = session.supports_prompt_image();
        let mut image_blocks: Vec<PromptContentBlock> = Vec::new();
        let mut staged_notes: Vec<String> = Vec::new();
        for att in &turn_attachments {
            let Ok(bytes) = state.attachment_blobs.get(&att.blob_hash) else {
                tracing::warn!(
                    blob_hash = %att.blob_hash,
                    filename = %att.filename,
                    "Attachment blob missing during dispatch"
                );
                continue;
            };
            if att.kind == AttachmentKind::Image && supports_image {
                image_blocks.push(PromptContentBlock::Image {
                    data: encode_base64(&bytes),
                    mime_type: att.media_type.clone(),
                });
            } else {
                let staged_name = att.staged_filename();
                match state.worktrees.stage_attachment_bytes(
                    &wt.path,
                    &conversation_id,
                    &staged_name,
                    &bytes,
                ) {
                    Ok(path) => {
                        let rel = path
                            .strip_prefix(&wt.path)
                            .map(|p| p.to_string_lossy().replace('\\', "/"))
                            .unwrap_or_else(|_| path.to_string_lossy().into_owned());
                        staged_notes.push(format!(
                            "- `{rel}` ({}, {}, {} bytes)",
                            att.filename, att.media_type, att.size_bytes
                        ));
                    }
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            filename = %att.filename,
                            "Failed staging attachment into worktree"
                        );
                    }
                }
            }
        }
        if !staged_notes.is_empty() {
            prompt_text.push_str("\n\n## Attached Files (staged in worktree)\n");
            prompt_text.push_str(&staged_notes.join("\n"));
        }
        let mut prompt_blocks: Vec<PromptContentBlock> =
            Vec::with_capacity(1 + image_blocks.len());
        prompt_blocks.push(PromptContentBlock::Text {
            text: prompt_text.clone(),
        });
        prompt_blocks.extend(image_blocks);

        let auto_approve = role
            .auto_approve_permissions
            .unwrap_or(cfg.acp.auto_approve_permissions);

        // Apply user/project-configured dynamic thinking decision ladder.
        let user_cfg = args0_core::config::UserConfig::load_or_default();
        let thinking_cfg = cfg.optimizer.effective_thinking_config(&user_cfg);
        let has_failed_check = if !cfg.checks.is_empty() && wt.is_git {
            state
                .store
                .latest_check_runs(&wt.slug)
                .unwrap_or_default()
                .iter()
                .any(|r| {
                    matches!(
                        r.status,
                        args0_core::checks::CheckStatus::Failed
                            | args0_core::checks::CheckStatus::TimedOut
                    )
                })
        } else {
            false
        };
        let is_check_retry = should_treat_as_check_retry(
            prev_turn_count,
            has_failed_check,
            prev_turn_stepped_down,
            thinking_cfg.auto_restore_on_retry_failure,
        );
        let avail_levels = session.available_thinking_levels();
        let resolved_thinking = args0_core::config::resolve_thinking_level(
            &thinking_cfg,
            &args0_core::config::ThinkingResolutionInput {
                role_name: &role.name,
                role_class: role.role_class.clone(),
                role_thinking_level: role.thinking_level.as_deref(),
                explicit_override: None,
                is_warm: !include_system,
                prev_turn_count,
                is_check_retry,
                is_escalation: effective_provenance.delegation_depth > 0,
                prompt: &content,
                ref_count: refs.len(),
                available_levels: &avail_levels,
            },
        );
        if let Some(ref target_level) = resolved_thinking.level {
            let current = session.current_thinking_level();
            if current.as_deref().map(|s| !s.eq_ignore_ascii_case(target_level)).unwrap_or(true) {
                let _ = session.apply_thinking_level(target_level).await;
            }
        }
        let eff_thinking_level = resolved_thinking
            .level
            .clone()
            .or_else(|| session.current_thinking_level());
        let thinking_reason = Some(resolved_thinking.reason.to_string());

        let turn_tool_calls = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let soft_warn_sent = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let breaker_reason_cell: std::sync::Arc<std::sync::Mutex<Option<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        let cb_tool_calls = std::sync::Arc::clone(&turn_tool_calls);
        let cb_soft_warn = std::sync::Arc::clone(&soft_warn_sent);
        let cb_reason_evt = std::sync::Arc::clone(&breaker_reason_cell);
        let cb_cancel = cb_cancel_tx.clone();
        let cb_mcp_token = mcp_token.clone();
        let session_opt_cfg = cfg.optimizer.session.clone();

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
            .prompt_blocks_with_callbacks(
                &prompt_blocks,
                cancel_rx.clone(),
                move |evt| {
                    let status = match &evt {
                        AcpEvent::ToolCall { .. } => {
                            let count = cb_tool_calls
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                + 1;
                            evaluate_turn_budget(&session_opt_cfg, 0, count)
                        }
                        AcpEvent::Usage { usage } => {
                            let total = usage.input_tokens.saturating_add(usage.output_tokens);
                            let count = cb_tool_calls.load(std::sync::atomic::Ordering::Relaxed);
                            evaluate_turn_budget(&session_opt_cfg, total, count)
                        }
                        _ => TurnBudgetStatus::Ok,
                    };
                    match status {
                        TurnBudgetStatus::Ok => {}
                        TurnBudgetStatus::SoftWarn80(notice) => {
                            if !cb_soft_warn.swap(true, std::sync::atomic::Ordering::Relaxed) {
                                if let Some(ref tok) = cb_mcp_token {
                                    state_evt.mcp.push_system_notice(tok, notice);
                                }
                            }
                        }
                        TurnBudgetStatus::HardLimit(reason) => {
                            let mut guard = cb_reason_evt.lock().unwrap();
                            if guard.is_none() {
                                *guard = Some(reason);
                                let _ = cb_cancel.send(true);
                            }
                        }
                    }
                    handle_acp_event(&state_evt, &run_id_evt, evt);
                },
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

        let stale = match &prompt_result {
            Ok(outcome) => {
                outcome.stop_reason != "cancelled"
                    && is_stale_session_not_found(None, &outcome.full_text)
            }
            Err(err) => is_stale_session_not_found(Some(&err.to_string()), ""),
        };
        let made_progress = {
            let runs = state.active_runs.lock().unwrap();
            runs.get(&run_id)
                .is_some_and(|r| turn_made_progress(&r.view.text, r.view.tool_calls.len()))
        };
        let action = stale_session_action(StaleSessionCheck {
            stale,
            continue_mode: effective_mode == SessionMode::Continue,
            session_was_fresh: include_system,
            already_retried: stale_retry_used,
            made_progress,
            cancelled: *cancel_rx.borrow(),
        });
        match action {
            StaleSessionAction::Retry => {
                tracing::warn!(
                    conversation = %conversation_id,
                    role = %role.name,
                    "Upstream returned 404 NOT_FOUND on a resumed ACP session; evicting it and retrying once on a fresh session"
                );
                if let Some(ref tok) = mcp_token {
                    state.mcp.unregister_session(tok);
                }
                session.close_session().await;
                let _ = session.shutdown().await;
                let _ = state.store.delete_agent_session_for_incarnation(
                    &conversation_id,
                    &conversation_incarnation,
                    &role.name,
                    Some(&active_binding.id),
                );
                stale_retry_used = true;
                let reset_view = {
                    let mut runs = state.active_runs.lock().unwrap();
                    runs.get_mut(&run_id).map(|r| {
                        r.view.text.clear();
                        r.view.thinking.clear();
                        r.view.tool_calls.clear();
                        r.view.clone()
                    })
                };
                if let Some(view) = reset_view {
                    state.broadcast_json(&serde_json::json!({
                        "type": "run_started",
                        "run": view,
                    }));
                }
                continue;
            }
            StaleSessionAction::Hint => {
                let breaker_reason = breaker_reason_cell.lock().unwrap().clone();
                break (
                    session,
                    already_sent_refs,
                    mcp_token,
                    opt_packet,
                    opt_report,
                    entry_point_observation,
                    packet_blob,
                    prompt_result,
                    Some(format!(
                        "[args0] Upstream returned NOT_FOUND (404) even on a fresh ACP session. Check whether the model configured for @{} ({}) is still valid.",
                        role.name,
                        role.model.as_deref().unwrap_or("provider default")
                    )),
                    prev_turn_count,
                    rotation_reason,
                    estimated_prefill_avoided,
                    cold_cache_warning,
                    eff_thinking_level,
                    thinking_reason,
                    breaker_reason,
                );
            }
            StaleSessionAction::Evict | StaleSessionAction::None => {
                // Detect rate-limit / quota failures: always record a transient cooldown so
                // subsequent turns route around the throttled binding, and optionally auto-fail
                // over once if the turn made zero progress (no text, no tool calls, no diff).
                let (rl_err_str, rl_text_str, rl_cancelled_stop) = match &prompt_result {
                    Ok(outcome) => (
                        None,
                        outcome.full_text.as_str(),
                        outcome.stop_reason == "cancelled",
                    ),
                    Err(err) => (Some(err.to_string()), "", false),
                };
                let rate_limited = !rl_cancelled_stop
                    && is_rate_limit_or_quota_error(rl_err_str.as_deref(), rl_text_str);
                if rate_limited {
                    let now_rl_ms = Utc::now().timestamp_millis();
                    let cooldown_ms =
                        extract_retry_after_ms(rl_err_str.as_deref(), rl_text_str)
                            .unwrap_or(DEFAULT_RATE_LIMIT_COOLDOWN_MS);
                    state.record_binding_cooldown(
                        &active_binding.provider,
                        active_binding.model.as_deref(),
                        now_rl_ms + cooldown_ms,
                    );
                    tracing::warn!(
                        conversation = %conversation_id,
                        role = %role.name,
                        binding = %active_binding.id,
                        cooldown_secs = cooldown_ms / 1000,
                        "Binding hit rate-limit/quota error; recorded transient cooldown"
                    );

                    let made_rl_progress = {
                        let runs = state.active_runs.lock().unwrap();
                        runs.get(&run_id).is_some_and(|r| {
                            turn_made_non_error_progress(&r.view.text, r.view.tool_calls.len(), true)
                        })
                    };
                    let can_attempt_failover = should_auto_failover_rate_limit(
                        RateLimitFailoverCheck {
                            rate_limited: true,
                            policy_enabled: orig_role.routing.auto_failover_on_zero_progress_rate_limit,
                            already_retried: rate_limit_failover_used,
                            explicit_binding_pinned: effective_provenance.explicit_binding_id.is_some(),
                            made_text_or_tool_progress: made_rl_progress,
                            cancelled: *cancel_rx.borrow() || rl_cancelled_stop,
                        },
                    );
                    if can_attempt_failover {
                        let worktree_unchanged = if wt.is_git {
                            match &before_tree {
                                Some(before) => state
                                    .worktrees
                                    .snapshot_tree(&wt.path)
                                    .await
                                    .ok()
                                    .is_some_and(|after| after == *before),
                                None => false,
                            }
                        } else {
                            true
                        };
                        if worktree_unchanged {
                            let fb_quotas = state.provider_quotas.lock().unwrap().clone();
                            let fb_warm = state.sessions.warm_bindings_for_role(
                                &conversation_id,
                                Some(&conversation_incarnation),
                                &orig_role.name,
                            );
                            let fb_cooldowns =
                                state.active_binding_cooldowns_for_role(&orig_role, now_rl_ms);
                            let fb_req = crate::routing::RouteRequest {
                                explicit_binding_id: None,
                                requested_tier: effective_provenance.requested_tier,
                                effective_mode: effective_mode.clone(),
                                allow_failover_on_explicit: false,
                                slice_id: effective_provenance.slice_id.clone(),
                                is_new_slice: effective_provenance.is_new_slice,
                                warm_bindings: fb_warm,
                                thread_binding_ids: thread_binding_ids.clone(),
                                author_families: author_families.clone(),
                                cooled_down_bindings: fb_cooldowns,
                                exclude_binding_ids: vec![active_binding.id.clone()],
                                now_ms: now_rl_ms,
                                excluded_tier: effective_provenance.excluded_peer_tier,
                            };
                            let fb_resolved = crate::routing::resolve_role_binding(
                                &orig_role,
                                &fb_req,
                                |provider, binding_runner| {
                                    if orig_role.models.is_empty() {
                                        return true;
                                    }
                                    let eff_runner = runner_override
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .or_else(|| {
                                            binding_runner.map(str::trim).filter(|s| !s.is_empty())
                                        })
                                        .or_else(|| {
                                            orig_role
                                                .runner_node
                                                .as_deref()
                                                .map(str::trim)
                                                .filter(|s| !s.is_empty())
                                        });
                                    if eff_runner
                                        .is_some_and(|n| !n.eq_ignore_ascii_case("local"))
                                    {
                                        return false;
                                    }
                                    resolve_effective_command(&cfg.acp, provider)
                                        .is_some_and(|s| binary_exists(&s.program))
                                },
                                &fb_quotas,
                                &cfg.optimizer.session,
                                &crate::routing::DeterministicScorer,
                            );
                            if let Ok(mut next_resolved) = fb_resolved {
                                if let Some(mut next_spec) =
                                    resolve_effective_command(&cfg.acp, &next_resolved.binding.provider)
                                {
                                    if binary_exists(&next_spec.program) {
                                        for (k, v) in &expanded_env {
                                            next_spec
                                                .env
                                                .entry(k.clone())
                                                .or_insert_with(|| v.clone());
                                        }
                                        let failed_id = active_binding.id.clone();
                                        let next_id = next_resolved.binding.id.clone();
                                        next_resolved.warnings.push(format!(
                                            "Auto-failed over from `{failed_id}` to `{next_id}` after zero-progress rate-limit error (cooldown {}s)",
                                            cooldown_ms / 1000
                                        ));
                                        tracing::warn!(
                                            conversation = %conversation_id,
                                            role = %orig_role.name,
                                            from_binding = %failed_id,
                                            to_binding = %next_id,
                                            "Zero-progress rate-limit error; failing over once to fallback binding"
                                        );
                                        if let Some(ref tok) = mcp_token {
                                            state.mcp.unregister_session(tok);
                                        }
                                        session.close_session().await;
                                        let _ = session.shutdown().await;
                                        slot_guard = None;

                                        active_binding = next_resolved.binding.clone();
                                        binding_config_sig = orig_role
                                            .materialized_config_signature_with_isolation(
                                                &active_binding,
                                                &cfg.acp.tool_isolation,
                                            );
                                        role = orig_role.materialize(&active_binding);
                                        resolved = next_resolved;
                                        spec = next_spec;
                                        if effective_mode == SessionMode::Continue && !is_ephemeral_session {
                                            let slot = state.sessions.slot(
                                                &conversation_id,
                                                &role.name,
                                                &active_binding.id,
                                            );
                                            slot_guard = Some(slot.lock_owned().await);
                                        }
                                        rate_limit_failover_used = true;
                                        stale_retry_used = false;
                                        let reset_view = {
                                            let mut runs = state.active_runs.lock().unwrap();
                                            runs.get_mut(&run_id).map(|r| {
                                                r.view.provider =
                                                    role.provider.as_str().to_string();
                                                r.view.model = role.model.clone();
                                                r.view.thinking_level = role.thinking_level.clone();
                                                r.view.agent_mode = role.agent_mode.clone();
                                                r.view.binding_id = Some(active_binding.id.clone());
                                                r.view.tier = Some(active_binding.tier);
                                                r.view.family =
                                                    Some(resolved.effective_family.clone());
                                                r.view.selection_reason = Some(
                                                    resolved.selection_reason.as_str().to_string(),
                                                );
                                                r.view.routing_warnings = resolved.warnings.clone();
                                                r.view.cache_ttl_ms = cfg
                                                    .optimizer
                                                    .session
                                                    .cache_ttl_ms(role.provider.as_str());
                                                r.view.text.clear();
                                                r.view.thinking.clear();
                                                r.view.tool_calls.clear();
                                                r.view.clone()
                                            })
                                        };
                                        if let Some(view) = reset_view {
                                            state.broadcast_json(&serde_json::json!({
                                                "type": "run_started",
                                                "run": view,
                                            }));
                                        }
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                }
                let breaker_reason = breaker_reason_cell.lock().unwrap().clone();
                break (
                    session,
                    already_sent_refs,
                    mcp_token,
                    opt_packet,
                    opt_report,
                    entry_point_observation,
                    packet_blob,
                    prompt_result,
                    None,
                    prev_turn_count,
                    rotation_reason,
                    estimated_prefill_avoided,
                    cold_cache_warning,
                    eff_thinking_level,
                    thinking_reason,
                    breaker_reason,
                );
            }
        }
    };
    // Never hand a session that just answered 404 NOT_FOUND back to the pool.
    let evict_stale = stale_hint.is_some()
        || match &prompt_result {
            Ok(outcome) => {
                outcome.stop_reason != "cancelled"
                    && is_stale_session_not_found(None, &outcome.full_text)
            }
            Err(_) => false,
        };

    // Session lifecycle cleanup (isolated ephemeral parallel slices never touch the warm
    // `Continue` slot or `agent_sessions` table, and always unregister MCP + shut down).
    let (final_text, stop_reason, usage, error_str) = match prompt_result {
        Ok(outcome) => {
            let cancelled = outcome.stop_reason == "cancelled";
            if !is_ephemeral_session && !cancelled && !evict_stale && session.is_alive() {
                let finished_at_ms = Utc::now().timestamp_millis();
                let last_input_tokens = outcome.usage.as_ref().map(|u| u.input_tokens).unwrap_or(0);
                let last_cached_tokens = outcome.usage.as_ref().map(|u| u.cached_tokens).unwrap_or(0);
                let last_cache_read_tokens = outcome
                    .usage
                    .as_ref()
                    .map(|u| u.cache_read_tokens)
                    .unwrap_or(last_cached_tokens);
                let last_cache_creation_tokens = outcome
                    .usage
                    .as_ref()
                    .map(|u| u.cache_creation_tokens)
                    .unwrap_or(0);
                if opt_packet.include_system {
                    let eff_iso = role.effective_tool_isolation(&cfg.acp.tool_isolation);
                    tracing::info!(
                        role = %role.name,
                        provider = role.provider.as_str(),
                        tool_isolation_mode = eff_iso.mode.as_str(),
                        input_tokens = last_input_tokens,
                        cache_read_tokens = last_cache_read_tokens,
                        cache_creation_tokens = last_cache_creation_tokens,
                        "First-turn baseline token usage"
                    );
                }
                let mut merged_refs = already_sent_refs;
                for (id, fp) in &opt_packet.context.ref_fingerprints {
                    merged_refs.insert(*id, fp.clone());
                }
                let still_owned = if let Some(ref sid) = session.session_id {
                    state.store.upsert_agent_session_for_incarnation(&SavedAgentSession {
                        conversation_id: conversation_id.to_string(),
                        role: role.name.clone(),
                        binding_id: active_binding.id.clone(),
                        provider: role.provider.as_str().to_string(),
                        model: role.model.clone(),
                        acp_session_id: sid.clone(),
                        worktree_path: wt.path.to_string_lossy().into_owned(),
                        updated_at: finished_at_ms / 1000,
                        last_input_tokens: Some(last_input_tokens),
                        sent_ref_hashes_json: serde_json::to_string(&merged_refs).ok(),
                        config_signature: Some(binding_config_sig.clone()),
                    }, &conversation_incarnation).unwrap_or(false)
                } else {
                    state.store.conversation_matches_incarnation(&conversation_id, &conversation_incarnation)
                        .unwrap_or(false)
                };
                if let Some(guard) = slot_guard.as_mut().filter(|_| still_owned) {
                    if let Some(ref mut wg) = _wt_lock {
                        wg.clear_kill_handle();
                    }
                    let current_thinking_level = session.current_thinking_level();
                    **guard = Some(LiveSessionEntry {
                        conversation_incarnation: conversation_incarnation.clone(),
                        session,
                        binding_id: active_binding.id.clone(),
                        provider: role.provider.as_str().to_string(),
                        config_signature: binding_config_sig.clone(),
                        command: spec.clone(),
                        worktree_path: wt.path.clone(),
                        sent_ref_hashes: merged_refs,
                        last_cache_prefix_hash: opt_report.cache_prefix_hash.clone(),
                        mcp_session_token: mcp_token,
                        kernel_enabled: cfg.kernel.enabled,
                        artifacts_enabled: cfg.artifacts.enabled,
                        last_used_at_ms: finished_at_ms,
                        last_turn_finished_at_ms: finished_at_ms,
                        last_input_tokens,
                        last_cached_tokens,
                        turn_count: prev_turn_count.saturating_add(1),
                        current_thinking_level,
                        last_turn_stepped_down: matches!(
                            thinking_scale_reason.as_deref(),
                            Some("check-retry" | "warm-short-followup" | "mechanical-prompt")
                        ),
                        last_slice_id: effective_provenance.slice_id.clone(),
                        pending_long_tool_rotation: should_rotate_after_long_tool_calls(
                            &cfg.optimizer.session,
                            state
                                .active_runs
                                .lock()
                                .unwrap()
                                .get(&run_id)
                                .is_some_and(|r| !r.view.cold_resumes.is_empty()),
                            last_input_tokens,
                        ),
                    });
                } else {
                    if let Some(ref tok) = mcp_token {
                        state.mcp.clear_turn_context(tok);
                        state.mcp.unregister_session(tok);
                    }
                    session.close_session().await;
                    let _ = session.shutdown().await;
                }
            } else {
                if let Some(ref tok) = mcp_token {
                    state.mcp.clear_turn_context(tok);
                    state.mcp.unregister_session(tok);
                }
                session.close_session().await;
                let _ = session.shutdown().await;
                if !is_ephemeral_session {
                    let _ = state.store.delete_agent_session_for_incarnation(
                        &conversation_id,
                        &conversation_incarnation,
                        &role.name,
                        Some(&active_binding.id),
                    );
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
                state.mcp.clear_turn_context(tok);
                state.mcp.unregister_session(tok);
            }
            session.close_session().await;
            let _ = session.shutdown().await;
            if !is_ephemeral_session {
                let _ = state.store.delete_agent_session_for_incarnation(
                    &conversation_id,
                    &conversation_incarnation,
                    &role.name,
                    Some(&active_binding.id),
                );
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

    let mut final_text = match (&stale_hint, &circuit_breaker_reason) {
        (Some(hint), _) => format!("{}\n\n{hint}", final_text.trim_end()),
        (None, Some(cb)) => format!(
            "{}\n\n[args0 circuit breaker: {cb}]",
            final_text.trim_end()
        ),
        (None, None) => final_text,
    };

    let mut finished_state = remove_active_run(&state, &run_id);
    let effective_before_tree = finished_state
        .as_ref()
        .and_then(|fs| fs.before_tree.clone())
        .or(before_tree);

    let wants_light_rollback = active_binding.tier == args0_core::models::ModelTier::Light
        && cfg.workflow.auto_rollback_on_light_escalation
        && wt.is_git
        && !wt.ephemeral
        && finished_state
            .as_ref()
            .and_then(|s| s.escalation_request.as_ref())
            .is_some_and(|e| e.revert_worktree);

    let (turn_diff, evidence_tree, worktree_rolled_back) = if wt.is_git && !scratch {
        let out = reconcile_turn_tree(
            &state,
            &cfg,
            &wt.slug,
            &wt.path,
            wt.base_commit.clone(),
            &run_id,
            effective_before_tree.as_deref(),
            wants_light_rollback,
            finished_state.as_mut(),
        )
        .await;
        if let Some(ref mut g) = _wt_lock {
            g.mark_finalized();
        }
        if matches!(
            lease_kind,
            crate::state::WorktreeLeaseKind::ReadOnly
                | crate::state::WorktreeLeaseKind::ScopedWrite { .. }
        ) {
            if let Some(violations) = finished_state
                .as_ref()
                .map(|fs| &fs.lease_violations)
                .filter(|v| !v.is_empty())
            {
                let note = format!(
                    "[args0 lease warning: out-of-lease or unattributed changes detected during turn: {}]",
                    violations.join(", ")
                );
                if final_text.trim().is_empty() {
                    final_text = note;
                } else {
                    final_text = format!("{}\n\n{note}", final_text.trim_end());
                }
            }
        }
        out
    } else if wt.is_git {
        let mut ev = None;
        let diff = if let Some(ref from_tree) = effective_before_tree {
            match state.worktrees.snapshot_tree(&wt.path).await {
                Ok(to_tree) => {
                    ev = Some(to_tree.clone());
                    state
                        .worktrees
                        .diff_trees_filtered(
                            &wt.path,
                            from_tree,
                            &to_tree,
                            wt.base_commit.clone(),
                            &cfg.ignore_paths,
                        )
                        .await
                        .ok()
                }
                Err(err) => {
                    tracing::warn!(worktree = %wt.slug, error = %err, "Failed snapshotting post-turn scratch worktree");
                    None
                }
            }
        } else {
            None
        };
        if let Some(ref mut g) = _wt_lock {
            g.mark_finalized();
        }
        (diff, ev, false)
    } else {
        if let Some(ref mut g) = _wt_lock {
            g.mark_finalized();
        }
        (None, None, false)
    };

    finalize_turn_output(
        &state,
        &cfg,
        &conversation_id,
        &conversation_incarnation,
        invocation_id,
        &role,
        Some(&resolved),
        &effective_mode,
        &run_id,
        &wt.slug,
        wt.base_commit,
        wt.snapshot_from_worktree,
        "local",
        &refs,
        packet_blob,
        &opt_report,
        entry_point_observation,
        evidence_tree.as_deref(),
        Some(&wt.path),
        final_text,
        stop_reason,
        usage,
        turn_diff,
        error_str,
        finished_state,
        &effective_provenance,
        cold_reviewer_enforced,
        rotation_reason,
        estimated_prefill_avoided,
        cold_cache_warning.as_deref(),
        effective_thinking_level.as_deref(),
        thinking_scale_reason.as_deref(),
        circuit_breaker_reason.as_deref(),
        worktree_rolled_back,
    )
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_remote_dispatch(
    state: &AppState,
    cfg: &ProjectConfig,
    conversation_id: &str,
    conversation_incarnation: &str,
    invocation_id: i64,
    role: &Role,
    resolved: &crate::routing::ResolvedBinding,
    effective_scope: WorktreeScope,
    content: &str,
    refs: &[i64],
    effective_mode: &SessionMode,
    run_id: &str,
    wt_slug: &str,
    target_node: &str,
    provenance: &DelegationProvenance,
    cold_reviewer_enforced: bool,
    lease_kind: &crate::state::WorktreeLeaseKind,
    wt_lock: &mut Option<crate::state::WorktreeLockGuard>,
) -> Option<Message> {
    let Some(runner) = state.runners.get_remote(target_node) else {
        return persist_failure_message(
            state,
            conversation_id,
            Some(conversation_incarnation),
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
            Some(conversation_incarnation),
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

    let isolated_review = cold_reviewer_enforced || role.role_class == RoleClass::Reviewer;
    let raw_prior_turns = if *effective_mode == SessionMode::Continue && !isolated_review {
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

    let prev_cache_hash = (!isolated_review).then(|| {
        state.store.last_cache_prefix_hash(conversation_id, &role.name).ok().flatten()
    }).flatten();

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
        lease_mode: if matches!(lease_kind, crate::state::WorktreeLeaseKind::ReadOnly) {
            args0_core::packet::WorktreeLeasePromptMode::ReadOnly
        } else {
            args0_core::packet::WorktreeLeasePromptMode::Default
        },
    };

    let (opt_packet, opt_report, entry_point_observation) = match assemble_and_optimize_packet(
        state,
        cfg,
        conversation_id,
        role,
        content,
        refs,
        effective_mode,
        true,
        isolated_review,
        provenance.review_slot,
        raw_prior_turns,
        None,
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
                Some(conversation_incarnation),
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
        binding_id: Some(resolved.binding.id.clone()),
        tier: Some(resolved.binding.tier),
        family: Some(resolved.effective_family.clone()),
        selection_reason: Some(resolved.selection_reason.as_str().to_string()),
        routing_warnings: resolved.warnings.clone(),
        cold_resumes: Vec::new(),
        qa_interactions: Vec::new(),
        last_usage_at_ms: None,
        cache_ttl_ms: cfg.optimizer.session.cache_ttl_ms(role.provider.as_str()),
        prior_input_tokens: 0,
        started_at: Utc::now().timestamp(),
        lease_mode: (role.git_policy != GitPolicy::Scratch)
            .then(|| lease_kind.mode_label().to_string()),
        write_paths: provenance.write_paths.clone(),
        waiting_on_runs: Vec::new(),
        ephemeral_session: false,
    };

    let cancelled_before_start = state.register_active_run(
        run_id,
        ActiveRunState {
            view: initial_view.clone(),
            cancel_tx,
            delegations: Vec::new(),
            child_message_ids: Vec::new(),
            before_tree: None,
            turn_start_disk_tree: None,
            git_commits: Vec::new(),
            escalation_request: None,
            evidenced_write_paths: HashMap::new(),
            pre_transfer_diffs: Vec::new(),
            lease_violations: Vec::new(),
        },
    );
    state.broadcast_json(&serde_json::json!({
        "type": "run_started",
        "run": initial_view,
    }));
    if cancelled_before_start {
        remove_active_run(state, run_id);
        let msg = persist_failure_message(
            state,
            conversation_id,
            Some(conversation_incarnation),
            invocation_id,
            role,
            effective_mode,
            run_id,
            wt_slug,
            target_node,
            refs,
            provenance,
            cold_reviewer_enforced,
            CANCELLED_BEFORE_START.to_string(),
        );
        state.broadcast_json(&serde_json::json!({
            "type": "run_finished",
            "run_id": run_id,
            "message_id": msg.as_ref().map(|m| m.id),
            "status": "cancelled",
        }));
        return msg;
    }

    let (evt_tx, mut evt_rx) = mpsc::unbounded_channel::<RunnerStreamEvent>();
    let state_evt = state.clone();
    let run_id_evt = run_id.to_owned();
    let conversation_id_evt = conversation_id.to_owned();
    let incarnation_evt = conversation_incarnation.to_owned();
    let evt_task = tokio::spawn(async move {
        while let Some(ev) = evt_rx.recv().await {
            if state_evt
                .store
                .conversation_matches_incarnation(&conversation_id_evt, &incarnation_evt)
                .unwrap_or(false)
            {
                handle_acp_event(&state_evt, &run_id_evt, ev.into_acp_event());
            }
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
    let binding_mcp = resolved.binding.id.clone();
    let inc_mcp_outer = conversation_incarnation.to_owned();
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
        let binding = binding_mcp.clone();
        let inc_mcp = inc_mcp_outer.clone();
        Box::pin(async move {
            let turn = McpTurnContext {
                run_id: rid,
                invocation_id,
                worktree_slug: wt_slug,
                worktree_path: PathBuf::from(worktree_path),
                target_node: node,
                provenance: prov,
                cancel_rx: crx,
                git_policy: role.git_policy.clone(),
                binding_id: Some(binding),
                conversation_incarnation: Some(inc_mcp),
            };
            let res = crate::mcp::execute_hub_tool(
                &s,
                &role,
                &cid,
                kernel_enabled,
                artifacts_enabled,
                &turn,
                &tool_name,
                arguments,
            )
            .await;
            let delivery = claim_mid_turn_messages(&s, &cid, &role, &turn.run_id, &tool_name);
            remote_tool_reply(&tool_name, res, delivery)
        })
    });

    let req = RunnerDispatchRequest {
        conversation_incarnation: Some(conversation_incarnation.to_owned()),
        scratch_generation: (role.git_policy == GitPolicy::Scratch)
            .then(|| crate::checks::current_scratch_generation(state, wt_slug)),
        run_id: run_id.to_string(),
        conversation_id: conversation_id.to_string(),
        role: role.clone(),
        binding_id: Some(resolved.binding.id.clone()),
        effective_mode: effective_mode.clone(),
        wt_slug: wt_slug.to_string(),
        packet: opt_packet,
        // Send the portable project-layer spec: this machine's user overrides (local paths,
        // args, env) must not leak to the remote runner, which applies its own user layer.
        command_fallback: resolve_effective_command(&cfg.acp.project_view(), &role.provider),
        auto_approve,
        mcp_enabled: cfg.mcp.enabled,
        mcp_transport: cfg.mcp.transport,
        kernel_enabled: cfg.kernel.enabled,
        artifacts_enabled: cfg.artifacts.enabled,
        parent_run_id: provenance.parent_run_id.clone(),
        scratch_source_worktree: remote_scratch_src,
        tool_isolation: role.effective_tool_isolation(&cfg.acp.tool_isolation),
        read_only: matches!(lease_kind, crate::state::WorktreeLeaseKind::ReadOnly),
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
            Ok(outcome) => {
                // Terminal response confirmed by remote runner -> release hub lease immediately.
                // On transport error (`Err`), leave unfinalized so `Drop` enters `RemoteFencing` (`#895 Major 5`).
                if let Some(ref mut g) = wt_lock {
                    g.mark_finalized();
                }
                (
                    outcome.full_text,
                    outcome.stop_reason,
                    outcome.usage,
                    outcome.turn_diff,
                    outcome.base_commit,
                    outcome.worktree_slug,
                    outcome.error,
                )
            }
            Err(err) => {
                if wt_lock.is_some()
                    && lease_kind.is_writer()
                    && role.git_policy != GitPolicy::Scratch
                    && cfg.workflow.remote_fence_timeout_secs > 0
                {
                    let st_probe = state.clone();
                    let node_probe = target_node.to_string();
                    let slug_probe = wt_slug.to_string();
                    let run_probe = run_id.to_string();
                    let max_secs = cfg.workflow.remote_fence_timeout_secs;
                    tokio::spawn(async move {
                        let started = tokio::time::Instant::now();
                        let mut delay_secs = 1_u64;
                        while started.elapsed().as_secs() < max_secs {
                            tokio::time::sleep(std::time::Duration::from_secs(delay_secs)).await;
                            if st_probe
                                .worktree_locks
                                .lease_for_run(&slug_probe, &run_probe)
                                .is_none()
                            {
                                break;
                            }
                            if let Ok(st) = st_probe.runners.probe_one(&st_probe, &node_probe).await
                            {
                                let confirmed_gone = st.online
                                    && (st.active_runs == 0
                                        || st
                                            .active_run_ids
                                            .as_ref()
                                            .is_some_and(|ids| !ids.iter().any(|r| r == &run_probe)));
                                if confirmed_gone {
                                    st_probe
                                        .worktree_locks
                                        .clear_remote_fence(&slug_probe, &run_probe);
                                    break;
                                }
                            }
                            delay_secs = (delay_secs.saturating_mul(2)).min(8);
                        }
                    });
                }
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

    let binding_id = &resolved.binding.id;
    if error_str.is_none() && stop_reason != "cancelled" {
        let finished_at_ms = Utc::now().timestamp_millis();
        let last_input_tokens = usage.as_ref().map_or(0, |u| u.input_tokens);
        let saved = SavedAgentSession {
            conversation_id: conversation_id.to_owned(),
            role: role.name.clone(),
            binding_id: binding_id.clone(),
            provider: role.provider.as_str().to_owned(),
            model: role.model.clone(),
            acp_session_id: String::new(),
            worktree_path: format!("remote:{target_node}:{effective_wt}"),
            updated_at: finished_at_ms / 1000,
            last_input_tokens: Some(last_input_tokens),
            sent_ref_hashes_json: None,
            config_signature: Some(
                role.materialized_config_signature_with_isolation(
                    &resolved.binding,
                    &cfg.acp.tool_isolation,
                ),
            ),
        };
        if let Ok(true) = state
            .store
            .upsert_agent_session_for_incarnation(&saved, conversation_incarnation)
        {
            state.sessions.record_remote_warm_binding(
                conversation_id,
                conversation_incarnation,
                &role.name,
                crate::state::WarmBindingInfo {
                    binding_id: binding_id.clone(),
                    provider: role.provider.as_str().to_owned(),
                    last_used_at_ms: finished_at_ms,
                    last_turn_finished_at_ms: finished_at_ms,
                    last_input_tokens,
                    turn_count: 1,
                    last_slice_id: provenance.slice_id.clone(),
                },
            );
            // Deletion may have cleared the cache between the upsert and cache write.
            if !state
                .store
                .conversation_matches_incarnation(conversation_id, conversation_incarnation)
                .unwrap_or(false)
            {
                state.sessions.clear_remote_warm_binding(
                    conversation_id, Some(conversation_incarnation), &role.name, Some(binding_id),
                );
            }
        }
    } else {
        state.sessions.clear_remote_warm_binding(
            conversation_id, Some(conversation_incarnation), &role.name, Some(binding_id),
        );
    }

    finalize_turn_output(
        state,
        cfg,
        conversation_id,
        conversation_incarnation,
        invocation_id,
        role,
        Some(resolved),
        effective_mode,
        run_id,
        &effective_wt,
        base_commit,
        None,
        target_node,
        refs,
        packet_blob,
        &opt_report,
        entry_point_observation,
        None,
        None,
        final_text,
        stop_reason,
        usage,
        turn_diff,
        error_str,
        finished_state,
        provenance,
        cold_reviewer_enforced,
        None,
        0,
        None,
        None,
        None,
        None,
        false,
    )
}

/// Capture one tree for the diff, review pointers, and check freshness.
async fn build_worktree_prepack(
    state: &AppState,
    cfg: &ProjectConfig,
    wt_ctx: &WorktreeContext,
    wt_root: &Path,
    include_checks: bool,
) -> (Option<TurnDiff>, Option<String>) {
    let tree = state.worktrees.snapshot_tree(wt_root).await.ok();
    let mut diff = None;
    if let Some(tree) = &tree {
        let from_ref = wt_ctx
            .repo_branch
            .as_deref()
            .filter(|branch| !branch.is_empty())
            .unwrap_or("HEAD");
        let mut ignores = cfg.ignore_paths.clone();
        ignores.extend([".env*", "**/.env*/**", "**/.args0/state.db*"].map(str::to_owned));
        diff = state
            .worktrees
            .diff_trees_filtered(wt_root, from_ref, tree, None, &ignores)
            .await
            .ok();
    }
    let checks = if include_checks {
        worktree_check_summary(state, cfg, wt_ctx, tree.as_deref())
    } else {
        None
    };
    (diff, checks)
}

fn reusable_check(cfg: &ProjectConfig, run: &args0_core::checks::CheckRun, tree: Option<&str>) -> bool {
    use args0_core::checks::{check_fingerprint, CheckStatus};
    cfg.optimizer.entry_points.enabled && cfg.optimizer.entry_points.evidence_reuse
        && tree.is_some_and(|sha| !sha.is_empty() && run.tree_sha.as_deref() == Some(sha))
        && matches!(run.status, CheckStatus::Passed | CheckStatus::Failed)
        && cfg.checks.iter().any(|spec| {
            spec.name == run.name && spec.deterministic && !spec.job
                && run.spec_fingerprint.as_deref() == Some(check_fingerprint(spec, &cfg.worktree.env).as_str())
        })
}

fn worktree_check_summary(
    state: &AppState,
    cfg: &ProjectConfig,
    worktree: &WorktreeContext,
    tree: Option<&str>,
) -> Option<String> {
    let mut runs = state
        .store
        .latest_check_runs(&worktree.slug)
        .unwrap_or_default();
    if runs.is_empty() && worktree.git_policy == GitPolicy::Scratch {
        if let (Some(parent), Some(tree)) = (&worktree.snapshot_from_worktree, tree) {
            runs = state.store.latest_check_runs(parent).unwrap_or_default();
            runs.retain(|run| run.tree_sha.as_deref() == Some(tree));
        }
    }
    let rows: Vec<_> = runs
        .iter()
        .map(|run| {
            if reusable_check(cfg, run, tree) {
                format!("{}: {:?} (reused)", run.name, run.status)
            } else if tree.is_some() && run.tree_sha.as_deref() == tree {
                format!("{}: {:?}", run.name, run.status)
            } else if tree.is_some() && run.tree_sha.is_some() {
                format!("{}: stale", run.name)
            } else {
                format!("{}: freshness unknown", run.name)
            }
        })
        .collect();
    (!rows.is_empty()).then(|| rows.join(", "))
}

/// New-side line ranges for actual edits, using the adjacent live line for deletions.
fn diff_changed_lines(section: &str) -> Vec<usize> {
    let mut changed = Vec::new();
    let mut line = None;
    for text in section.lines() {
        if let Some(header) = text.strip_prefix("@@ ") {
            line = header
                .split_whitespace()
                .nth(1)
                .and_then(|range| range.strip_prefix('+'))
                .and_then(|range| range.split(',').next()?.parse::<usize>().ok());
        } else if let Some(current) = line {
            match text.as_bytes().first() {
                Some(b'+') => {
                    changed.push(current);
                    line = Some(current.saturating_add(1));
                }
                Some(b'-') => changed.push(current.max(1)),
                Some(b' ') => line = Some(current.saturating_add(1)),
                _ => {}
            }
        }
    }
    changed.sort_unstable();
    changed.dedup();
    changed
}

fn reviewer_entry_points(
    policy: &AnalysisPathPolicy<'_>,
    root: &Path,
    live: &TurnDiff,
    content: &str,
    cited_texts: &[&str],
    strategy: ReviewStrategy,
    impact_summary: bool,
    index: Option<&RelationIndex>,
    relations: &mut RelationObservation,
) -> EntryPointPlan {
    let sections: HashMap<_, _> = split_unified_diff_sections(&live.unified_diff)
        .into_iter()
        .filter_map(|(path, section)| Some((path?, section)))
        .collect();
    let mut candidates: Vec<_> = live
        .files
        .iter()
        .filter(|file| !file.binary && policy.allows(&file.path))
        .collect();
    let paths: Vec<_> = candidates.iter().map(|file| file.path.as_str()).collect();
    let query = extract_prompt_query(content, cited_texts, &paths);
    let anchors: HashSet<_> = query
        .anchors
        .iter()
        .map(|anchor| anchor.path.as_str())
        .collect();
    candidates.sort_by_key(|file| {
        (
            !anchors.contains(file.path.as_str()),
            std::cmp::Reverse(file.additions.saturating_add(file.deletions)),
            file.path.as_str(),
        )
    });
    let mut files = Vec::new();
    for file in candidates {
        if files.len() >= policy.cfg.max_files {
            break;
        }
        let mut live_names = HashSet::new();
        let symbols = if let Some(source) = policy.read(root, &file.path) {
            let changed = sections
                .get(&file.path)
                .map_or_else(Vec::new, |section| diff_changed_lines(section));
            let all = extract_symbols(&file.path, &source);
            live_names.extend(all.iter().map(|symbol| symbol.name.clone()));
            all.into_iter()
                .filter(|symbol| {
                    let start = changed.partition_point(|&line| line < symbol.start_line);
                    changed
                        .get(start)
                        .is_some_and(|&line| line <= symbol.end_line)
                })
                .collect()
        } else if !root.join(&file.path).exists()
            && sections.get(&file.path).is_some_and(|section| {
                section
                    .lines()
                    .any(|line| line.starts_with("deleted file mode 100"))
            })
        {
            Vec::new()
        } else {
            continue;
        };
        let removed_symbols = sections
            .get(&file.path)
            .map(|section| removed_declarations(&file.path, section, &live_names))
            .unwrap_or_default();
        files.push(ReviewEntryFile {
            path: file.path.clone(),
            additions: file.additions,
            deletions: file.deletions,
            symbols,
            removed_symbols,
        });
    }
    let impact = index.map(|index| {
        let mut changed = Vec::new();
        for file in &files {
            let new = file
                .symbols
                .iter()
                .filter(|s| !s.is_test)
                .map(|s| (&s.name, ChangeSide::New));
            let old = file
                .removed_symbols
                .iter()
                .map(|name| (name, ChangeSide::Old));
            for (name, side) in new.chain(old) {
                if let Some(name) = bare_symbol_name(name) {
                    changed.push(ChangedSymbol {
                        name: name.to_owned(),
                        side,
                    });
                }
            }
        }
        let exclude = live
            .files
            .iter()
            .filter(|f| policy.allows(&f.path))
            .map(|f| f.path.clone())
            .collect();
        let result = index.impact(&changed, &exclude, policy.cfg.max_files);
        *relations = RelationObservation::used(&result);
        result
    });
    let mut plan = build_strategy_review_card(
        files,
        &query,
        policy.cfg,
        strategy,
        impact_summary,
        impact.as_ref(),
    );
    if strategy == ReviewStrategy::Impact && impact.is_none() && !plan.markdown.is_empty() {
        let status = match relations.status {
            RelationStatus::Missing => "missing",
            RelationStatus::Stale => "stale",
            _ => "unavailable",
        };
        let line = format!("\nConsumer locations unavailable ({status})");
        if plan.markdown.chars().count() + line.len() <= policy.cfg.max_chars {
            plan.markdown.push_str(&line);
        }
    }
    plan
}

/// Declarations that appear on removed diff lines but no longer exist live.
fn removed_declarations(path: &str, section: &str, live_names: &HashSet<String>) -> Vec<String> {
    let removed: String = section
        .lines()
        .filter(|line| line.starts_with('-') && !line.starts_with("---"))
        .map(|line| format!("{}\n", &line[1..]))
        .collect();
    let mut names = Vec::new();
    for symbol in extract_symbols(path, &removed) {
        if !symbol.is_test && !live_names.contains(&symbol.name) && !names.contains(&symbol.name) {
            names.push(symbol.name);
        }
    }
    names
}

async fn worker_entry_points(
    state: &AppState,
    policy: &AnalysisPathPolicy<'_>,
    snapshot: &RepoAnalysisSnapshot,
    conversation_id: &str,
    content: &str,
    cited_texts: &[&str],
    worktree_root: Option<&Path>,
) -> (EntryPointPlan, Vec<String>, RelationObservation) {
    let mut overlay = BTreeMap::new();
    if let Some(root) = worktree_root {
        let changed = match changed_paths_since(state, root, &snapshot.head_sha).await {
            Some(paths) => paths,
            None => dirty_paths(state, root).await,
        };
        let mut indexed = 0;
        for path in changed.into_iter().filter(|path| policy.allows(path)) {
            let replacement = if indexed < policy.cfg.max_indexed_files {
                policy
                    .read(root, &path)
                    .map(|text| IndexedFile::from_text(&path, &text))
            } else {
                None
            };
            indexed += usize::from(replacement.is_some());
            overlay.insert(path, replacement);
        }
    }

    let overrides = overlay
        .iter()
        .map(|(path, file)| (path.clone(), file.as_ref()))
        .collect();
    let view = snapshot.with_overrides(&overrides);
    let paths = view.paths();
    let query = extract_prompt_query(content, cited_texts, &paths);
    let working_set = if policy.cfg.include_thread_working_set {
        let prior = state
            .store
            .recent_results(Some(conversation_id), i64::MAX, 64)
            .unwrap_or_default();
        build_thread_working_set(conversation_id, &prior, &paths, worktree_root)
    } else {
        Default::default()
    };
    let touched = working_set
        .files
        .iter()
        .take(policy.cfg.max_files)
        .map(|f| {
            f.path
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect()
        })
        .collect();
    let cfg = policy.cfg;
    let mut plan = view.build_working_set_card(&query, &working_set, cfg);
    let mut relations = RelationObservation::default();
    if cfg.include_relation_rows
        && matches!(plan.mode, EntryPointMode::Turn0Index | EntryPointMode::ThreadWorkingSet)
    {
        let changed = view.worker_relation_symbols(&plan, &query, &working_set, cfg);
        if !changed.is_empty() {
            let index = match worktree_root {
                Some(root) => live_relations(state, policy, snapshot, root).await,
                None => Err(RelationStatus::Unavailable),
            };
            match index {
                Ok(index) => {
                    let exclude = plan.predicted_files.iter().cloned().collect();
                    let limit = cfg.max_files.saturating_sub(plan.predicted_files.len()).max(1);
                    let result = index.impact(&changed, &exclude, limit);
                    relations = RelationObservation::used(&result);
                    plan = append_relation_rows(plan, &result, cfg);
                }
                Err(status) => relations.status = status,
            }
        }
    }
    (plan, touched, relations)
}

/// Returns the rendered prepack and the bytes of live patch that can replace cited sections.
fn render_live_prepack(
    prepack: &ReviewerPrepack,
    diff_limit: usize,
    budget: usize,
    heading: &str,
) -> (String, usize) {
    let diff_len = prepack.unified_diff.as_ref().map_or(0, String::len);
    let mut limit = diff_len
        .min(if diff_limit == 0 {
            diff_len
        } else {
            diff_limit
        })
        .min(budget);
    if limit > 0 {
        let rendered = format_worktree_prepack(prepack, limit, heading);
        if rendered.len() <= budget {
            return (rendered, limit);
        }
        limit = limit.saturating_sub(rendered.len() - budget + 128);
        if limit > 0 {
            let rendered = format_worktree_prepack(prepack, limit, heading);
            if rendered.len() <= budget {
                return (rendered, limit);
            }
        }
    }
    let summary = ReviewerPrepack {
        diff_stat: prepack.diff_stat.clone(),
        checks_summary: prepack.checks_summary.clone(),
        unified_diff: None,
    };
    let mut rendered = format_worktree_prepack(&summary, 0, heading);
    if diff_len > 0 && !rendered.is_empty() {
        rendered.push_str(&format!(
            "\n_Diff omitted ({diff_len} bytes); inspect the changed files for details._\n"
        ));
    }
    if rendered.len() > budget {
        rendered.clear();
    }
    (rendered, 0)
}

const ENTRY_POINT_OBSERVATION_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum EntryPointExposure {
    Warm,
    Disabled,
    Control,
    Shadow,
    Unavailable,
    Abstained,
    Delivered,
    Partial,
    Dropped,
}

#[derive(Debug, Clone)]
struct EntryPointObservation {
    evidence_reuse: Option<evidence_cache::Counts>,
    relations: RelationObservation,
    arm: EntryPointExperimentArm,
    experiment_id: String,
    experiment_enabled: bool,
    isolated_review: bool,
    snapshot_revision: Option<String>,
    ranking_weights: Option<args0_core::entry_points::SignalWeights>,
    review_strategy: Option<ReviewStrategy>,
    cold: bool,
    candidate: Option<EntryPointPlan>,
    acquisition_ms: u64,
    exposure: EntryPointExposure,
    delivered_chars: usize,
}

impl EntryPointObservation {
    fn metadata(&self, role: &Role, outcome: &TurnOutcomeMetrics) -> Value {
        let candidate_chars = self
            .candidate
            .as_ref()
            .map(|plan| plan.markdown.chars().count())
            .unwrap_or(0);
        let mut meta = serde_json::json!({
            "version": ENTRY_POINT_OBSERVATION_VERSION,
            "arm": self.arm,
            "experiment_id": self.experiment_id,
            "experiment_enabled": self.experiment_enabled,
            "isolated_review": self.isolated_review,
            "snapshot_revision": self.snapshot_revision,
            "ranking_weights": self.ranking_weights,
            "strategy": self.review_strategy,
            "relations": self.relations,
            "cold": self.cold,
            "role_class": &role.role_class,
            "acquisition_ms": self.acquisition_ms,
            "candidate_mode": self.candidate.as_ref().map(|plan| plan.mode),
            "candidate_chars": candidate_chars,
            "delivered_chars": self.delivered_chars,
            "exposure": self.exposure,
            "outcome": outcome,
        });
        if let Some(counts) = &self.evidence_reuse {
            meta["evidence_reuse"] = serde_json::json!(counts);
        }
        meta
    }

    /// Score every arm against the same evidence so arms stay comparable.
    fn outcome(
        &self,
        role: &Role,
        policy: &AnalysisPathPolicy<'_>,
        calls: &[Value],
        turn_diff: Option<&TurnDiff>,
    ) -> TurnOutcomeMetrics {
        let basis = if role.role_class == RoleClass::Reviewer || self.isolated_review {
            TargetBasis::NotApplicable
        } else {
            TargetBasis::TurnDiff
        };
        let targets: Option<BTreeSet<String>> = turn_diff.map(|diff| {
            diff.files
                .iter()
                .map(|file| file.path.as_str())
                .filter(|path| policy.allows(path))
                .map(str::to_owned)
                .collect()
        });
        let predicted = self.candidate.as_ref().map(|plan| plan.predicted_files.as_slice());
        score_turn_outcome(predicted, calls, targets.as_ref(), basis)
    }

    fn legacy_plan(&self) -> Option<EntryPointPlan> {
        // Impact predicts unchanged consumers outside the legacy target set.
        let excluded_strategy = matches!(
            self.review_strategy,
            Some(ReviewStrategy::Impact | ReviewStrategy::Independent)
        );
        if !excluded_strategy
            && self.arm == EntryPointExperimentArm::Active
            && matches!(
                self.exposure,
                EntryPointExposure::Delivered | EntryPointExposure::Abstained
            )
        {
            self.candidate.clone()
        } else {
            None
        }
    }
}

fn entry_point_exposure(
    cold: bool,
    cfg_enabled: bool,
    arm: EntryPointExperimentArm,
    candidate: Option<&EntryPointPlan>,
    injected: bool,
    final_user_prompt: &str,
) -> (EntryPointExposure, usize) {
    if !cold {
        return (EntryPointExposure::Warm, 0);
    }
    if !cfg_enabled || arm == EntryPointExperimentArm::Disabled {
        return (EntryPointExposure::Disabled, 0);
    }
    match arm {
        EntryPointExperimentArm::Control => return (EntryPointExposure::Control, 0),
        EntryPointExperimentArm::Shadow => return (EntryPointExposure::Shadow, 0),
        EntryPointExperimentArm::Active => {}
        EntryPointExperimentArm::Disabled => return (EntryPointExposure::Disabled, 0),
    }
    let Some(card) = candidate else {
        return (EntryPointExposure::Unavailable, 0);
    };
    if card.mode == EntryPointMode::Abstained || card.markdown.is_empty() {
        return (EntryPointExposure::Abstained, 0);
    }
    if !injected {
        return (EntryPointExposure::Dropped, 0);
    }
    // The card is the leading prefix of the prepack attachment, which the optimizer
    // places at the start of user_prompt only when the complete attachment is retained.
    if final_user_prompt.starts_with(&card.markdown) {
        return (
            EntryPointExposure::Delivered,
            card.markdown.chars().count(),
        );
    }
    if !final_user_prompt.is_empty()
        && final_user_prompt.len() < card.markdown.len()
        && card.markdown.starts_with(final_user_prompt)
    {
        return (
            EntryPointExposure::Partial,
            final_user_prompt.chars().count(),
        );
    }
    (EntryPointExposure::Dropped, 0)
}

fn remove_duplicate_ref_sections(
    ref_diffs: &mut HashMap<i64, String>,
    live: &str,
    shown_bytes: usize,
) {
    let mut shown = HashSet::new();
    for (_, section) in split_unified_diff_sections(live) {
        let offset = section.as_ptr() as usize - live.as_ptr() as usize;
        if offset + section.len() <= shown_bytes {
            shown.insert(section.trim_end());
        }
    }
    ref_diffs.retain(|_, diff| {
        let sections = split_unified_diff_sections(diff);
        if sections.is_empty() || sections.iter().any(|(path, _)| path.is_none()) {
            return true;
        }
        let remaining: String = sections
            .into_iter()
            .map(|(_, section)| section)
            .filter(|section| !shown.contains(section.trim_end()))
            .collect();
        *diff = remaining;
        !diff.is_empty()
    });
}

#[allow(clippy::too_many_arguments)]
/// Loads the role's instruction packs (project `.args0/packs`, then user packs). A pack that
/// fails to load or verify is skipped so it never blocks a turn.
fn resolve_role_packs(project_root: &Path, role: &Role, warn: bool) -> Vec<args0_core::packs::LoadedPack> {
    if role.packs.is_empty() {
        return Vec::new();
    }
    let dirs = args0_core::packs::search_dirs(project_root);
    let (packs, errors) = args0_core::packs::resolve_packs(&dirs, &role.packs);
    if warn {
        for error in errors {
            tracing::warn!(role = %role.name, "skipping instruction pack: {error}");
        }
    }
    packs
}

async fn assemble_and_optimize_packet(
    state: &AppState,
    cfg: &ProjectConfig,
    conversation_id: &str,
    role: &Role,
    content: &str,
    refs: &[i64],
    effective_mode: &SessionMode,
    include_system: bool,
    isolated_review: bool,
    review_slot: Option<ReviewSlot>,
    raw_prior_turns: Vec<Turn>,
    handoff: Option<(SessionRotationReason, u64)>,
    already_sent_refs: HashMap<i64, String>,
    prev_cache_prefix_hash: Option<String>,
    worktree_ctx: Option<&WorktreeContext>,
    worktree_root: Option<&Path>,
) -> anyhow::Result<(ContextPacket, OptimizationReport, EntryPointObservation)> {
    let ref_msgs = state.store.get_messages_by_ids(refs).unwrap_or_default();
    let mut ref_diffs = HashMap::new();
    for m in ref_msgs.iter().filter(|m| should_inline_ref_diff(m)) {
        if let Some(hash) = &m.diff_blob {
            if let Ok(bytes) = state.blobs.get(hash) {
                ref_diffs.insert(m.id, String::from_utf8_lossy(&bytes).into_owned());
            }
        }
    }
    let policy = AnalysisPathPolicy::new(&cfg.ignore_paths, &cfg.optimizer.entry_points);
    let acquisition_started = std::time::Instant::now();
    let experiment_arm = assign_entry_point_experiment(
        policy.cfg,
        &args0_core::config::project_id(&state.project_root),
        conversation_id,
    );
    let cold = include_system;
    let review_strategy = isolated_review.then(|| {
        ReviewStrategy::resolve(
            role.review_strategy,
            policy.cfg.review_strategy_allocation,
            review_slot,
        )
    });
    let impact_summary = review_strategy.is_some_and(|s| s.wants_impact_summary(review_slot));
    let snapshot = cold
        .then(|| state.repo_analysis.snapshot(cfg))
        .flatten();
    let workspace_repo = worktree_ctx.is_some_and(|ctx| ctx.git_policy == GitPolicy::WorkspaceRepo);
    let repo_orientation = snapshot
        .as_ref()
        .filter(|_| !workspace_repo)
        .and_then(|snapshot| snapshot.orientation(policy.cfg));
    let session_cfg = &cfg.optimizer.session;
    let prepack_mode = if isolated_review {
        (include_system && session_cfg.prepack_reviewer_diff)
            .then_some((true, "Pre-Packed Review Context"))
    } else if session_cfg.prepack_worker_diff && ref_diffs.is_empty() {
        Some((include_system, "Current Worktree State"))
    } else {
        None
    };
    let needs_review_card = isolated_review
        && cold
        && policy.cfg.enabled
        && matches!(
            experiment_arm,
            EntryPointExperimentArm::Active | EntryPointExperimentArm::Shadow
        );
    let (live, checks) = match (worktree_ctx, worktree_root) {
        (Some(ctx), Some(root)) if prepack_mode.is_some() || needs_review_card => {
            build_worktree_prepack(state, cfg, ctx, root, prepack_mode.is_some()).await
        }
        _ => (None, None),
    };

    let mut attachment = String::new();
    let mut touched_files = Vec::new();
    let max_packet = cfg.optimizer.effective_max_packet_chars();
    // Reserve at least half the packet and room for the instruction before adding optional context.
    let attachment_budget = if max_packet > 0 {
        max_packet.saturating_sub((max_packet / 2).max(content.len().saturating_add(256)))
    } else {
        usize::MAX
    };
    let mut relations = RelationObservation::default();
    let mut entry_point_candidate = None;
    let mut active_card_injected = false;
    let mut pending_review_card = false;
    if cold
        && policy.cfg.enabled
        && matches!(
            experiment_arm,
            EntryPointExperimentArm::Active | EntryPointExperimentArm::Shadow
        )
    {
        let mut cited_texts: Vec<_> = ref_msgs.iter().map(|m| m.content.as_str()).collect();
        for verdict in ref_msgs.iter().filter_map(|m| m.verdict.as_ref()) {
            cited_texts.push(&verdict.summary);
            cited_texts.extend(
                verdict
                    .findings
                    .iter()
                    .filter_map(|finding| finding.file.as_deref()),
            );
        }
        let card = if isolated_review {
            let strategy = review_strategy.unwrap_or_default();
            let mut index = None;
            if strategy == ReviewStrategy::Impact
                || (strategy == ReviewStrategy::Correctness && impact_summary)
            {
                let lookup = match (worktree_root, snapshot.as_deref()) {
                    (None, _) => Err(RelationStatus::Unavailable),
                    _ if workspace_repo => Err(RelationStatus::Missing),
                    (Some(root), Some(base)) if live.is_some() => {
                        live_relations(state, &policy, base, root).await
                    }
                    (_, None) if state.repo_analysis.has_snapshot() => Err(RelationStatus::Stale),
                    (_, None) => Err(RelationStatus::Missing),
                    _ => Err(RelationStatus::NotRequested),
                };
                match lookup {
                    Ok(found) => index = Some(found),
                    Err(status) => relations.status = status,
                }
            }
            worktree_root.zip(live.as_ref()).map(|(root, live)| {
                reviewer_entry_points(
                    &policy,
                    root,
                    live,
                    content,
                    &cited_texts,
                    strategy,
                    impact_summary,
                    index.as_ref(),
                    &mut relations,
                )
            })
        } else {
            let empty = RepoAnalysisSnapshot::default();
            let base = if workspace_repo {
                &empty
            } else {
                snapshot.as_deref().unwrap_or(&empty)
            };
            let (card, touched, observation) = worker_entry_points(
                state,
                &policy,
                base,
                conversation_id,
                content,
                &cited_texts,
                worktree_root,
            )
            .await;
            relations = observation;
            if experiment_arm == EntryPointExperimentArm::Active {
                touched_files = touched;
            }
            Some(card)
        };
        if let Some(card) = card {
            if experiment_arm == EntryPointExperimentArm::Active
                && card.mode != EntryPointMode::Abstained
                && !card.markdown.is_empty()
                && isolated_review
            {
                // Review evidence takes the budget first; the card uses spare room.
                pending_review_card = true;
            } else if experiment_arm == EntryPointExperimentArm::Active
                && card.mode != EntryPointMode::Abstained
                && !card.markdown.is_empty()
                && card.markdown.len().saturating_add(2) <= attachment_budget
            {
                attachment.push_str(&card.markdown);
                attachment.push_str("\n\n");
                active_card_injected = true;
            }
            entry_point_candidate = Some(card);
        }
    }
    let acquisition_ms = acquisition_started.elapsed().as_millis() as u64;

    if let Some((include_diff, heading)) = prepack_mode {
        let diff_stat = live
            .as_ref()
            .filter(|diff| !diff.files.is_empty())
            .map(|diff| {
                format!(
                    "{} file(s), +{} / -{} ({})",
                    diff.files.len(),
                    diff.total_additions,
                    diff.total_deletions,
                    diff.files
                        .iter()
                        .take(12)
                        .map(|file| file.path.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            });
        let prepack = ReviewerPrepack {
            diff_stat,
            checks_summary: checks,
            unified_diff: live.and_then(|diff| include_diff.then_some(diff.unified_diff)),
        };
        let (markdown, shown_bytes) = render_live_prepack(
            &prepack,
            cfg.optimizer.max_tool_output_chars.saturating_mul(2),
            attachment_budget.saturating_sub(attachment.len()),
            heading,
        );
        let historical = content.split(|ch: char| !ch.is_alphabetic()).any(|word| {
            [
                "compare",
                "comparison",
                "historical",
                "history",
                "previous",
                "prior",
                "earlier",
                "before",
            ]
            .iter()
            .any(|term| word.eq_ignore_ascii_case(term))
        });
        if isolated_review && !historical && shown_bytes > 0 {
            if let Some(diff) = &prepack.unified_diff {
                remove_duplicate_ref_sections(&mut ref_diffs, diff, shown_bytes);
            }
        }
        attachment.push_str(&markdown);
    }
    if pending_review_card {
        if let Some(card) = entry_point_candidate.as_ref() {
            if attachment.len() + card.markdown.len() + 2 <= attachment_budget {
                attachment.insert_str(0, &format!("{}\n\n", card.markdown));
                active_card_injected = true;
            }
        }
    }

    let project_memory =
        load_project_memory(worktree_root, &state.project_root, &cfg.context_files);
    let max_diff_inline = if cfg.optimizer.enable_diff_compaction {
        0
    } else {
        cfg.optimizer.max_tool_output_chars
    };
    let packs = resolve_role_packs(&state.project_root, role, true);
    let mut packet = assemble_packet_with_options(
        role,
        project_memory.as_deref(),
        content,
        &ref_msgs,
        &ref_diffs,
        max_diff_inline,
        worktree_ctx,
        PacketAssembleOptions {
            away_mode: state.away_mode(),
            profile: cfg.profile,
            kernel_enabled: cfg.kernel.enabled,
            artifacts_enabled: cfg.artifacts.enabled,
            include_system,
            repo_orientation,
            packs: &packs,
        },
    );
    packet.history_turns = if isolated_review && include_system {
        Vec::new()
    } else if let Some((reason, tokens)) = handoff {
        build_compact_handoff_turns(&raw_prior_turns, reason, tokens, &touched_files)
    } else {
        raw_prior_turns
    };
    packet.context.conversation_id = Some(conversation_id.to_string());
    packet.context.session_mode = Some(effective_mode.clone());
    packet.context.already_sent_refs = already_sent_refs;
    packet.context.prev_cache_prefix_hash = prev_cache_prefix_hash;
    let mut evidence_reuse = None;
    if handoff.is_some() && evidence_cache::allowed(cfg, role, isolated_review) {
        if let Some(root) = worktree_root {
            let mut budget = attachment_budget.saturating_sub(attachment.len() + 2);
            if max_packet > 0 {
                budget = budget.min(max_packet.saturating_sub(packet.user_prompt.len() + attachment.len() + 3));
            }
            match evidence_cache::validate(state, cfg, conversation_id, root, budget) {
                Ok((block, counts)) => {
                    if !block.is_empty() {
                        if !attachment.is_empty() {
                            attachment.push_str("\n\n");
                        }
                        attachment.push_str(&block);
                    }
                    evidence_reuse = Some(counts);
                }
                Err(err) => tracing::warn!(error = %err, "Evidence validation failed"),
            }
        }
    }
    let (opt_packet, opt_report) = OptimizationPipeline::from_config(&cfg.optimizer)
        .with_worktree_prepack(attachment.trim_end().to_owned(), max_packet)
        .run(packet)
        .await?;
    if opt_report.external_plugin_fallback {
        tracing::warn!(
            role = %role.name,
            "External optimizer plugin failed; falling back to built-in optimized packet"
        );
    }
    let (exposure, delivered_chars) = entry_point_exposure(
        cold,
        policy.cfg.enabled,
        experiment_arm,
        entry_point_candidate.as_ref(),
        active_card_injected,
        &opt_packet.user_prompt,
    );
    let worker_snapshot = snapshot.as_ref().filter(|_| !workspace_repo && !isolated_review);
    let observation = EntryPointObservation {
        evidence_reuse,
        relations,
        arm: experiment_arm,
        experiment_id: policy.cfg.experiment.id.clone(),
        experiment_enabled: policy.cfg.enabled && policy.cfg.experiment.is_enabled(),
        isolated_review,
        snapshot_revision: worker_snapshot.map(|s| s.head_sha.clone()),
        ranking_weights: worker_snapshot.map(|s| s.calibrated_weights.clone()),
        review_strategy,
        cold,
        candidate: entry_point_candidate,
        acquisition_ms,
        exposure,
        delivered_chars,
    };
    Ok((opt_packet, opt_report, observation))
}

#[allow(clippy::too_many_arguments)]
fn finalize_turn_output(
    state: &AppState,
    cfg: &ProjectConfig,
    conversation_id: &str,
    conversation_incarnation: &str,
    invocation_id: i64,
    role: &Role,
    resolved_binding: Option<&crate::routing::ResolvedBinding>,
    effective_mode: &SessionMode,
    run_id: &str,
    wt_slug: &str,
    base_commit: Option<String>,
    snapshot_from_worktree: Option<String>,
    runner_node: &str,
    refs: &[i64],
    packet_blob: Option<String>,
    opt_report: &OptimizationReport,
    entry_point_observation: EntryPointObservation,
    evidence_tree: Option<&str>,
    worktree_root: Option<&Path>,
    final_text: String,
    stop_reason: String,
    mut usage: Option<TokenUsage>,
    turn_diff: Option<TurnDiff>,
    error_str: Option<String>,
    finished_state: Option<ActiveRunState>,
    provenance: &DelegationProvenance,
    cold_reviewer_enforced: bool,
    rotation_reason: Option<SessionRotationReason>,
    estimated_prefill_avoided: u64,
    cold_cache_warning: Option<&str>,
    effective_thinking_level: Option<&str>,
    thinking_scale_reason: Option<&str>,
    circuit_breaker_reason: Option<&str>,
    worktree_rolled_back: bool,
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
            ..Default::default()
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
    if let Some(resolved) = resolved_binding {
        meta.insert("binding_id".into(), Value::String(resolved.binding.id.clone()));
        meta.insert(
            "tier".into(),
            Value::String(resolved.binding.tier.as_str().to_string()),
        );
        meta.insert("family".into(), Value::String(resolved.effective_family.clone()));
        meta.insert(
            "selection_reason".into(),
            Value::String(resolved.selection_reason.as_str().to_string()),
        );
        if !resolved.warnings.is_empty() {
            if let Ok(w) = serde_json::to_value(&resolved.warnings) {
                meta.insert("routing_warnings".into(), w);
            }
        }
        if let Ok(dl) = serde_json::to_value(&resolved.decision_log) {
            meta.insert("routing_decision".into(), dl);
        }
    }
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
    if let Some(reason) = rotation_reason {
        meta.insert(
            "session_rotation_reason".into(),
            Value::String(reason.as_str().to_string()),
        );
    }
    if estimated_prefill_avoided > 0 {
        meta.insert(
            "estimated_uncached_prefill_avoided".into(),
            Value::from(estimated_prefill_avoided),
        );
    }
    if let Some(warn) = cold_cache_warning {
        meta.insert("cold_cache_warning".into(), Value::String(warn.to_string()));
    }
    if let Some(level) = effective_thinking_level {
        meta.insert(
            "effective_thinking_level".into(),
            Value::String(level.to_string()),
        );
    }
    if let Some(reason) = thinking_scale_reason {
        meta.insert(
            "thinking_scale_reason".into(),
            Value::String(reason.to_string()),
        );
    }
    if let Some(cb) = circuit_breaker_reason {
        meta.insert(
            "circuit_breaker_reason".into(),
            Value::String(cb.to_string()),
        );
    }
    if worktree_rolled_back {
        meta.insert("worktree_rolled_back".into(), Value::Bool(true));
    }

    let mut child_message_ids: Vec<i64> = Vec::new();
    if let Some(fs) = finished_state {
        if !fs.view.tool_calls.is_empty() {
            let mut tool_calls = fs.view.tool_calls.clone();
            close_out_tool_calls(&mut tool_calls, now_ms());
            if let Ok(tcs) = serde_json::to_value(&tool_calls) {
                meta.insert("tool_calls".into(), tcs);
            }
        }
        if !fs.view.cold_resumes.is_empty() {
            if let Ok(v) = serde_json::to_value(&fs.view.cold_resumes) {
                meta.insert("cold_resumes".into(), v);
            }
        }
        insert_git_commit_meta(&mut meta, &fs.git_commits);
        if !fs.view.qa_interactions.is_empty() {
            if let Ok(qas) = serde_json::to_value(&fs.view.qa_interactions) {
                meta.insert("qa_interactions".into(), qas);
            }
        }
        if !fs.delegations.is_empty() {
            meta.insert("delegations".into(), Value::Array(fs.delegations));
        }
        if let Some(ref esc) = fs.escalation_request {
            if let Ok(val) = serde_json::to_value(esc) {
                meta.insert("escalation_request".into(), val);
            }
        }
        if let Some(ref lm) = fs.view.lease_mode {
            meta.insert("lease_mode".into(), Value::String(lm.clone()));
        }
        if !fs.view.write_paths.is_empty() {
            if let Ok(wp) = serde_json::to_value(&fs.view.write_paths) {
                meta.insert("write_paths".into(), wp);
            }
        }
        if !fs.lease_violations.is_empty() {
            if let Ok(lv) = serde_json::to_value(&fs.lease_violations) {
                meta.insert("lease_violations".into(), lv);
            }
        }
        child_message_ids = fs.child_message_ids;
    }

    let calls = meta
        .get("tool_calls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let outcome = entry_point_observation.outcome(
        role,
        &AnalysisPathPolicy::new(&cfg.ignore_paths, &cfg.optimizer.entry_points),
        &calls,
        turn_diff.as_ref(),
    );
    meta.insert(
        "entry_point_observation".into(),
        entry_point_observation.metadata(role, &outcome),
    );
    if let Some(plan) = entry_point_observation.legacy_plan() {
        let calls = calls.as_slice();
        let changed_paths = turn_diff
            .iter()
            .flat_map(|diff| diff.files.iter().map(|file| file.path.as_str()));
        let root = worktree_root.or_else(|| {
            turn_diff
                .as_ref()
                .map(|diff| diff.worktree_path.as_path())
                .filter(|path| path.is_absolute())
        });
        let telemetry = evaluate_entry_points(plan, calls, changed_paths, &final_text, root);
        if let Ok(value) = serde_json::to_value(telemetry) {
            meta.insert("entry_points".into(), value);
        }
    }

    let is_clean_completion = error_str.is_none() && stop_reason != "cancelled";
    if is_clean_completion && role.role_class != RoleClass::Reviewer {
        let slices = args0_core::interaction::extract_slice_contracts(&final_text);
        if !slices.is_empty() {
            if let Ok(val) = serde_json::to_value(&slices) {
                meta.insert("slice_contracts".into(), val);
            }
        }
    }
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
        .insert_message_for_incarnation(
            conversation_id,
            conversation_incarnation,
            MessageKind::Result,
            Some(&role.name),
            &final_text,
            refs,
            verdict.as_ref(),
            diff_blob.as_deref(),
            usage.as_ref(),
            &meta,
        )
        .ok()
        .flatten();

    if let Some(ref msg) = stored {
        if is_clean_completion && !worktree_rolled_back
            && evidence_cache::allowed(cfg, role, cold_reviewer_enforced || entry_point_observation.isolated_review)
        {
            if let Some(root) = worktree_root {
                if let Err(err) = evidence_cache::capture(state, cfg, msg, root, evidence_tree) {
                    tracing::warn!(error = %err, "Evidence capture failed");
                }
            }
        }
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
        // A detached child that finished after this run left `active_runs` but before the
        // patch above wasn't in `child_message_ids` and found no parent message to link to.
        // Children's own linking reads the invocation patched above, so anything persisted
        // from here on links itself; this sweep catches the ones persisted in between.
        reconcile_child_links(state, conversation_id, run_id, msg.id);

        let usage_for_cost = usage.clone().unwrap_or(TokenUsage {
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            saved_tokens_estimate: opt_report.saved_tokens_estimate,
            ..Default::default()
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
            binding_id: resolved_binding.map(|r| r.binding.id.clone()),
            tier: resolved_binding.map(|r| r.binding.tier.as_str().to_string()),
            family: resolved_binding.map(|r| r.effective_family.clone()),
            selection_reason: resolved_binding.map(|r| r.selection_reason.as_str().to_string()),
            cold_resume_count: cold_resume_totals(&msg.meta).0,
            cold_resume_est_prefill_tokens: cold_resume_totals(&msg.meta).1,
            packs: resolve_role_packs(&state.project_root, role, false)
                .iter()
                .map(|p| p.label())
                .collect(),
            created_at: msg.created_at,
        };
        if let Ok(Some(_)) = state.store.insert_token_ledger_for_incarnation(&ledger_entry, conversation_incarnation) {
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
                if let Ok(Some(ledger_msg)) = state.store.insert_message_for_incarnation(
                    conversation_id,
                    conversation_incarnation,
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

    if stored.is_some() && diff_blob.is_some() {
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
const CANCELLED_BEFORE_START: &str =
    "[Cancelled] The run was cancelled before it started (its parent run was cancelled).";


/// Known provider renderings of the upstream "stale session / entity" error, compared
/// case-insensitively after [`normalize_provider_error`].
const STALE_SESSION_ERROR_TEXTS: &[&str] = &[
    "not_found (code 404): requested entity was not found",
    "not_found (404): requested entity was not found",
    "not_found: requested entity was not found",
    "404 not_found: requested entity was not found",
    "requested entity was not found",
    "not_found (code 404)",
];

/// Strips what providers put around the error text: a leading warning glyph, an `Error:`
/// label, surrounding whitespace and a trailing period. Nothing else (no backticks or
/// Markdown), so prose that merely mentions the error doesn't normalize into it.
fn normalize_provider_error(text: &str) -> String {
    let mut t = text.trim();
    for glyph in ["⚠️", "⚠", "❌"] {
        if let Some(rest) = t.strip_prefix(glyph) {
            t = rest.trim_start();
        }
    }
    let lower = t.to_ascii_lowercase();
    let lower = ["[acp error]", "error:", "error"]
        .iter()
        .find_map(|p| lower.strip_prefix(p))
        .map(str::trim_start)
        .unwrap_or(&lower);
    lower.trim_end().trim_end_matches('.').trim_end().to_string()
}

/// True when an upstream ACP failure is the stale/expired session or entity error
/// (`NOT_FOUND`, `code 404`, "Requested entity was not found").
///
/// `error_str` is the prompt's JSON-RPC error, if any: a structured provider error, so a
/// substring match is enough. `final_text` is what the agent streamed and is free-form, so
/// it only counts when the *entire* output is one of the known provider error texts
/// ([`STALE_SESSION_ERROR_TEXTS`]). Any answer that merely mentions a 404 never matches.
pub(crate) fn is_stale_session_not_found(error_str: Option<&str>, final_text: &str) -> bool {
    if let Some(err) = error_str {
        let lower = err.to_ascii_lowercase();
        if lower.contains("requested entity was not found")
            || (err.contains("NOT_FOUND") && lower.contains("404"))
            || lower.contains("code 404")
        {
            return true;
        }
    }
    let normalized = normalize_provider_error(final_text);
    STALE_SESSION_ERROR_TEXTS.contains(&normalized.as_str())
}

/// Whether a turn did anything a retry would duplicate: any tool call, or assistant text
/// other than the bare upstream 404 error.
pub(crate) fn turn_made_progress(view_text: &str, tool_calls: usize) -> bool {
    if tool_calls > 0 {
        return true;
    }
    let text = view_text.trim();
    !text.is_empty() && !is_stale_session_not_found(None, text)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct StaleSessionCheck {
    pub stale: bool,
    pub continue_mode: bool,
    /// The session was newly created for this turn (not reused from the pool or reloaded).
    pub session_was_fresh: bool,
    pub already_retried: bool,
    pub made_progress: bool,
    pub cancelled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StaleSessionAction {
    /// Not a stale-session failure.
    None,
    /// Evict the resumed session and retry the turn once on a fresh one.
    Retry,
    /// Evict the session but keep the result (the turn already did work, or was cancelled).
    Evict,
    /// A fresh session also returned 404: keep the result and add an actionable hint.
    Hint,
}

pub(crate) fn stale_session_action(c: StaleSessionCheck) -> StaleSessionAction {
    if !c.stale {
        return StaleSessionAction::None;
    }
    if c.session_was_fresh || c.already_retried {
        return StaleSessionAction::Hint;
    }
    if c.continue_mode && !c.made_progress && !c.cancelled {
        return StaleSessionAction::Retry;
    }
    StaleSessionAction::Evict
}

/// Default transient cooldown applied to a binding after a rate-limit / 429 error (3 minutes).
pub(crate) const DEFAULT_RATE_LIMIT_COOLDOWN_MS: i64 = 180_000;
const MIN_RATE_LIMIT_COOLDOWN_MS: i64 = 30_000;
const MAX_RATE_LIMIT_COOLDOWN_MS: i64 = 600_000;

fn contains_token_429(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 3 <= bytes.len() {
        if &bytes[i..i + 3] == b"429" {
            let left_ok = i == 0 || !bytes[i - 1].is_ascii_digit();
            let right_ok = i + 3 == bytes.len() || !bytes[i + 3].is_ascii_digit();
            if left_ok && right_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn matches_rate_limit_markers(lower: &str) -> bool {
    contains_token_429(lower)
        || lower.contains("rate_limit")
        || lower.contains("rate limit")
        || lower.contains("ratelimit")
        || lower.contains("too many requests")
        || lower.contains("resource_exhausted")
        || lower.contains("resource exhausted")
        || lower.contains("quota exceeded")
        || lower.contains("insufficient_quota")
        || lower.contains("overloaded_error")
        || lower.contains("usage limit")
        || (lower.contains("5-hour") && lower.contains("limit"))
        || (lower.contains("5 hour") && lower.contains("limit"))
}

/// Returns true when an ACP turn failed due to an upstream rate limit, HTTP 429, or quota exhaustion.
///
/// `error_str` is a structured JSON-RPC/provider error string; `final_text` is free-form streamed
/// text so it is only matched when short and free of multi-paragraph/code-block prose.
pub(crate) fn is_rate_limit_or_quota_error(error_str: Option<&str>, final_text: &str) -> bool {
    if let Some(err) = error_str {
        let lower = err.to_ascii_lowercase();
        if matches_rate_limit_markers(&lower) {
            return true;
        }
    }
    let trimmed = final_text.trim();
    if trimmed.is_empty() || trimmed.len() > 600 || trimmed.contains("```") || trimmed.contains("\n\n")
    {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    matches_rate_limit_markers(&lower)
}

/// Extracts an optional `Retry-After` / `"try again in Ns"` / `"retry after Nm"` duration hint
/// in milliseconds, clamped to `[30s, 600s]`.
pub(crate) fn extract_retry_after_ms(error_str: Option<&str>, final_text: &str) -> Option<i64> {
    let candidates = [error_str.unwrap_or(""), final_text];
    for raw in candidates {
        let lower = raw.to_ascii_lowercase();
        for prefix in [
            "retry-after:",
            "retry-after ",
            "retry after ",
            "try again in ",
            "wait ",
            "reset in ",
            "resets in ",
        ] {
            if let Some(idx) = lower.find(prefix) {
                let rest = lower[idx + prefix.len()..].trim_start();
                let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
                if digits_len == 0 {
                    continue;
                }
                let Ok(val) = rest[..digits_len].parse::<i64>() else {
                    continue;
                };
                if val <= 0 {
                    continue;
                }
                let unit = rest[digits_len..].trim_start();
                let ms = if unit.starts_with("ms") {
                    val
                } else if unit.starts_with('m') {
                    val.saturating_mul(60_000)
                } else if unit.starts_with('h') {
                    val.saturating_mul(3_600_000)
                } else {
                    val.saturating_mul(1_000)
                };
                return Some(ms.clamp(MIN_RATE_LIMIT_COOLDOWN_MS, MAX_RATE_LIMIT_COOLDOWN_MS));
            }
        }
    }
    None
}

/// Whether a turn produced real assistant text or tool calls (ignoring bare stale-session
/// or rate-limit error text streamed by the provider).
pub(crate) fn turn_made_non_error_progress(
    view_text: &str,
    tool_calls: usize,
    is_rate_limit: bool,
) -> bool {
    if tool_calls > 0 {
        return true;
    }
    let text = view_text.trim();
    if text.is_empty() {
        return false;
    }
    if is_stale_session_not_found(None, text) {
        return false;
    }
    if is_rate_limit && is_rate_limit_or_quota_error(None, text) {
        return false;
    }
    true
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct RateLimitFailoverCheck {
    pub rate_limited: bool,
    pub policy_enabled: bool,
    pub already_retried: bool,
    pub explicit_binding_pinned: bool,
    pub made_text_or_tool_progress: bool,
    pub cancelled: bool,
}

pub(crate) fn should_auto_failover_rate_limit(c: RateLimitFailoverCheck) -> bool {
    c.rate_limited
        && c.policy_enabled
        && !c.already_retried
        && !c.explicit_binding_pinned
        && !c.made_text_or_tool_progress
        && !c.cancelled
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TurnBudgetStatus {
    Ok,
    SoftWarn80(String),
    HardLimit(String),
}

fn evaluate_turn_budget(
    cfg: &args0_core::config::SessionOptimizerConfig,
    total_tokens: u64,
    tool_calls: u32,
) -> TurnBudgetStatus {
    if let Some(max_tok) = cfg.max_turn_tokens {
        if max_tok > 0 && total_tokens >= max_tok {
            return TurnBudgetStatus::HardLimit(format!(
                "Turn token ceiling reached ({total_tokens} >= {max_tok} tokens)"
            ));
        }
    }
    if let Some(max_calls) = cfg.max_turn_tool_calls {
        if max_calls > 0 && tool_calls >= max_calls {
            return TurnBudgetStatus::HardLimit(format!(
                "Turn tool-call ceiling reached ({tool_calls} >= {max_calls} calls)"
            ));
        }
    }
    if let Some(max_tok) = cfg.max_turn_tokens {
        if max_tok > 0 && total_tokens.saturating_mul(5) >= max_tok.saturating_mul(4) {
            return TurnBudgetStatus::SoftWarn80(format!(
                "[args0 system notice: turn token budget at >=80% ({total_tokens}/{max_tok} tokens); wrap up or call request_escalation]"
            ));
        }
    }
    if let Some(max_calls) = cfg.max_turn_tool_calls {
        if max_calls > 0 && tool_calls.saturating_mul(5) >= max_calls.saturating_mul(4) {
            return TurnBudgetStatus::SoftWarn80(format!(
                "[args0 system notice: turn tool-call budget at >=80% ({tool_calls}/{max_calls} calls); wrap up or call request_escalation]"
            ));
        }
    }
    TurnBudgetStatus::Ok
}

fn should_treat_as_check_retry(
    prev_turn_count: u32,
    has_failed_check: bool,
    prev_turn_stepped_down: bool,
    auto_restore_on_retry_failure: bool,
) -> bool {
    prev_turn_count >= 1
        && has_failed_check
        && !(prev_turn_stepped_down && auto_restore_on_retry_failure)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionRotationReason {
    ColdCacheTtl,
    ContextCeiling,
    LongToolCall,
}

impl SessionRotationReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::ColdCacheTtl => "cold-cache-ttl",
            Self::ContextCeiling => "context-ceiling",
            Self::LongToolCall => "long-tool-call",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionHygieneDecision {
    Reuse,
    WarnColdCache {
        idle_ms: i64,
        last_input_tokens: u64,
    },
    Rotate {
        reason: SessionRotationReason,
        estimated_prefill_avoided: u64,
    },
    BlockAutoDispatch {
        idle_ms: i64,
        last_input_tokens: u64,
    },
}

struct AcquiredSession {
    session: AcpSession,
    include_system: bool,
    raw_prior_turns: Vec<Turn>,
    already_sent_refs: HashMap<i64, String>,
    live_cache_prefix_hash: Option<String>,
    mcp_token: Option<String>,
    prev_turn_count: u32,
    rotation_reason: Option<SessionRotationReason>,
    estimated_prefill_avoided: u64,
    cold_cache_warning: Option<String>,
    prev_turn_stepped_down: bool,
    prev_input_tokens: u64,
}

fn evaluate_live_session_hygiene(
    cfg: &args0_core::config::SessionOptimizerConfig,
    provider: &str,
    last_turn_finished_at_ms: i64,
    last_input_tokens: u64,
    now_ms: i64,
    is_automated: bool,
) -> SessionHygieneDecision {
    if cfg.max_session_context_tokens > 0 && last_input_tokens >= cfg.max_session_context_tokens {
        return SessionHygieneDecision::Rotate {
            reason: SessionRotationReason::ContextCeiling,
            estimated_prefill_avoided: last_input_tokens,
        };
    }

    let idle_ms = now_ms.saturating_sub(last_turn_finished_at_ms);
    let ttl_ms = cfg.cache_ttl_ms(provider);
    if last_turn_finished_at_ms > 0
        && idle_ms > ttl_ms
        && last_input_tokens >= cfg.cold_cache_prefill_threshold_tokens
    {
        return match cfg.cold_cache_action {
            args0_core::config::ColdCacheAction::AutoRotate => SessionHygieneDecision::Rotate {
                reason: SessionRotationReason::ColdCacheTtl,
                estimated_prefill_avoided: last_input_tokens,
            },
            args0_core::config::ColdCacheAction::Warn => SessionHygieneDecision::WarnColdCache {
                idle_ms,
                last_input_tokens,
            },
            args0_core::config::ColdCacheAction::BlockAutoDispatch => {
                if is_automated {
                    SessionHygieneDecision::BlockAutoDispatch {
                        idle_ms,
                        last_input_tokens,
                    }
                } else {
                    SessionHygieneDecision::WarnColdCache {
                        idle_ms,
                        last_input_tokens,
                    }
                }
            }
        };
    }

    SessionHygieneDecision::Reuse
}

fn should_skip_saved_session_load(
    cfg: &args0_core::config::SessionOptimizerConfig,
    provider: &str,
    saved_updated_at_secs: i64,
    now_ms: i64,
) -> bool {
    cfg.disable_session_load_past_ttl
        && now_ms.saturating_sub(saved_updated_at_secs.saturating_mul(1000))
            > cfg.cache_ttl_ms(provider)
}

fn build_compact_handoff_turns(
    turns: &[Turn],
    reason: SessionRotationReason,
    prev_input_tokens: u64,
    touched_files: &[String],
) -> Vec<Turn> {
    if turns.is_empty() && touched_files.is_empty() {
        return Vec::new();
    }
    let last_user = turns
        .iter()
        .rev()
        .find(|t| t.role == "user")
        .map(|t| args0_core::optimizer::compact_head_tail(&t.content, 1_500, "handoff user"));
    let last_assistant = turns
        .iter()
        .rev()
        .find(|t| t.role != "user")
        .map(|t| args0_core::optimizer::compact_head_tail(&t.content, 2_000, "handoff assistant"));

    let mut sections = vec![format!(
        "Session rotated ({}, previous context ~{} input tokens). Continue seamlessly from this compact handoff:",
        reason.as_str(),
        prev_input_tokens
    )];
    if let Some(u) = last_user {
        sections.push(format!("Last user request:\n{u}"));
    }
    if let Some(a) = last_assistant {
        sections.push(format!("Last assistant outcome:\n{a}"));
    }
    if !touched_files.is_empty() {
        sections.push(format!("Working-set files: {}", touched_files.join(", ")));
    }
    let combined = args0_core::optimizer::compact_head_tail(
        &sections.join("\n\n"),
        4_000,
        "compact session handoff",
    );
    vec![Turn {
        role: "system".into(),
        content: combined,
    }]
}

#[allow(clippy::too_many_arguments)]
async fn acquire_or_spawn_session(
    state: &AppState,
    cfg: &ProjectConfig,
    conversation_id: &str,
    conversation_incarnation: &str,
    role: &Role,
    binding_id: &str,
    binding_config_sig: &str,
    current_prompt: &str,
    effective_mode: &SessionMode,
    spec: &args0_core::config::AcpCommandSpec,
    wt_path: &std::path::Path,
    slot_guard: Option<&mut tokio::sync::OwnedMutexGuard<Option<LiveSessionEntry>>>,
    is_automated: bool,
) -> anyhow::Result<AcquiredSession> {
    let now_ms = Utc::now().timestamp_millis();
    let mut rotation_reason: Option<SessionRotationReason> = None;
    let mut estimated_prefill_avoided: u64 = 0;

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
                if live.session.is_alive()
                    && live.conversation_incarnation == conversation_incarnation
                    && live.worktree_path == wt_path
                    && live.config_signature == binding_config_sig
                    && live.command == *spec
                    && mcp_matches
                {
                    let decision = if live.pending_long_tool_rotation {
                        SessionHygieneDecision::Rotate {
                            reason: SessionRotationReason::LongToolCall,
                            estimated_prefill_avoided: live.last_input_tokens,
                        }
                    } else {
                        evaluate_live_session_hygiene(
                            &cfg.optimizer.session,
                            role.provider.as_str(),
                            live.last_turn_finished_at_ms,
                            live.last_input_tokens,
                            now_ms,
                            is_automated,
                        )
                    };
                    match decision {
                        SessionHygieneDecision::Reuse => {
                            return Ok(AcquiredSession {
                                session: live.session,
                                include_system: false,
                                raw_prior_turns: Vec::new(),
                                already_sent_refs: live.sent_ref_hashes,
                                live_cache_prefix_hash: live.last_cache_prefix_hash,
                                mcp_token: live.mcp_session_token,
                                prev_turn_count: live.turn_count,
                                rotation_reason: None,
                                estimated_prefill_avoided: 0,
                                cold_cache_warning: None,
                                prev_turn_stepped_down: live.last_turn_stepped_down,
                                prev_input_tokens: live.last_input_tokens,
                            });
                        }
                        SessionHygieneDecision::WarnColdCache {
                            idle_ms,
                            last_input_tokens,
                        } => {
                            let warn = format!(
                                "Prompt cache likely expired (idle {}s, ~{} input tokens); continuing session",
                                idle_ms / 1000,
                                last_input_tokens
                            );
                            tracing::warn!(role = %role.name, %warn);
                            return Ok(AcquiredSession {
                                session: live.session,
                                include_system: false,
                                raw_prior_turns: Vec::new(),
                                already_sent_refs: live.sent_ref_hashes,
                                live_cache_prefix_hash: live.last_cache_prefix_hash,
                                mcp_token: live.mcp_session_token,
                                prev_turn_count: live.turn_count,
                                rotation_reason: None,
                                estimated_prefill_avoided: 0,
                                cold_cache_warning: Some(warn),
                                prev_turn_stepped_down: live.last_turn_stepped_down,
                                prev_input_tokens: live.last_input_tokens,
                            });
                        }
                        SessionHygieneDecision::BlockAutoDispatch {
                            idle_ms,
                            last_input_tokens,
                        } => {
                            **guard = Some(live);
                            anyhow::bail!(
                                "Automated dispatch paused for @{}: prompt cache expired (idle {}s, ~{} tokens would re-prefill uncached). Start fresh with `#ID` or continue manually.",
                                role.name,
                                idle_ms / 1000,
                                last_input_tokens
                            );
                        }
                        SessionHygieneDecision::Rotate {
                            reason,
                            estimated_prefill_avoided: avoided,
                        } => {
                            tracing::info!(
                                role = %role.name,
                                reason = reason.as_str(),
                                avoided_tokens = avoided,
                                "Rotating live Continue session to compact handoff"
                            );
                            rotation_reason = Some(reason);
                            estimated_prefill_avoided = avoided;
                        }
                    }
                }
                if let Some(ref tok) = live.mcp_session_token {
                    state.mcp.unregister_session(tok);
                }
                live.session.close_session().await;
                let _ = live.session.shutdown().await;
            }
        }

        let effective_isolation = role.effective_tool_isolation(&cfg.acp.tool_isolation);
        let iso = resolve_provider_isolation_for_cwd(
            &role.provider,
            spec,
            &effective_isolation,
            Some(wt_path),
        );
        tracing::info!(
            role = %role.name,
            provider = role.provider.as_str(),
            tool_isolation_mode = effective_isolation.mode.as_str(),
            extra_args = iso.extra_args.len(),
            has_session_meta = iso.session_meta.is_some(),
            "Spawning Continue ACP session"
        );
        let mut session = AcpSession::spawn_with_extra_args(spec, wt_path, &iso.extra_args).await?;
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
        let mcp_servers = [mcp_servers, iso.mcp_servers.clone()].concat();

        let wt_str = wt_path.to_string_lossy().into_owned();
        if rotation_reason.is_none() {
            if let Ok(Some(saved)) =
                state
                    .store
                    .get_agent_session(conversation_id, &role.name, binding_id)
            {
                if should_skip_saved_session_load(
                    &cfg.optimizer.session,
                    role.provider.as_str(),
                    saved.updated_at,
                    now_ms,
                ) {
                    tracing::info!(
                        role = %role.name,
                        provider = role.provider.as_str(),
                        "Skipping stale ACP session/load past provider cache TTL"
                    );
                    let saved_tokens = saved.last_input_tokens.unwrap_or(0);
                    if saved_tokens >= cfg.optimizer.session.cold_cache_prefill_threshold_tokens {
                        rotation_reason = Some(SessionRotationReason::ColdCacheTtl);
                        estimated_prefill_avoided = saved_tokens;
                    }
                } else if saved.config_signature.as_deref() != Some(binding_config_sig) {
                    tracing::info!(
                        role = %role.name,
                        provider = role.provider.as_str(),
                        "Skipping saved ACP session/load due to config or tool_isolation signature change"
                    );
                } else if !saved.acp_session_id.is_empty()
                    && saved.worktree_path == wt_str
                    && saved.provider == role.provider.as_str()
                    && session.supports_load_session()
                    && session
                        .load_session_with_mcp_and_meta(
                            &saved.acp_session_id,
                            wt_path,
                            &mcp_servers,
                            iso.session_meta.as_ref(),
                        )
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
                    let restored_refs: HashMap<i64, String> = saved
                        .sent_ref_hashes_json
                        .as_deref()
                        .and_then(|raw| serde_json::from_str(raw).ok())
                        .unwrap_or_default();
                    let _ = state.store.upsert_agent_session_for_incarnation(&SavedAgentSession {
                        conversation_id: conversation_id.to_string(),
                        role: role.name.clone(),
                        binding_id: binding_id.to_string(),
                        provider: role.provider.as_str().to_string(),
                        model: role.model.clone(),
                        acp_session_id: session
                            .session_id
                            .clone()
                            .unwrap_or(saved.acp_session_id),
                        worktree_path: wt_str,
                        updated_at: Utc::now().timestamp(),
                        last_input_tokens: saved.last_input_tokens,
                        sent_ref_hashes_json: saved.sent_ref_hashes_json,
                        config_signature: Some(binding_config_sig.to_string()),
                    }, conversation_incarnation);
                    return Ok(AcquiredSession {
                        session,
                        include_system: false,
                        raw_prior_turns: Vec::new(),
                        already_sent_refs: restored_refs,
                        live_cache_prefix_hash: None,
                        mcp_token,
                        prev_turn_count: 0,
                        rotation_reason: None,
                        estimated_prefill_avoided: 0,
                        cold_cache_warning: None,
                        prev_turn_stepped_down: false,
                        prev_input_tokens: saved.last_input_tokens.unwrap_or(0),
                    });
                }
            }
        }

        let init = match session
            .new_session_with_mcp_and_meta(wt_path, &mcp_servers, iso.session_meta.as_ref())
            .await
        {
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

        let _ = state.store.upsert_agent_session_for_incarnation(&SavedAgentSession {
            conversation_id: conversation_id.to_string(),
            role: role.name.clone(),
            binding_id: binding_id.to_string(),
            provider: role.provider.as_str().to_string(),
            model: role.model.clone(),
            acp_session_id: sid,
            worktree_path: wt_str,
            updated_at: Utc::now().timestamp(),
            last_input_tokens: None,
            sent_ref_hashes_json: None,
            config_signature: Some(binding_config_sig.to_string()),
        }, conversation_incarnation);

        let mut prior_turns = if role.role_class == RoleClass::Reviewer {
            Vec::new()
        } else {
            state.store.list_role_turns(conversation_id, &role.name, 0).unwrap_or_default()
        };
        if prior_turns.last().is_some_and(|t| t.role == "user" && t.content == current_prompt) {
            prior_turns.pop();
        }

        return Ok(AcquiredSession {
            session,
            include_system: true,
            raw_prior_turns: prior_turns,
            already_sent_refs: HashMap::new(),
            live_cache_prefix_hash: None,
            mcp_token,
            prev_turn_count: 0,
            rotation_reason,
            estimated_prefill_avoided,
            cold_cache_warning: None,
            prev_turn_stepped_down: false,
            prev_input_tokens: 0,
        });
    }

    let effective_isolation = role.effective_tool_isolation(&cfg.acp.tool_isolation);
    let iso = resolve_provider_isolation_for_cwd(
        &role.provider,
        spec,
        &effective_isolation,
        Some(wt_path),
    );
    tracing::info!(
        role = %role.name,
        provider = role.provider.as_str(),
        tool_isolation_mode = effective_isolation.mode.as_str(),
        extra_args = iso.extra_args.len(),
        has_session_meta = iso.session_meta.is_some(),
        "Spawning Fresh ACP session"
    );
    let mut session = AcpSession::spawn_with_extra_args(spec, wt_path, &iso.extra_args).await?;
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
    let mcp_servers = [mcp_servers, iso.mcp_servers.clone()].concat();

    if let Err(err) = session
        .new_session_with_mcp_and_meta(wt_path, &mcp_servers, iso.session_meta.as_ref())
        .await
    {
        if let Some(ref tok) = mcp_token {
            state.mcp.unregister_session(tok);
        }
        let _ = session.shutdown().await;
        return Err(err);
    }
    let applied = session.apply_role_config(role).await;
    maybe_update_catalog_from_session(state, role, &spec.program, &session, applied.as_ref());
    Ok(AcquiredSession {
        session,
        include_system: true,
        raw_prior_turns: Vec::new(),
        already_sent_refs: HashMap::new(),
        live_cache_prefix_hash: None,
        mcp_token,
        prev_turn_count: 0,
        rotation_reason: None,
        estimated_prefill_avoided: 0,
        cold_cache_warning: None,
        prev_turn_stepped_down: false,
        prev_input_tokens: 0,
    })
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
                started_at_ms: None,
                finished_at_ms: None,
                duration_ms: None,
                text_offset: None,
            };
            let now = now_ms();
            let (tc, needs_evidence) = {
                let mut runs = state.active_runs.lock().unwrap();
                match runs.get_mut(run_id) {
                    Some(run) => {
                        let offset = utf16_len(&run.view.text);
                        let out = upsert_tool_call(&mut run.view.tool_calls, tc, now, offset);
                        let record = out.finished_at_ms.is_some() && run.view.runner_node == "local";
                        (out, record)
                    }
                    None => (stamp_new_tool_call(tc, now), false),
                }
            };
            if needs_evidence {
                record_tool_call_write_evidence(state, run_id, &tc);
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
            input,
            output,
        } => {
            let now = now_ms();
            let (snapshot, cold_resume, needs_evidence) = {
                let mut runs = state.active_runs.lock().unwrap();
                match runs.get_mut(run_id) {
                    Some(run) => {
                        let offset = utf16_len(&run.view.text);
                        let tc = apply_tool_call_update(
                            &mut run.view.tool_calls,
                            &tool_call_id,
                            status.as_deref(),
                            title.as_deref(),
                            input.as_ref(),
                            &output,
                            now,
                            offset,
                        );
                        let ttl_ms = if tc.finished_at_ms.is_some() {
                            state
                                .config_snapshot()
                                .optimizer
                                .session
                                .cache_ttl_ms(&run.view.provider)
                        } else {
                            0
                        };
                        let recent_input = run.view.usage.as_ref().map(|u| u.input_tokens);
                        let cold = cold_resume_for(
                            &tc,
                            ttl_ms,
                            recent_input,
                            run.view.prior_input_tokens,
                        )
                        .filter(|c| {
                            !run.view.cold_resumes.iter().any(|e| {
                                !c.tool_call_id.is_empty() && e.tool_call_id == c.tool_call_id
                            })
                        });
                        if let Some(ref c) = cold {
                            run.view.cold_resumes.push(c.clone());
                        }
                        let record = tc.finished_at_ms.is_some() && run.view.runner_node == "local";
                        (Some(tc), cold, record)
                    }
                    None => (None, None, false),
                }
            };
            if needs_evidence {
                if let Some(ref tc) = snapshot {
                    record_tool_call_write_evidence(state, run_id, tc);
                }
            }
            if let Some(c) = cold_resume {
                state.broadcast_json(&serde_json::json!({
                    "type": "run_cold_resume",
                    "run_id": run_id,
                    "cold_resume": c,
                }));
            }
            let (started_at_ms, finished_at_ms, duration_ms) = snapshot
                .map(|t| (t.started_at_ms, t.finished_at_ms, t.duration_ms))
                .unwrap_or_default();
            state.broadcast_json(&serde_json::json!({
                "type": "run_tool_update",
                "run_id": run_id,
                "tool_call_id": tool_call_id,
                "status": status,
                "title": title,
                "input": input,
                "output": output,
                "started_at_ms": started_at_ms,
                "finished_at_ms": finished_at_ms,
                "duration_ms": duration_ms,
            }));
        }
        AcpEvent::Usage { usage } => {
            let now = now_ms();
            if let Some(run) = state.active_runs.lock().unwrap().get_mut(run_id) {
                run.view.usage = Some(usage.clone());
                run.view.last_usage_at_ms = Some(now);
            }
            state.broadcast_json(&serde_json::json!({
                "type": "run_usage",
                "run_id": run_id,
                "usage": usage,
                "last_usage_at_ms": now,
            }));
        }
        AcpEvent::QuotaStatusUpdate { pools } => {
            let provider = state
                .active_runs
                .lock()
                .unwrap()
                .get(run_id)
                .map(|r| r.view.provider.clone());
            if let Some(provider) = provider {
                let updated = state.update_quota_pools(&provider, pools);
                state.broadcast_json(&serde_json::json!({
                    "type": "provider_quota",
                    "quota": updated,
                }));
            }
        }
        AcpEvent::Completed { .. } | AcpEvent::RawNotification { .. } => {}
    }
}

/// Asks for approval of an args0-executed MCP tool call (e.g. `job_run`) through the same
/// permission flow as agent CLI tool calls. Auto-approving roles skip the prompt. Returns
/// false on rejection or when the turn is cancelled while the request is pending.
pub(crate) async fn request_mcp_tool_permission(
    state: &AppState,
    run_id: &str,
    conversation_id: &str,
    role_name: &str,
    auto_approve: bool,
    tool_call: Value,
    mut cancel_rx: watch::Receiver<bool>,
) -> bool {
    if auto_approve {
        return true;
    }
    let req = PermissionRequest {
        tool_call,
        options: vec![
            args0_acp::client::PermissionOption {
                option_id: "allow_once".into(),
                name: "Allow".into(),
                kind: "allow_once".into(),
            },
            args0_acp::client::PermissionOption {
                option_id: "reject_once".into(),
                name: "Reject".into(),
                kind: "reject_once".into(),
            },
        ],
    };
    let decision = tokio::select! {
        d = resolve_permission(state, run_id, conversation_id, role_name, false, req) => d,
        _ = crate::checks::wait_for_cancel(&mut cancel_rx) => PermissionDecision::Cancelled,
    };
    matches!(decision, PermissionDecision::Selected { option_id } if option_id == "allow_once")
}

async fn resolve_permission(
    state: &AppState,
    run_id: &str,
    conversation_id: &str,
    role_name: &str,
    auto_approve: bool,
    req: PermissionRequest,
) -> PermissionDecision {
    // Advisory shared-worktree lease & mutating-git guard (`#887 M1`, `#895 B3`):
    // evaluated BEFORE `auto_approve` so auto-approving roles still cannot run out-of-lease
    // file edits or concurrent mutating `git` commands via permission-gated tool calls.
    if check_lease_permission_violation(state, run_id, &req.tool_call).is_some() {
        if let Some(rej) = req
            .options
            .iter()
            .find(|o| o.kind.starts_with("reject"))
        {
            return PermissionDecision::Selected {
                option_id: rej.option_id.clone(),
            };
        }
        return PermissionDecision::Cancelled;
    }

    // args0's own tools are enforced by args0 policy, and read-only git commands cannot
    // change state; the CLI-side prompt is redundant for both. Prefer a one-time allow so
    // no persistent CLI-side rule is created.
    if !auto_approve
        && (crate::mcp::is_self_gated_args0_tool_call(&req.tool_call)
            || crate::git_readonly::is_readonly_git_tool_call(&req.tool_call))
    {
        if let Some(opt) = req
            .options
            .iter()
            .find(|o| o.kind == "allow_once")
            .or_else(|| req.options.iter().find(|o| o.kind == "allow_always"))
        {
            return PermissionDecision::Selected {
                option_id: opt.option_id.clone(),
            };
        }
    }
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

    let mut cleanup = PendingPermCleanup {
        state: state.clone(),
        request_id: request_id.clone(),
        run_id: run_id.to_string(),
        reason: None,
    };

    state.broadcast_json(&serde_json::json!({
        "type": "permission_request",
        "permission": view,
    }));

    let timeout_secs = state.config_snapshot().acp.permission_timeout_secs;
    let answer = if timeout_secs > 0 {
        match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), rx).await {
            Ok(answer) => answer,
            Err(_) => {
                cleanup.reason = Some("timeout");
                tracing::info!(run_id, role = role_name, timeout_secs, "permission prompt timed out");
                return PermissionDecision::Cancelled;
            }
        }
    } else {
        rx.await
    };
    match answer {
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
    state.record_run_qa_interaction(run_id, record.clone());
    if state
        .pending_questions
        .lock()
        .unwrap()
        .remove(&request_id)
        .is_some()
    {
        state.broadcast_json(&serde_json::json!({
            "type": "question_resolved",
            "request_id": request_id,
            "run_id": run_id,
            "qa": record,
        }));
    }

    resp
}

/// Links every message produced by a child of `parent_run_id` (its invocation or result)
/// that isn't linked to a parent message yet. Queried directly, so thread length doesn't
/// matter.
pub(crate) fn reconcile_child_links(
    state: &AppState,
    conversation_id: &str,
    parent_run_id: &str,
    parent_msg_id: i64,
) {
    let ids = match state.store.list_unlinked_child_ids(conversation_id, parent_run_id) {
        Ok(ids) => ids,
        Err(err) => {
            tracing::warn!(run = %parent_run_id, error = %err, "Failed listing unlinked child messages");
            return;
        }
    };
    for id in ids {
        if id == parent_msg_id {
            continue;
        }
        if let Ok(Some(patched)) = state.store.update_delegated_by_message(id, parent_msg_id) {
            state.broadcast_json(&serde_json::json!({
                "type": "message_updated",
                "message": patched,
            }));
        }
    }
}

/// Removes a finished run. Any mid-turn deliveries it claimed but never confirmed go back
/// to the queue now, while the thread is still busy for this run.
fn remove_active_run(state: &AppState, run_id: &str) -> Option<ActiveRunState> {
    let (removed, released) = {
        let mut runs = state.active_runs.lock().unwrap();
        let removed = runs.remove(run_id);
        let released = state.thread_queue.release_run_claims(run_id);
        (removed, released)
    };
    for r in released {
        handle_released_claim(state, r);
    }
    removed
}

/// Reviewer scratch diffs (code-review verdicts / cold-reviewer turns) are never
/// injected into downstream prompts; the structured verdict carries the findings.
fn should_inline_ref_diff(m: &Message) -> bool {
    let code_review = m
        .verdict
        .as_ref()
        .is_some_and(|v| v.effective_schema() == VerdictSchema::CodeReview);
    let cold_reviewer = m.meta.get("cold_reviewer_enforced") == Some(&Value::Bool(true));
    !code_review && !cold_reviewer
}

/// Persists commits made via MCP `git_commit` into turn meta: the full list plus the
/// latest commit's `committed_sha` / `committed_short` / `committed_branch`.
fn insert_git_commit_meta(meta: &mut HashMap<String, Value>, commits: &[Value]) {
    let Some(last) = commits.last() else {
        return;
    };
    meta.insert("git_commits".into(), Value::Array(commits.to_vec()));
    for (meta_key, commit_key) in [
        ("committed_sha", "commit_sha"),
        ("committed_short", "commit_short"),
        ("committed_branch", "branch"),
    ] {
        if let Some(v) = last.get(commit_key).filter(|v| v.is_string()) {
            meta.insert(meta_key.into(), v.clone());
        }
    }
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn is_terminal_tool_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed" | "failed" | "cancelled" | "error" | "denied"
    )
}

/// Marks a tool call finished at `now` (no-op when already finished).
fn finish_tool_call(tc: &mut ToolCallState, now: i64) {
    if tc.finished_at_ms.is_some() {
        return;
    }
    let started = *tc.started_at_ms.get_or_insert(now);
    tc.finished_at_ms = Some(now);
    tc.duration_ms = Some(now.saturating_sub(started).max(0) as u64);
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn stamp_new_tool_call(mut tc: ToolCallState, now: i64) -> ToolCallState {
    tc.started_at_ms = Some(now);
    tc.finished_at_ms = None;
    tc.duration_ms = None;
    if is_terminal_tool_status(&tc.status) {
        finish_tool_call(&mut tc, now);
    }
    tc
}

/// Inserts or replaces a tool call (keyed by id), preserving the original start time.
/// Returns the stored state.
/// `text_offset` (UTF-16 length of the run text so far) is recorded on first sight only.
fn upsert_tool_call(
    calls: &mut Vec<ToolCallState>,
    tc: ToolCallState,
    now: i64,
    text_offset: usize,
) -> ToolCallState {
    let existing = calls
        .iter_mut()
        .find(|t| !tc.tool_call_id.is_empty() && t.tool_call_id == tc.tool_call_id);
    match existing {
        Some(existing) => {
            let prev_started = existing.started_at_ms;
            let prev_finish = (existing.finished_at_ms, existing.duration_ms);
            let prev_offset = existing.text_offset;
            let prev_input = std::mem::take(&mut existing.input);
            let prev_output = std::mem::take(&mut existing.output);
            *existing = tc;
            if existing.input.is_null() {
                existing.input = prev_input;
            }
            if existing.output.is_null() {
                existing.output = prev_output;
            }
            existing.text_offset = prev_offset.or(Some(text_offset));
            existing.started_at_ms = Some(prev_started.unwrap_or(now));
            if is_terminal_tool_status(&existing.status) {
                (existing.finished_at_ms, existing.duration_ms) = prev_finish;
                finish_tool_call(existing, now);
            } else {
                existing.finished_at_ms = None;
                existing.duration_ms = None;
            }
            existing.clone()
        }
        None => {
            let mut tc = stamp_new_tool_call(tc, now);
            tc.text_offset.get_or_insert(text_offset);
            calls.push(tc.clone());
            tc
        }
    }
}

/// Applies an ACP `tool_call_update`, creating a placeholder entry when the id is unknown.
/// Returns the stored state.
fn apply_tool_call_update(
    calls: &mut Vec<ToolCallState>,
    tool_call_id: &str,
    status: Option<&str>,
    title: Option<&str>,
    input: Option<&Value>,
    output: &Value,
    now: i64,
    text_offset: usize,
) -> ToolCallState {
    let existing = calls
        .iter_mut()
        .find(|t| !tool_call_id.is_empty() && t.tool_call_id == tool_call_id);
    match existing {
        Some(existing) => {
            if let Some(s) = status {
                existing.status = s.to_string();
            }
            if let Some(t) = title {
                existing.title = t.to_string();
            }
            if let Some(inp) = input.filter(|v| !v.is_null()) {
                existing.input = inp.clone();
            }
            if !output.is_null() {
                existing.output = output.clone();
            }
            existing.started_at_ms.get_or_insert(now);
            if is_terminal_tool_status(&existing.status) {
                finish_tool_call(existing, now);
            }
            existing.clone()
        }
        None => {
            let tc = stamp_new_tool_call(
                ToolCallState {
                    tool_call_id: tool_call_id.to_string(),
                    title: title.unwrap_or("tool").to_string(),
                    kind: None,
                    status: status.unwrap_or("in_progress").to_string(),
                    input: input.cloned().unwrap_or(Value::Null),
                    output: output.clone(),
                    started_at_ms: None,
                    finished_at_ms: None,
                    duration_ms: None,
                    text_offset: Some(text_offset),
                },
                now,
            );
            calls.push(tc.clone());
            tc
        }
    }
}

/// Returns a [`ColdResume`] when a finished tool call ran longer than the provider's
/// prompt-cache lifetime. `est_prefill_tokens` falls back from the turn's most recent
/// `Usage` input tokens, to the live session's `last_input_tokens`, to 0.
fn cold_resume_for(
    tc: &ToolCallState,
    ttl_ms: i64,
    recent_input_tokens: Option<u64>,
    prior_input_tokens: u64,
) -> Option<ColdResume> {
    let duration_ms = tc.duration_ms?;
    tc.finished_at_ms?;
    if ttl_ms <= 0 || duration_ms <= ttl_ms as u64 {
        return None;
    }
    let est_prefill_tokens = recent_input_tokens
        .filter(|t| *t > 0)
        .unwrap_or(prior_input_tokens);
    Some(ColdResume {
        tool_call_id: tc.tool_call_id.clone(),
        title: tc.title.clone(),
        duration_ms,
        est_prefill_tokens,
    })
}

/// Under `long_tool_call_action = "rotate"`, a turn that had a cold mid-turn resume and
/// ended with a context above the cold-cache threshold rotates at the next turn.
fn should_rotate_after_long_tool_calls(
    cfg: &args0_core::config::SessionOptimizerConfig,
    had_cold_resume: bool,
    last_input_tokens: u64,
) -> bool {
    had_cold_resume
        && cfg.long_tool_call_action == args0_core::config::LongToolCallAction::Rotate
        && last_input_tokens >= cfg.cold_cache_prefill_threshold_tokens
}

/// Sums persisted `cold_resumes` meta into (count, estimated prefill tokens).
fn cold_resume_totals(meta: &HashMap<String, Value>) -> (u64, u64) {
    let Some(Value::Array(items)) = meta.get("cold_resumes") else {
        return (0, 0);
    };
    let tokens = items
        .iter()
        .filter_map(|c| c.get("est_prefill_tokens").and_then(Value::as_u64))
        .sum();
    (items.len() as u64, tokens)
}

/// Closes out any still-open tool calls so persisted durations are complete.
fn close_out_tool_calls(calls: &mut [ToolCallState], now: i64) {
    for tc in calls.iter_mut().filter(|t| t.finished_at_ms.is_none()) {
        finish_tool_call(tc, now);
    }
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
    conversation_incarnation: Option<&str>,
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

    let stored = match conversation_incarnation {
        Some(incarnation) => state.store.insert_message_for_incarnation(
            conversation_id, incarnation, MessageKind::Result, Some(&role.name),
            &error_text, refs, None, None, None, &meta,
        ).ok().flatten(),
        None => state.store.insert_message(
            conversation_id, MessageKind::Result, Some(&role.name),
            &error_text, refs, None, None, None, &meta,
        ).ok(),
    };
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
            && !args0_acp::worktree::is_scratch_slug(slug)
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
        |slug: &str| {
            !slug.is_empty() && slug != "workspace-repo" && !args0_acp::worktree::is_scratch_slug(slug)
        };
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

fn is_slash_plan_prompt(content: &str) -> bool {
    let trimmed = content.trim_start();
    let Some(rest) = trimmed.strip_prefix("/plan") else {
        return false;
    };
    rest.chars().next().is_none_or(char::is_whitespace)
}

pub(crate) fn classify_worktree_lease(
    role: &Role,
    effective_scope: WorktreeScope,
    content: &str,
    is_delegated: bool,
    provenance: &DelegationProvenance,
) -> crate::state::WorktreeLeaseKind {
    if !provenance.write_paths.is_empty() {
        return crate::state::WorktreeLeaseKind::ScopedWrite {
            globs: provenance.write_paths.clone(),
        };
    }
    let reviewer_shared = role.role_class == RoleClass::Reviewer
        && effective_scope == WorktreeScope::Thread
        && role.git_policy != GitPolicy::Scratch;
    let role_defaults_ro =
        role.default_lease == Some(args0_core::models::DefaultLeaseMode::ReadOnly);
    if provenance.read_only
        || reviewer_shared
        || role_defaults_ro
        || (!is_delegated && is_slash_plan_prompt(content))
    {
        return crate::state::WorktreeLeaseKind::ReadOnly;
    }
    crate::state::WorktreeLeaseKind::ExclusiveWrite {
        carved_to_children: Vec::new(),
    }
}

fn build_prompt_lease_mode(
    state: &AppState,
    wt_slug: &str,
    run_id: &str,
    scratch: bool,
) -> args0_core::packet::WorktreeLeasePromptMode {
    if scratch {
        return args0_core::packet::WorktreeLeasePromptMode::Default;
    }
    let Some(kind) = state.worktree_locks.lease_for_run(wt_slug, run_id) else {
        return args0_core::packet::WorktreeLeasePromptMode::Default;
    };
    match kind {
        crate::state::WorktreeLeaseKind::ReadOnly => {
            args0_core::packet::WorktreeLeasePromptMode::ReadOnly
        }
        crate::state::WorktreeLeaseKind::ScopedWrite { globs } => {
            let mut sibling_scopes = Vec::new();
            for (_sid, skind) in state.worktree_locks.sibling_writer_leases(wt_slug, run_id) {
                match skind {
                    crate::state::WorktreeLeaseKind::ScopedWrite { globs: sg } => {
                        for g in sg {
                            if !sibling_scopes.contains(&g) {
                                sibling_scopes.push(g);
                            }
                        }
                    }
                    crate::state::WorktreeLeaseKind::ExclusiveWrite { .. } => {
                        let label = "(all remaining paths)".to_string();
                        if !sibling_scopes.contains(&label) {
                            sibling_scopes.push(label);
                        }
                    }
                    crate::state::WorktreeLeaseKind::ReadOnly => {}
                }
            }
            args0_core::packet::WorktreeLeasePromptMode::ScopedWrite {
                write_paths: globs,
                sibling_scopes,
            }
        }
        crate::state::WorktreeLeaseKind::ExclusiveWrite { carved_to_children } => {
            if carved_to_children.is_empty() {
                args0_core::packet::WorktreeLeasePromptMode::Default
            } else {
                args0_core::packet::WorktreeLeasePromptMode::ExclusiveCarved {
                    carved_paths: carved_to_children,
                }
            }
        }
    }
}

fn path_is_owned_by_lease(
    rel_path: &str,
    lease: &crate::state::WorktreeLeaseKind,
    sibling_writers: &[(String, crate::state::WorktreeLeaseKind)],
) -> bool {
    match lease {
        crate::state::WorktreeLeaseKind::ReadOnly => false,
        crate::state::WorktreeLeaseKind::ScopedWrite { globs } => {
            args0_core::policy::path_matches_lease(rel_path, globs)
        }
        crate::state::WorktreeLeaseKind::ExclusiveWrite { carved_to_children } => {
            if !carved_to_children.is_empty()
                && args0_core::policy::path_matches_lease(rel_path, carved_to_children)
            {
                return false;
            }
            !sibling_writers.iter().any(|(_, sk)| match sk {
                crate::state::WorktreeLeaseKind::ScopedWrite { globs } => {
                    args0_core::policy::path_matches_lease(rel_path, globs)
                }
                _ => false,
            })
        }
    }
}

/// Prepares a `.scratch-*` checkout from `src_slug`: when active writers hold leases on
/// `src_slug`, materializes `canonical_tree` overlaid with **only** `requester_run_id`'s
/// authorized dirty paths so cold reviewers see the requester's changes without capturing
/// half-written files from concurrent sibling slices (`#895 Major 6`).
async fn prepare_scratch_with_requester_overlay(
    state: &AppState,
    scratch_slug: &str,
    src_slug: &str,
    requester_run_id: Option<&str>,
) -> anyhow::Result<args0_acp::worktree::WorktreeHandle> {
    if !state.worktree_locks.has_active_writers(src_slug) {
        return state
            .worktrees
            .prepare_scratch_from_worktree(scratch_slug, src_slug)
            .await;
    }
    let Ok(src_path) = state.worktrees.resolve_worktree_path(src_slug) else {
        return state
            .worktrees
            .prepare_scratch_from_worktree(scratch_slug, src_slug)
            .await;
    };

    let overlay_tree = {
        let mut canon = state.worktree_locks.finalize_lock(src_slug).await;
        let (cur_gen, cur_epoch) = state.worktree_locks.baseline_epoch_status(src_slug);
        let gen = cur_gen.max(1);
        let disk_tree = state
            .worktrees
            .snapshot_tree_with_shadow(src_slug, &src_path, gen)
            .await?;
        let any_active_writers = state.worktree_locks.has_active_writers(src_slug);
        let needs_seed = canon.canonical_tree.is_none()
            || canon.seeded_checkout_generation != cur_gen
            || canon.seeded_baseline_epoch != cur_epoch;
        let base_canon = match canon.canonical_tree.clone() {
            Some(t) if !needs_seed || any_active_writers => t,
            _ if !any_active_writers => {
                canon.canonical_tree = Some(disk_tree.clone());
                canon.seeded_checkout_generation = cur_gen;
                canon.seeded_baseline_epoch = cur_epoch;
                canon.seeded_by_active_writer = false;
                disk_tree.clone()
            }
            _ => {
                state.worktree_locks.request_resync_when_writers_drain(src_slug);
                disk_tree.clone()
            }
        };
        if let Some(req_id) = requester_run_id {
            if let Some(req_lease) = state.worktree_locks.lease_for_run(src_slug, req_id) {
                if req_lease.is_writer() && base_canon != disk_tree {
                    let siblings = state.worktree_locks.sibling_writer_leases(src_slug, req_id);
                    let changed = state
                        .worktrees
                        .changed_paths_between_trees(&src_path, &base_canon, &disk_tree)
                        .await
                        .unwrap_or_default();
                    let owned: Vec<String> = changed
                        .into_iter()
                        .map(|(_, p)| p)
                        .filter(|p| path_is_owned_by_lease(p, &req_lease, &siblings))
                        .collect();
                    if !owned.is_empty() {
                        if let Ok(adv) = state
                            .worktrees
                            .advance_canonical_tree(&src_path, &base_canon, &disk_tree, &owned)
                            .await
                        {
                            adv.new_tree
                        } else {
                            base_canon
                        }
                    } else {
                        base_canon
                    }
                } else {
                    base_canon
                }
            } else {
                base_canon
            }
        } else {
            base_canon
        }
    };

    state
        .worktrees
        .prepare_scratch_from_tree(scratch_slug, src_slug, &overlay_tree)
        .await
}

/// Flushes dirty paths owned by `parent_run_id` (optionally intersected with `transfer_globs`
/// when non-empty) into `canonical_tree` and records their `TurnDiff` on the parent's
/// `ActiveRunState.pre_transfer_diffs` (`#895 B1`).
///
/// Called before EVERY overlapping ownership transfer (`carve_for_background_child`,
/// synchronous `yield_for_child_target` on `await_result = true`, and mid-turn `git_commit`).
pub(crate) async fn flush_owned_baseline_transfer(
    state: &AppState,
    wt_slug: &str,
    parent_run_id: &str,
    transfer_globs: &[String],
) {
    let Ok(wt_path) = state.worktrees.resolve_worktree_path(wt_slug) else {
        return;
    };
    let Some(parent_lease) = state.worktree_locks.lease_for_run(wt_slug, parent_run_id) else {
        return;
    };
    if !parent_lease.is_writer() {
        return;
    }

    let cfg = state.config_snapshot();
    let mut canon = state.worktree_locks.finalize_lock(wt_slug).await;
    let (cur_gen, cur_epoch) = state.worktree_locks.baseline_epoch_status(wt_slug);
    let gen = cur_gen.max(1);
    let Ok(disk_tree) = state
        .worktrees
        .snapshot_tree_with_shadow(wt_slug, &wt_path, gen)
        .await
    else {
        return;
    };

    let siblings = state
        .worktree_locks
        .sibling_writer_leases(wt_slug, parent_run_id);
    let Some(base_canon) = canon.canonical_tree.clone() else {
        if siblings.is_empty() {
            canon.canonical_tree = Some(disk_tree);
            canon.seeded_checkout_generation = cur_gen;
            canon.seeded_baseline_epoch = cur_epoch;
            canon.seeded_by_active_writer = true;
        } else {
            state.worktree_locks.request_resync_when_writers_drain(wt_slug);
        }
        return;
    };
    if base_canon == disk_tree {
        return;
    }

    let Ok(changed) = state
        .worktrees
        .changed_paths_between_trees(&wt_path, &base_canon, &disk_tree)
        .await
    else {
        return;
    };
    let to_flush: Vec<String> = changed
        .into_iter()
        .map(|(_, p)| p)
        .filter(|p| {
            path_is_owned_by_lease(p, &parent_lease, &siblings)
                && (transfer_globs.is_empty()
                    || args0_core::policy::path_matches_lease(p, transfer_globs))
        })
        .collect();
    if to_flush.is_empty() {
        return;
    }

    let base_commit = state.worktrees.repo_status().await.ok().and_then(|s| s.head);
    if let Ok(sub_diff) = state
        .worktrees
        .diff_trees_for_paths(
            &wt_path,
            &base_canon,
            &disk_tree,
            base_commit,
            &to_flush,
            &cfg.ignore_paths,
        )
        .await
    {
        if !sub_diff.files.is_empty() {
            if let Some(run) = state.active_runs.lock().unwrap().get_mut(parent_run_id) {
                run.pre_transfer_diffs.push(sub_diff);
            }
        }
    }
    if let Ok(adv) = state
        .worktrees
        .advance_canonical_tree(&wt_path, &base_canon, &disk_tree, &to_flush)
        .await
    {
        canon.canonical_tree = Some(adv.new_tree);
    }
}

/// Async cleanup invoked via `FinalizingCleanupGuard` when a writer lease drops without
/// normal turn-end finalization (`#887 M2`, `#895 Major 2`). Folds any partial edits inside
/// the run's owned scope into `canonical_tree` before the `Finalizing` lease releases.
async fn reconcile_aborted_writer_lease(
    state: &AppState,
    wt_slug: &str,
    wt_path: &Path,
    run_id: &str,
) -> anyhow::Result<()> {
    let Some(my_lease) = state.worktree_locks.lease_for_run(wt_slug, run_id) else {
        return Ok(());
    };
    if !my_lease.is_writer() {
        return Ok(());
    }
    let mut canon = state.worktree_locks.finalize_lock(wt_slug).await;
    let (cur_gen, cur_epoch) = state.worktree_locks.baseline_epoch_status(wt_slug);
    let gen = cur_gen.max(1);
    let disk_tree = state
        .worktrees
        .snapshot_tree_with_shadow(wt_slug, wt_path, gen)
        .await?;
    let siblings = state.worktree_locks.sibling_writer_leases(wt_slug, run_id);
    let Some(base_canon) = canon.canonical_tree.clone() else {
        if siblings.is_empty() {
            canon.canonical_tree = Some(disk_tree);
            canon.seeded_checkout_generation = cur_gen;
            canon.seeded_baseline_epoch = cur_epoch;
            canon.seeded_by_active_writer = true;
        } else {
            state.worktree_locks.request_resync_when_writers_drain(wt_slug);
        }
        return Ok(());
    };
    if base_canon == disk_tree {
        return Ok(());
    }
    let changed = state
        .worktrees
        .changed_paths_between_trees(wt_path, &base_canon, &disk_tree)
        .await?;
    let to_accept: Vec<String> = changed
        .into_iter()
        .map(|(_, p)| p)
        .filter(|p| {
            let owned = path_is_owned_by_lease(p, &my_lease, &siblings);
            let sib_owned = siblings
                .iter()
                .any(|(_, sl)| path_is_owned_by_lease(p, sl, &[]));
            owned || !sib_owned
        })
        .collect();
    if !to_accept.is_empty() {
        let adv = state
            .worktrees
            .advance_canonical_tree(wt_path, &base_canon, &disk_tree, &to_accept)
            .await?;
        canon.canonical_tree = Some(adv.new_tree);
    }
    Ok(())
}

fn merge_turn_diffs(
    pre: Vec<TurnDiff>,
    post: Option<TurnDiff>,
    wt_path: &Path,
    base_commit: Option<String>,
) -> Option<TurnDiff> {
    let mut all = pre;
    if let Some(p) = post {
        if !p.files.is_empty() || !p.unified_diff.is_empty() {
            all.push(p);
        }
    }
    all.retain(|d| !d.files.is_empty() || !d.unified_diff.is_empty());
    if all.is_empty() {
        return None;
    }
    if all.len() == 1 {
        return all.into_iter().next();
    }
    let mut unified = String::new();
    let mut by_path: BTreeMap<String, args0_acp::worktree::DiffFileStat> = BTreeMap::new();
    for d in all {
        if !d.unified_diff.is_empty() {
            if !unified.is_empty() && !unified.ends_with('\n') {
                unified.push('\n');
            }
            unified.push_str(&d.unified_diff);
        }
        for f in d.files {
            let entry = by_path.entry(f.path.clone()).or_insert(args0_acp::worktree::DiffFileStat {
                path: f.path,
                additions: 0,
                deletions: 0,
                binary: f.binary,
            });
            entry.additions = entry.additions.saturating_add(f.additions);
            entry.deletions = entry.deletions.saturating_add(f.deletions);
            entry.binary |= f.binary;
        }
    }
    let files: Vec<args0_acp::worktree::DiffFileStat> = by_path.into_values().collect();
    let total_additions = files.iter().map(|f| f.additions).sum();
    let total_deletions = files.iter().map(|f| f.deletions).sum();
    Some(TurnDiff {
        unified_diff: unified,
        files,
        total_additions,
        total_deletions,
        worktree_path: wt_path.to_path_buf(),
        base_commit,
    })
}

/// Universal turn-end reconciliation through `canonical_tree` (`#887 B1`, `#895 B1/B3/B4`):
/// - Every lease (`ReadOnly`, `ScopedWrite`, `ExclusiveWrite`) finishes here under `finalize_lock`;
/// - Computes pure unblended `turn_diff` over owned paths + any `pre_transfer_diffs`;
/// - Folds unowned outside/human IDE edits into `canonical_tree` (never clobbered);
/// - Flags out-of-lease tool-evidenced writes + backs up bytes to `BlobStore`;
/// - Runs attributed + SHA-256-revalidated `restore_attributed_paths` on `light` escalation.
#[allow(clippy::too_many_arguments)]
async fn reconcile_turn_tree(
    state: &AppState,
    cfg: &ProjectConfig,
    wt_slug: &str,
    wt_path: &Path,
    base_commit: Option<String>,
    run_id: &str,
    fallback_before_tree: Option<&str>,
    wants_light_rollback: bool,
    mut finished_state: Option<&mut ActiveRunState>,
) -> (Option<TurnDiff>, Option<String>, bool) {
    let pre_diffs = finished_state
        .as_deref_mut()
        .map(|fs| std::mem::take(&mut fs.pre_transfer_diffs))
        .unwrap_or_default();
    let evidenced = finished_state
        .as_deref()
        .map(|fs| fs.evidenced_write_paths.clone())
        .unwrap_or_default();
    let turn_start_disk_tree = finished_state
        .as_deref()
        .and_then(|fs| fs.turn_start_disk_tree.clone());

    let my_lease = state
        .worktree_locks
        .lease_for_run(wt_slug, run_id)
        .unwrap_or(crate::state::WorktreeLeaseKind::ExclusiveWrite {
            carved_to_children: Vec::new(),
        });
    let siblings = state.worktree_locks.sibling_writer_leases(wt_slug, run_id);

    let mut canon = state.worktree_locks.finalize_lock(wt_slug).await;
    let (cur_gen, cur_epoch) = state.worktree_locks.baseline_epoch_status(wt_slug);
    let gen = cur_gen.max(1);
    let disk_tree = match state
        .worktrees
        .snapshot_tree_with_shadow(wt_slug, wt_path, gen)
        .await
    {
        Ok(t) => t,
        Err(err) => {
            tracing::warn!(worktree = %wt_slug, error = %err, "Failed snapshotting post-turn worktree");
            return (
                merge_turn_diffs(pre_diffs, None, wt_path, base_commit),
                canon.canonical_tree.clone(),
                false,
            );
        }
    };

    let base_canon = match canon.canonical_tree.clone() {
        Some(t) => t,
        None => match fallback_before_tree {
            Some(fb) => {
                if siblings.is_empty() {
                    canon.canonical_tree = Some(fb.to_string());
                    canon.seeded_checkout_generation = cur_gen;
                    canon.seeded_baseline_epoch = cur_epoch;
                    canon.seeded_by_active_writer = my_lease.is_writer();
                } else {
                    state.worktree_locks.request_resync_when_writers_drain(wt_slug);
                }
                fb.to_string()
            }
            None => {
                if siblings.is_empty() {
                    canon.canonical_tree = Some(disk_tree.clone());
                    canon.seeded_checkout_generation = cur_gen;
                    canon.seeded_baseline_epoch = cur_epoch;
                    canon.seeded_by_active_writer = my_lease.is_writer();
                } else {
                    state.worktree_locks.request_resync_when_writers_drain(wt_slug);
                }
                return (
                    merge_turn_diffs(pre_diffs, None, wt_path, base_commit),
                    Some(disk_tree),
                    false,
                );
            }
        },
    };

    if base_canon == disk_tree {
        return (
            merge_turn_diffs(pre_diffs, None, wt_path, base_commit),
            Some(base_canon),
            false,
        );
    }

    let changed = state
        .worktrees
        .changed_paths_between_trees(wt_path, &base_canon, &disk_tree)
        .await
        .unwrap_or_default();

    let mut owned_changed = Vec::new();
    let mut sibling_owned_changed = Vec::new();
    let mut unowned_changed = Vec::new();

    for (_kind, path) in changed {
        if args0_core::policy::classify_path(&path, &[], &cfg.ignore_paths)
            == args0_core::policy::PathPolicyStatus::Ignored
        {
            continue;
        }
        if path_is_owned_by_lease(&path, &my_lease, &siblings) {
            owned_changed.push(path);
        } else if siblings
            .iter()
            .any(|(_, sl)| path_is_owned_by_lease(&path, sl, &[]))
        {
            sibling_owned_changed.push(path);
        } else {
            unowned_changed.push(path);
        }
    }

    let mut violations: Vec<String> = Vec::new();
    let is_restricted_lease = matches!(
        my_lease,
        crate::state::WorktreeLeaseKind::ReadOnly
            | crate::state::WorktreeLeaseKind::ScopedWrite { .. }
    );
    for p in sibling_owned_changed.iter().chain(unowned_changed.iter()) {
        if evidenced.contains_key(p) {
            if let Ok(bytes) = std::fs::read(wt_path.join(p)) {
                let _ = state.blobs.put(&bytes);
            }
            if !violations.contains(p) {
                violations.push(p.clone());
            }
        }
    }
    if is_restricted_lease {
        let active_non_paused_siblings = state
            .worktree_locks
            .active_non_paused_sibling_writer_leases(wt_slug, run_id);
        let dirty_outside_my_lease: std::collections::HashSet<&str> = sibling_owned_changed
            .iter()
            .chain(unowned_changed.iter())
            .map(String::as_str)
            .collect();
        let window_paths: Vec<String> = match turn_start_disk_tree {
            Some(ref start_disk) if start_disk != &disk_tree => state
                .worktrees
                .changed_paths_between_trees(wt_path, start_disk, &disk_tree)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|(_, p)| p)
                .filter(|p| dirty_outside_my_lease.contains(p.as_str()))
                .collect(),
            Some(_) => Vec::new(),
            None => unowned_changed.clone(),
        };
        for p in window_paths {
            if args0_core::policy::classify_path(&p, &[], &cfg.ignore_paths)
                == args0_core::policy::PathPolicyStatus::Ignored
            {
                continue;
            }
            if path_is_owned_by_lease(&p, &my_lease, &siblings) || evidenced.contains_key(&p) {
                continue;
            }
            let active_sibling_owns = active_non_paused_siblings
                .iter()
                .any(|(_, sl)| path_is_owned_by_lease(&p, sl, &[]));
            if !active_sibling_owns {
                if let Ok(bytes) = std::fs::read(wt_path.join(&p)) {
                    let _ = state.blobs.put(&bytes);
                }
                let tag = format!("unattributed:{p}");
                if !violations.contains(&tag) {
                    violations.push(tag);
                }
            }
        }
    }

    let post_diff = if !owned_changed.is_empty() {
        state
            .worktrees
            .diff_trees_for_paths(
                wt_path,
                &base_canon,
                &disk_tree,
                base_commit.clone(),
                &owned_changed,
                &cfg.ignore_paths,
            )
            .await
            .ok()
    } else {
        None
    };

    let mut rolled_back = false;
    if wants_light_rollback && !owned_changed.is_empty() && my_lease.is_writer() {
        // Strict positive tool-call attribution (`#895 B3/B4`): only restore paths evidenced
        // in this run's mutating tool calls whose current disk SHA-256 still matches the run's
        // post-edit state, backing up current bytes to `BlobStore` first so human IDE edits
        // inside the lease can never be silently erased.
        let candidates: Vec<String> = owned_changed
            .iter()
            .filter(|p| evidenced.contains_key(*p))
            .cloned()
            .collect();
        if !candidates.is_empty() {
            match state
                .worktrees
                .restore_attributed_paths(wt_path, &base_canon, &candidates, &evidenced, |_, b| {
                    state.blobs.put(b).ok()
                })
                .await
            {
                Ok(rb) => {
                    rolled_back = !rb.restored_paths.is_empty();
                    let mut fold_paths = unowned_changed;
                    for kept in &owned_changed {
                        if !rb.restored_paths.contains(kept) {
                            fold_paths.push(kept.clone());
                        }
                    }
                    if !fold_paths.is_empty() {
                        if let Ok(after_rb_tree) = state
                            .worktrees
                            .snapshot_tree_with_shadow(wt_slug, wt_path, gen)
                            .await
                        {
                            if let Ok(adv) = state
                                .worktrees
                                .advance_canonical_tree(wt_path, &base_canon, &after_rb_tree, &fold_paths)
                                .await
                            {
                                canon.canonical_tree = Some(adv.new_tree);
                            }
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(worktree = %wt_slug, error = %err, "Failed attributed light rollback");
                }
            }
        }
    } else {
        let mut to_advance = owned_changed;
        to_advance.extend(unowned_changed);
        if !to_advance.is_empty() {
            match state
                .worktrees
                .advance_canonical_tree(wt_path, &base_canon, &disk_tree, &to_advance)
                .await
            {
                Ok(adv) => {
                    for df in adv.df_conflicts {
                        let tag = format!("df_conflict:{df}");
                        if !violations.contains(&tag) {
                            violations.push(tag);
                        }
                    }
                    canon.canonical_tree = Some(adv.new_tree);
                }
                Err(err) => {
                    tracing::warn!(worktree = %wt_slug, error = %err, "Failed advancing canonical_tree");
                }
            }
        }
    }

    if let Some(fs) = finished_state {
        for v in violations {
            if !fs.lease_violations.contains(&v) {
                fs.lease_violations.push(v);
            }
        }
    }

    let evidence_tree = canon.canonical_tree.clone();
    let merged_diff = merge_turn_diffs(pre_diffs, post_diff, wt_path, base_commit);
    (merged_diff, evidence_tree, rolled_back)
}

#[derive(Default)]
struct ToolMutationInfo {
    is_file_mutation: bool,
    invokes_git: bool,
    candidate_paths: Vec<String>,
}

fn extract_raw_input_obj(tc: &Value) -> Option<&serde_json::Map<String, Value>> {
    tc.get("rawInput")
        .and_then(Value::as_object)
        .or_else(|| tc.get("input").and_then(Value::as_object))
        .or_else(|| tc.get("arguments").and_then(Value::as_object))
}

#[test]
fn mixed_patch_headers_include_unprefixed_targets() {
    let info = inspect_tool_call_mutation(&serde_json::json!({
        "rawInput": {"patch": "--- a/src/ok\n+++ b/src/ok\n--- /dev/null\n+++ outside\tdate\n"}
    }));
    assert_eq!(info.candidate_paths, ["src/ok", "src/ok", "outside"]);
}

fn inspect_tool_call_mutation(tc: &Value) -> ToolMutationInfo {
    let mut info = ToolMutationInfo::default();
    let title = tc
        .get("title")
        .or_else(|| tc.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let kind = tc
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();

    let is_known_edit_kind = matches!(kind.as_str(), "edit" | "write" | "delete" | "move");
    let is_known_edit_title = [
        "edit_file",
        "write_file",
        "delete_file",
        "multiedit",
        "notebookedit",
        "apply_patch",
        "str_replace",
        "create_file",
    ]
    .iter()
    .any(|k| title.contains(k))
        || matches!(title.as_str(), "edit" | "write");

    info.is_file_mutation = is_known_edit_kind || is_known_edit_title;

    if let Some(arr) = tc.get("locations").and_then(Value::as_array) {
        for loc in arr {
            if let Some(p) = loc
                .get("path")
                .and_then(Value::as_str)
                .or_else(|| loc.as_str())
            {
                let trimmed = p.trim();
                if !trimmed.is_empty() {
                    info.candidate_paths.push(trimmed.to_string());
                }
            }
        }
    }

    if let Some(map) = extract_raw_input_obj(tc) {
        for key in [
            "path",
            "Path",
            "file_path",
            "filePath",
            "TargetFile",
            "target_file",
            "notebook_path",
            "destination",
        ] {
            if let Some(p) = map.get(key).and_then(Value::as_str) {
                let trimmed = p.trim();
                if !trimmed.is_empty() {
                    info.candidate_paths.push(trimmed.to_string());
                }
            }
        }
        for array_key in ["paths", "files", "edits", "Edits", "changes"] {
            if let Some(arr) = map.get(array_key).and_then(Value::as_array) {
                for item in arr {
                    if let Some(p) = item.as_str() {
                        let trimmed = p.trim();
                        if !trimmed.is_empty() {
                            info.candidate_paths.push(trimmed.to_string());
                        }
                    } else if let Some(obj) = item.as_object() {
                        for key in [
                            "path",
                            "Path",
                            "file_path",
                            "filePath",
                            "TargetFile",
                            "target_file",
                        ] {
                            if let Some(p) = obj.get(key).and_then(Value::as_str) {
                                let trimmed = p.trim();
                                if !trimmed.is_empty() {
                                    info.candidate_paths.push(trimmed.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        for patch_key in ["patch", "diff", "Patch"] {
            if let Some(patch_str) = map.get(patch_key).and_then(Value::as_str) {
                info.is_file_mutation = true;
                for line in patch_str.lines() {
                    for prefix in [
                        "*** Update File: ",
                        "*** Add File: ",
                        "*** Delete File: ",
                        "*** Move to: ",
                    ] {
                        if let Some(rest) = line.strip_prefix(prefix) {
                            let trimmed = rest.trim();
                            if !trimmed.is_empty() {
                                info.candidate_paths.push(trimmed.to_string());
                            }
                        }
                    }
                    for (unified_prefix, side) in [("+++ ", "b/"), ("--- ", "a/")] {
                        if let Some(rest) = line.strip_prefix(unified_prefix) {
                            let path = rest.split('\t').next().unwrap_or(rest).trim();
                            let trimmed = path.strip_prefix(side).unwrap_or(path);
                            if !trimmed.is_empty() && trimmed != "/dev/null" {
                                info.candidate_paths.push(trimmed.to_string());
                            }
                        }
                    }
                }
            }
        }
        for cmd_key in ["command", "CommandLine", "commandLine", "cmd", "Command"] {
            if let Some(val) = map.get(cmd_key) {
                let cmd_text = match val {
                    Value::String(s) => Some(s.clone()),
                    Value::Array(arr) => Some(
                        arr.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" "),
                    ),
                    _ => None,
                };
                if let Some(text) = cmd_text {
                    let tokens_have_git = text
                        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '('))
                        .any(|tok| tok == "git" || tok.ends_with("/git") || tok.ends_with("\\git.exe"));
                    if tokens_have_git {
                        info.invokes_git = true;
                    }
                }
            }
        }
    }

    info
}

fn record_tool_call_write_evidence(state: &AppState, run_id: &str, tc: &ToolCallState) {
    let synthetic = serde_json::json!({
        "title": tc.title,
        "kind": tc.kind,
        "rawInput": tc.input,
    });
    let info = inspect_tool_call_mutation(&synthetic);
    if !info.is_file_mutation {
        return;
    }
    let wt_slug = {
        let runs = state.active_runs.lock().unwrap();
        let Some(run) = runs.get(run_id) else {
            return;
        };
        if run.view.runner_node != "local" {
            return;
        }
        run.view.worktree.clone()
    };
    let Ok(wt_path) = state.worktrees.resolve_worktree_path(&wt_slug) else {
        return;
    };

    // Resolve containment and hash files WITHOUT holding the global `active_runs` std Mutex (`#906`).
    let lease = state.worktree_locks.lease_for_run(&wt_slug, run_id);
    let siblings = state.worktree_locks.sibling_writer_leases(&wt_slug, run_id);
    let mut digests: Vec<(String, Option<String>)> = Vec::new();
    let mut violations: Vec<String> = Vec::new();

    if info.candidate_paths.is_empty() {
        if matches!(
            lease,
            Some(
                crate::state::WorktreeLeaseKind::ReadOnly
                    | crate::state::WorktreeLeaseKind::ScopedWrite { .. }
            )
        ) {
            violations.push(format!("unparsed_mutation:{}", tc.title));
        }
    } else {
        for raw in info.candidate_paths {
            match args0_core::policy::resolve_contained_rel_path(&wt_path, Path::new(&raw)) {
                Ok(rel) => {
                    let digest =
                        args0_acp::worktree::WorktreeManager::sha256_worktree_file(&wt_path, &rel);
                    if let Some(ref l) = lease {
                        if !path_is_owned_by_lease(&rel, l, &siblings) {
                            violations.push(rel.clone());
                        }
                    }
                    digests.push((rel, digest));
                }
                Err(_) => {
                    if matches!(
                        lease,
                        Some(
                            crate::state::WorktreeLeaseKind::ReadOnly
                                | crate::state::WorktreeLeaseKind::ScopedWrite { .. }
                        )
                    ) {
                        violations.push(format!("unsafe_path:{raw}"));
                    }
                }
            }
        }
    }

    if digests.is_empty() && violations.is_empty() {
        return;
    }
    let mut runs = state.active_runs.lock().unwrap();
    if let Some(run) = runs.get_mut(run_id) {
        for (rel, digest) in digests {
            run.evidenced_write_paths.insert(rel, digest);
        }
        for v in violations {
            if !run.lease_violations.contains(&v) {
                run.lease_violations.push(v);
            }
        }
    }
}

fn check_lease_permission_violation(
    state: &AppState,
    run_id: &str,
    tool_call: &Value,
) -> Option<String> {
    if crate::mcp::is_self_gated_args0_tool_call(tool_call) {
        return None;
    }
    let (wt_slug, is_local) = {
        let runs = state.active_runs.lock().unwrap();
        let r = runs.get(run_id)?;
        (r.view.worktree.clone(), r.view.runner_node == "local")
    };
    if !is_local {
        return None;
    }
    let lease = state.worktree_locks.lease_for_run(&wt_slug, run_id)?;
    let info = inspect_tool_call_mutation(tool_call);

    if info.invokes_git && !crate::git_readonly::is_readonly_git_tool_call(tool_call) {
        let sibling_writers = state
            .worktree_locks
            .active_non_paused_writers_other_than(&wt_slug, Some(run_id));
        if matches!(lease, crate::state::WorktreeLeaseKind::ReadOnly) || sibling_writers > 0 {
            return Some("mutating git command blocked under shared worktree lease".into());
        }
    }

    if !info.is_file_mutation {
        return None;
    }
    if matches!(lease, crate::state::WorktreeLeaseKind::ReadOnly) {
        return Some("file mutation blocked under read-only worktree lease".into());
    }
    if matches!(lease, crate::state::WorktreeLeaseKind::ScopedWrite { .. })
        && info.candidate_paths.is_empty()
    {
        return Some(
            "file mutation with unparseable target path blocked under scoped write lease".into(),
        );
    }

    let Ok(wt_path) = state.worktrees.resolve_worktree_path(&wt_slug) else {
        return None;
    };
    let siblings = state.worktree_locks.sibling_writer_leases(&wt_slug, run_id);
    for raw in &info.candidate_paths {
        match args0_core::policy::resolve_contained_rel_path(&wt_path, Path::new(raw)) {
            Ok(rel) => {
                if !path_is_owned_by_lease(&rel, &lease, &siblings) {
                    return Some(format!(
                        "file `{rel}` is outside this run's worktree write lease"
                    ));
                }
            }
            Err(err) => {
                return Some(format!("unsafe target path `{raw}`: {err}"));
            }
        }
    }
    None
}

#[cfg(test)]
mod tool_timing_tests {
    use super::*;

    fn tc(id: &str, status: &str) -> ToolCallState {
        ToolCallState {
            tool_call_id: id.into(),
            title: "Read".into(),
            kind: Some("read".into()),
            status: status.into(),
            input: Value::Null,
            output: Value::Null,
            started_at_ms: None,
            finished_at_ms: None,
            duration_ms: None,
            text_offset: None,
        }
    }

    #[test]
    fn tool_calls_keep_first_seen_text_offset() {
        let mut calls = Vec::new();
        let first = upsert_tool_call(&mut calls, tc("a", "pending"), 1, 7);
        assert_eq!(first.text_offset, Some(7));
        let again = upsert_tool_call(&mut calls, tc("a", "completed"), 2, 42);
        assert_eq!(again.text_offset, Some(7));
        let ph = apply_tool_call_update(&mut calls, "b", None, None, None, &Value::Null, 3, 9);
        assert_eq!(ph.text_offset, Some(9));
        let upd = apply_tool_call_update(&mut calls, "b", Some("completed"), None, None, &Value::Null, 4, 99);
        assert_eq!(upd.text_offset, Some(9));
        assert_eq!(utf16_len("a😀é"), 4);
    }

    #[test]
    fn terminal_status_matching_is_case_insensitive() {
        for s in ["completed", "FAILED", " Cancelled ", "error", "denied"] {
            assert!(is_terminal_tool_status(s), "{s}");
        }
        for s in ["pending", "in_progress", ""] {
            assert!(!is_terminal_tool_status(s), "{s}");
        }
    }

    #[test]
    fn tool_call_resend_preserves_started_at() {
        let mut calls = Vec::new();
        let first = upsert_tool_call(&mut calls, tc("a", "pending"), 1_000, 0);
        assert_eq!(first.started_at_ms, Some(1_000));
        assert_eq!(first.finished_at_ms, None);

        let again = upsert_tool_call(&mut calls, tc("a", "in_progress"), 1_500, 0);
        assert_eq!(calls.len(), 1);
        assert_eq!(again.started_at_ms, Some(1_000));
        assert_eq!(again.duration_ms, None);

        let done = upsert_tool_call(&mut calls, tc("a", "completed"), 2_250, 0);
        assert_eq!(done.started_at_ms, Some(1_000));
        assert_eq!(done.finished_at_ms, Some(2_250));
        assert_eq!(done.duration_ms, Some(1_250));

        // A later duplicate terminal event does not move the finish time.
        let dup = upsert_tool_call(&mut calls, tc("a", "completed"), 9_000, 0);
        assert_eq!(dup.finished_at_ms, Some(2_250));
        assert_eq!(dup.duration_ms, Some(1_250));

        let instant = upsert_tool_call(&mut calls, tc("b", "completed"), 3_000, 0);
        assert_eq!(instant.started_at_ms, Some(3_000));
        assert_eq!(instant.duration_ms, Some(0));
    }

    #[test]
    fn tool_call_update_computes_duration_on_terminal_transition() {
        let mut calls = Vec::new();
        upsert_tool_call(&mut calls, tc("a", "pending"), 10_000, 0);

        let status = Some("in_progress");
        let mid = apply_tool_call_update(&mut calls, "a", status, None, None, &Value::Null, 10_400, 0);
        assert_eq!(mid.started_at_ms, Some(10_000));
        assert_eq!(mid.finished_at_ms, None);

        let out = serde_json::json!("ok");
        let done = apply_tool_call_update(
            &mut calls,
            "a",
            Some("Completed"),
            Some("Read file"),
            None,
            &out,
            13_200,
            0,
        );
        assert_eq!(done.finished_at_ms, Some(13_200));
        assert_eq!(done.duration_ms, Some(3_200));
        assert_eq!(done.title, "Read file");
        assert_eq!(done.output, out);

        // Unknown id: placeholder entry gets a start time.
        let ph = apply_tool_call_update(&mut calls, "z", None, None, None, &Value::Null, 20_000, 0);
        assert_eq!(ph.started_at_ms, Some(20_000));
        assert_eq!(ph.status, "in_progress");
        assert_eq!(calls.len(), 2);

        // Legacy entry without a start time gets one on update.
        let mut legacy = vec![tc("old", "in_progress")];
        let s = apply_tool_call_update(&mut legacy, "old", None, None, None, &Value::Null, 5, 0);
        assert_eq!(s.started_at_ms, Some(5));
    }

    #[test]
    fn tool_call_update_and_resend_preserve_and_populate_input() {
        let mut calls = Vec::new();
        let steps_input = serde_json::json!({
            "steps": [{"title": "Inspect", "status": "in_progress"}]
        });
        let updated_steps = serde_json::json!({
            "steps": [{"title": "Inspect", "status": "done"}]
        });
        // Empty initial tool_call gets late rawInput on tool_call_update.
        upsert_tool_call(&mut calls, tc("s1", "pending"), 1_000, 0);
        let upd = apply_tool_call_update(
            &mut calls,
            "s1",
            Some("completed"),
            Some("update_steps"),
            Some(&steps_input),
            &serde_json::json!({"ok": true}),
            1_200,
            0,
        );
        assert_eq!(upd.input, steps_input);

        // A null input on a subsequent update does not wipe existing input.
        let keep = apply_tool_call_update(
            &mut calls,
            "s1",
            Some("completed"),
            None,
            Some(&Value::Null),
            &Value::Null,
            1_300,
            0,
        );
        assert_eq!(keep.input, steps_input);

        // Resending tool_call with null input/output preserves prior input/output.
        let resent = upsert_tool_call(&mut calls, tc("s1", "completed"), 1_400, 0);
        assert_eq!(resent.input, steps_input);
        assert_eq!(resent.output, serde_json::json!({"ok": true}));

        // Resending with non-null input replaces it; unknown placeholder update accepts input.
        let mut with_input = tc("s1", "completed");
        with_input.input = updated_steps.clone();
        let replaced = upsert_tool_call(&mut calls, with_input, 1_500, 0);
        assert_eq!(replaced.input, updated_steps);

        let ph = apply_tool_call_update(
            &mut calls,
            "s2",
            Some("completed"),
            Some("update_steps"),
            Some(&steps_input),
            &Value::Null,
            1_600,
            5,
        );
        assert_eq!(ph.input, steps_input);
    }

    #[test]
    fn cold_resume_requires_duration_beyond_cache_ttl() {
        let ttl = 300_000;
        let mut calls = Vec::new();
        upsert_tool_call(&mut calls, tc("short", "in_progress"), 0, 0);
        let short = apply_tool_call_update(&mut calls, "short", Some("completed"), None, None, &Value::Null, 299_000, 0);
        assert!(cold_resume_for(&short, ttl, Some(50_000), 0).is_none());

        upsert_tool_call(&mut calls, tc("exact", "in_progress"), 0, 0);
        let exact = apply_tool_call_update(&mut calls, "exact", Some("completed"), None, None, &Value::Null, 300_000, 0);
        assert!(cold_resume_for(&exact, ttl, Some(50_000), 0).is_none());

        upsert_tool_call(&mut calls, tc("long", "in_progress"), 0, 0);
        let long = apply_tool_call_update(&mut calls, "long", Some("completed"), None, None, &Value::Null, 300_001, 0);
        let c = cold_resume_for(&long, ttl, Some(50_000), 0).expect("cold");
        assert_eq!(c.tool_call_id, "long");
        assert_eq!(c.duration_ms, 300_001);
        assert_eq!(c.est_prefill_tokens, 50_000);

        // Still running: never cold yet.
        upsert_tool_call(&mut calls, tc("open", "in_progress"), 0, 0);
        assert!(cold_resume_for(&calls[3], ttl, Some(1), 0).is_none());
    }

    #[test]
    fn cold_resume_prefill_estimate_fallback_order() {
        let ttl = 1_000;
        let mut calls = Vec::new();
        upsert_tool_call(&mut calls, tc("a", "in_progress"), 0, 0);
        let done = apply_tool_call_update(&mut calls, "a", Some("completed"), None, None, &Value::Null, 5_000, 0);
        // Most recent usage wins over the live session value.
        assert_eq!(cold_resume_for(&done, ttl, Some(42_000), 90_000).unwrap().est_prefill_tokens, 42_000);
        // No usage this turn: live session's last_input_tokens.
        assert_eq!(cold_resume_for(&done, ttl, None, 90_000).unwrap().est_prefill_tokens, 90_000);
        // Zero usage input counts as unknown.
        assert_eq!(cold_resume_for(&done, ttl, Some(0), 90_000).unwrap().est_prefill_tokens, 90_000);
        // Nothing known.
        assert_eq!(cold_resume_for(&done, ttl, None, 0).unwrap().est_prefill_tokens, 0);
    }

    #[test]
    fn finalization_closes_out_open_tool_calls() {
        let mut calls = Vec::new();
        upsert_tool_call(&mut calls, tc("open", "in_progress"), 1_000, 0);
        upsert_tool_call(&mut calls, tc("done", "pending"), 1_000, 0);
        apply_tool_call_update(&mut calls, "done", Some("completed"), None, None, &Value::Null, 1_200, 0);

        close_out_tool_calls(&mut calls, 4_000);
        assert_eq!(calls[0].finished_at_ms, Some(4_000));
        assert_eq!(calls[0].duration_ms, Some(3_000));
        assert_eq!(calls[1].finished_at_ms, Some(1_200));
        assert_eq!(calls[1].duration_ms, Some(200));

        // Persisted messages from before this change still deserialize.
        let legacy: ToolCallState = serde_json::from_value(serde_json::json!({
            "tool_call_id": "x", "title": "t", "kind": null, "status": "completed",
            "input": null, "output": null
        }))
        .unwrap();
        assert_eq!(legacy.started_at_ms, None);
        assert_eq!(legacy.duration_ms, None);
    }

    #[test]
    fn git_commit_meta_records_all_commits_and_latest_sha() {
        let mut meta = HashMap::new();
        insert_git_commit_meta(&mut meta, &[]);
        assert!(meta.is_empty());

        let c1 = serde_json::json!({"branch": "args0/t", "commit_sha": "aaa", "commit_short": "a"});
        let c2 = serde_json::json!({"branch": "args0/t", "commit_sha": "bbb", "commit_short": "b"});
        insert_git_commit_meta(&mut meta, &[c1.clone(), c2.clone()]);
        assert_eq!(meta["git_commits"], serde_json::json!([c1, c2]));
        assert_eq!(meta["committed_sha"], "bbb");
        assert_eq!(meta["committed_short"], "b");
        assert_eq!(meta["committed_branch"], "args0/t");
    }

    #[test]
    fn reviewer_scratch_diffs_are_not_inlined() {
        use args0_core::models::{Verdict, VerdictKind};
        let mut m: Message = serde_json::from_value(serde_json::json!({
            "id": 1, "conversation_id": "c", "kind": "result", "role": "Coder",
            "content": "done", "diff_blob": "abc", "created_at": 0
        }))
        .unwrap();
        assert!(should_inline_ref_diff(&m));

        let mut cold = m.clone();
        cold.meta.insert("cold_reviewer_enforced".into(), Value::Bool(true));
        assert!(!should_inline_ref_diff(&cold));

        m.verdict = Some(Verdict {
            verdict: VerdictKind::Approve,
            schema: None,
            null_test: String::new(),
            null_result: String::new(),
            evidence: String::new(),
            reasoning: String::new(),
            summary: String::new(),
            checks_run: Vec::new(),
            findings: Vec::new(),
            risks: String::new(),
        });
        assert!(!should_inline_ref_diff(&m));
    }

    #[test]
    fn long_tool_call_rotation_requires_opt_in_cold_resume_and_threshold() {
        let mut cfg = args0_core::config::SessionOptimizerConfig::default();
        assert!(!should_rotate_after_long_tool_calls(&cfg, true, 500_000), "warn is the default");
        cfg.long_tool_call_action = args0_core::config::LongToolCallAction::Rotate;
        assert!(should_rotate_after_long_tool_calls(&cfg, true, 30_000));
        assert!(!should_rotate_after_long_tool_calls(&cfg, true, 29_999), "small contexts keep their session");
        assert!(!should_rotate_after_long_tool_calls(&cfg, false, 500_000), "no cold resume, no rotation");
        assert_eq!(SessionRotationReason::LongToolCall.as_str(), "long-tool-call");
    }

    #[test]
    fn evaluates_live_session_hygiene_across_ttl_ceiling_and_actions() {
        use args0_core::config::{ColdCacheAction, SessionOptimizerConfig};

        let mut cfg = SessionOptimizerConfig::default();
        let now = 1_000_000_i64;

        // Warm session below ceiling -> Reuse
        assert_eq!(
            evaluate_live_session_hygiene(&cfg, "claude-code", now - 60_000, 50_000, now, false),
            SessionHygieneDecision::Reuse
        );

        // Cold session below prefill threshold -> Reuse
        assert_eq!(
            evaluate_live_session_hygiene(&cfg, "claude-code", now - 400_000, 10_000, now, false),
            SessionHygieneDecision::Reuse
        );

        // Cold session above threshold with AutoRotate -> Rotate(ColdCacheTtl)
        assert_eq!(
            evaluate_live_session_hygiene(&cfg, "agy", now - 250_000, 45_000, now, false),
            SessionHygieneDecision::Rotate {
                reason: SessionRotationReason::ColdCacheTtl,
                estimated_prefill_avoided: 45_000,
            }
        );

        // Warm session exceeding context ceiling -> Rotate(ContextCeiling)
        assert_eq!(
            evaluate_live_session_hygiene(&cfg, "claude-code", now - 10_000, 105_000, now, false),
            SessionHygieneDecision::Rotate {
                reason: SessionRotationReason::ContextCeiling,
                estimated_prefill_avoided: 105_000,
            }
        );

        // Warn mode
        cfg.cold_cache_action = ColdCacheAction::Warn;
        assert_eq!(
            evaluate_live_session_hygiene(&cfg, "claude-code", now - 400_000, 50_000, now, true),
            SessionHygieneDecision::WarnColdCache {
                idle_ms: 400_000,
                last_input_tokens: 50_000,
            }
        );

        // BlockAutoDispatch blocks automated turns, warns on interactive turns
        cfg.cold_cache_action = ColdCacheAction::BlockAutoDispatch;
        assert_eq!(
            evaluate_live_session_hygiene(&cfg, "claude-code", now - 400_000, 50_000, now, true),
            SessionHygieneDecision::BlockAutoDispatch {
                idle_ms: 400_000,
                last_input_tokens: 50_000,
            }
        );
        assert_eq!(
            evaluate_live_session_hygiene(&cfg, "claude-code", now - 400_000, 50_000, now, false),
            SessionHygieneDecision::WarnColdCache {
                idle_ms: 400_000,
                last_input_tokens: 50_000,
            }
        );
    }

    #[test]
    fn skips_saved_session_load_past_ttl_and_builds_compact_handoff() {
        use args0_core::config::SessionOptimizerConfig;

        let cfg = SessionOptimizerConfig::default();
        let now_ms = 1_000_000_i64;
        assert!(!should_skip_saved_session_load(&cfg, "claude-code", 900, now_ms));
        assert!(should_skip_saved_session_load(&cfg, "claude-code", 600, now_ms));

        assert!(
            build_compact_handoff_turns(&[], SessionRotationReason::ColdCacheTtl, 50_000, &[])
                .is_empty()
        );
        let turns = vec![
            Turn {
                role: "user".into(),
                content: "Implement #12".into(),
            },
            Turn {
                role: "assistant".into(),
                content: "Updated dispatch.rs and tests pass.".into(),
            },
        ];
        let handoff =
            build_compact_handoff_turns(&turns, SessionRotationReason::ContextCeiling, 110_000, &[]);
        assert_eq!(handoff.len(), 1);
        assert_eq!(handoff[0].role, "system");
        assert!(handoff[0].content.contains("context-ceiling"));
        assert!(handoff[0].content.contains("Implement #12"));
        assert!(handoff[0].content.contains("Updated dispatch.rs"));
    }

    #[test]
    fn turn_budget_evaluates_80pct_soft_warn_100pct_hard_limit_and_check_retry_restore() {
        use args0_core::config::SessionOptimizerConfig;

        let mut cfg = SessionOptimizerConfig::default();
        assert_eq!(evaluate_turn_budget(&cfg, 500_000, 100), TurnBudgetStatus::Ok);

        cfg.max_turn_tokens = Some(100_000);
        cfg.max_turn_tool_calls = Some(25);
        assert_eq!(evaluate_turn_budget(&cfg, 79_999, 19), TurnBudgetStatus::Ok);
        assert!(matches!(
            evaluate_turn_budget(&cfg, 80_000, 5),
            TurnBudgetStatus::SoftWarn80(_)
        ));
        assert!(matches!(
            evaluate_turn_budget(&cfg, 10_000, 20),
            TurnBudgetStatus::SoftWarn80(_)
        ));
        assert!(matches!(
            evaluate_turn_budget(&cfg, 100_000, 5),
            TurnBudgetStatus::HardLimit(_)
        ));
        assert!(matches!(
            evaluate_turn_budget(&cfg, 1_000, 25),
            TurnBudgetStatus::HardLimit(_)
        ));

        // First check retry steps down; consecutive retry after stepped-down turn auto-restores.
        assert!(!should_treat_as_check_retry(0, true, false, true));
        assert!(should_treat_as_check_retry(1, true, false, true));
        assert!(!should_treat_as_check_retry(2, true, true, true));
        assert!(should_treat_as_check_retry(2, true, true, false));
    }

    #[tokio::test]
    async fn saved_session_load_respects_config_signature_across_restart() {
        use args0_acp::worktree::WorktreeManager;
        use args0_core::config::{AcpCommandSpec, ProjectConfig};
        use args0_core::models::{AcpProvider, ToolIsolationConfig, ToolIsolationMode};
        use args0_store::blobs::BlobStore;
        use args0_store::db::{SavedAgentSession, Store};
        use std::time::{SystemTime, UNIX_EPOCH};

        let tmp = std::env::temp_dir().join(format!(
            "args0_saved_sig_test_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let script_path = tmp.join("mock_acp.py");
        let log_path = tmp.join("acp_calls.jsonl");
        let script = format!(
            r#"import sys, json
log_path = {:?}
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        resp = {{"jsonrpc": "2.0", "id": mid, "result": {{"protocolVersion": 1, "agentCapabilities": {{"loadSession": True}}}}}}
    elif method == "session/load":
        sid = msg.get("params", {{}}).get("sessionId")
        with open(log_path, "a") as f:
            f.write(json.dumps({{"method": "session/load", "sessionId": sid}}) + "\n")
        resp = {{"jsonrpc": "2.0", "id": mid, "result": {{"sessionId": sid}}}}
    elif method == "session/new":
        with open(log_path, "a") as f:
            f.write(json.dumps({{"method": "session/new"}}) + "\n")
        resp = {{"jsonrpc": "2.0", "id": mid, "result": {{"sessionId": "fresh-sess-new"}}}}
    else:
        resp = {{"jsonrpc": "2.0", "id": mid, "result": {{}}}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
            log_path.to_string_lossy()
        );
        std::fs::write(&script_path, script).unwrap();

        let mut cfg = ProjectConfig::default_for_project(&tmp);
        cfg.mcp.enabled = false;
        let store = Store::open(tmp.join("state.db")).unwrap();
        let blobs = BlobStore::open(tmp.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(tmp.clone(), tmp.join("wt"));
        let state = AppState::new(tmp.clone(), cfg.clone(), store, blobs, worktrees);

        state.store.ensure_default_conversation().unwrap();
        let conv = state.store.get_conversation("main").unwrap().unwrap();
        let mut role = cfg.roles[0].clone();
        role.provider = AcpProvider::ClaudeCode;
        let binding = role.default_binding();
        let sig_project = role.materialized_config_signature_with_isolation(
            &binding,
            &ToolIsolationConfig {
                mode: ToolIsolationMode::ProjectOnly,
                ..Default::default()
            },
        );
        let sig_strict = role.materialized_config_signature_with_isolation(
            &binding,
            &ToolIsolationConfig {
                mode: ToolIsolationMode::Strict,
                ..Default::default()
            },
        );
        assert_ne!(sig_project, sig_strict);

        let spec = AcpCommandSpec {
            program: "python3".into(),
            args: vec![script_path.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };

        // 1) Saved session with matching signature -> resumes via `session/load`.
        state
            .store
            .upsert_agent_session(&SavedAgentSession {
                conversation_id: conv.id.clone(),
                role: role.name.clone(),
                binding_id: binding.id.clone(),
                provider: role.provider.as_str().to_string(),
                model: role.model.clone(),
                acp_session_id: "saved-sess-1".into(),
                worktree_path: tmp.to_string_lossy().into_owned(),
                updated_at: Utc::now().timestamp(),
                last_input_tokens: Some(1_000),
                sent_ref_hashes_json: None,
                config_signature: Some(sig_project.clone()),
            })
            .unwrap();
        let acq_match = acquire_or_spawn_session(
            &state,
            &cfg,
            &conv.id,
            &conv.incarnation,
            &role,
            &binding.id,
            &sig_project,
            "continue work",
            &SessionMode::Continue,
            &spec,
            &tmp,
            None,
            false,
        )
        .await
        .unwrap();
        assert!(!acq_match.include_system);
        assert_eq!(acq_match.session.session_id.as_deref(), Some("saved-sess-1"));
        let _ = acq_match.session.shutdown().await;

        // 2) Isolation policy changes (`sig_strict` != `sig_project`) -> skips `session/load`, calls `session/new`.
        let acq_changed = acquire_or_spawn_session(
            &state,
            &cfg,
            &conv.id,
            &conv.incarnation,
            &role,
            &binding.id,
            &sig_strict,
            "continue work with strict",
            &SessionMode::Continue,
            &spec,
            &tmp,
            None,
            false,
        )
        .await
        .unwrap();
        assert!(acq_changed.include_system);
        assert_eq!(
            acq_changed.session.session_id.as_deref(),
            Some("fresh-sess-new")
        );
        let _ = acq_changed.session.shutdown().await;

        // 3) Legacy row with `config_signature: None` -> fails closed (skips `session/load`, calls `session/new`).
        // Insert under a fresh binding ID so `COALESCE` in `upsert_agent_session` cannot retain an earlier signature.
        let legacy_binding_id = "legacy-binding-without-sig";
        state
            .store
            .upsert_agent_session(&SavedAgentSession {
                conversation_id: conv.id.clone(),
                role: role.name.clone(),
                binding_id: legacy_binding_id.into(),
                provider: role.provider.as_str().to_string(),
                model: role.model.clone(),
                acp_session_id: "legacy-sess-0".into(),
                worktree_path: tmp.to_string_lossy().into_owned(),
                updated_at: Utc::now().timestamp(),
                last_input_tokens: Some(1_000),
                sent_ref_hashes_json: None,
                config_signature: None,
            })
            .unwrap();
        assert_eq!(
            state
                .store
                .get_agent_session(&conv.id, &role.name, legacy_binding_id)
                .unwrap()
                .unwrap()
                .config_signature,
            None
        );
        let acq_legacy = acquire_or_spawn_session(
            &state,
            &cfg,
            &conv.id,
            &conv.incarnation,
            &role,
            legacy_binding_id,
            &sig_project,
            "continue legacy",
            &SessionMode::Continue,
            &spec,
            &tmp,
            None,
            false,
        )
        .await
        .unwrap();
        assert!(acq_legacy.include_system);
        assert_eq!(
            acq_legacy.session.session_id.as_deref(),
            Some("fresh-sess-new")
        );
        let _ = acq_legacy.session.shutdown().await;

        let calls: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0]["method"], "session/load");
        assert_eq!(calls[0]["sessionId"], "saved-sess-1");
        assert_eq!(calls[1]["method"], "session/new");
        assert_eq!(calls[2]["method"], "session/new");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod entry_point_tests {
    mod context_lookup;
    mod evidence;
    use super::*;
    use args0_acp::worktree::WorktreeManager;
    use args0_core::entry_points::EntryPointMode;
    use args0_store::{blobs::BlobStore, db::Store};
    use serde_json::json;

    fn observation_meta(observation: &EntryPointObservation, role: &Role) -> Value {
        let cfg = args0_core::config::EntryPointsConfig::default();
        let policy = AnalysisPathPolicy::new(&[], &cfg);
        observation.metadata(role, &observation.outcome(role, &policy, &[], None))
    }

    fn test_turn_diff(paths: &[&str]) -> TurnDiff {
        TurnDiff {
            unified_diff: String::new(),
            files: paths
                .iter()
                .map(|path| args0_acp::worktree::DiffFileStat {
                    path: (*path).to_owned(),
                    additions: 1,
                    deletions: 0,
                    binary: false,
                })
                .collect(),
            total_additions: paths.len() as u64,
            total_deletions: 0,
            worktree_path: PathBuf::from("/repo"),
            base_commit: None,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cold_worker_overlays_checkout_and_builds_a_scoped_working_set() {
        use std::{fs, os::unix::fs::symlink, process::Command};

        let temp = std::env::temp_dir().join(format!("args0-entry-overlay-{}", Uuid::new_v4()));
        let repo = temp.join("repo");
        let data = temp.join("data");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("active.rs"), "fn original() {}\n").unwrap();
        fs::write(repo.join("gone.rs"), "fn removed() {}\n").unwrap();
        fs::write(repo.join("read.rs"), "fn other() {}\n").unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "initial",
        ]);
        let cfg = ProjectConfig::default_for_project(&repo);
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let wt = worktrees.ensure_worktree("thread-main").await.unwrap();
        fs::write(wt.join("active.rs"), "fn live_edition() {}\n").unwrap();
        fs::write(wt.join("extra.rs"), "fn untracked_symbol() {}\n").unwrap();
        fs::write(wt.join(".env.local"), "fn secret() {}\n").unwrap();
        fs::write(temp.join("outside.rs"), "fn escaped() {}\n").unwrap();
        symlink(temp.join("outside.rs"), wt.join("link.rs")).unwrap();
        fs::remove_file(wt.join("gone.rs")).unwrap();
        let store = Store::open(data.join("state.db")).unwrap();
        let state = AppState::new(
            repo.clone(),
            cfg.clone(),
            store,
            BlobStore::open(data.join("blobs")).unwrap(),
            worktrees,
        );
        let mut base = RepoAnalysisSnapshot {
            head_sha: git(&["rev-parse", "HEAD"]).trim().to_owned(),
            indexed_files: [
                ("active.rs", "fn original() {}"),
                ("gone.rs", "fn removed() {}"),
                ("read.rs", "fn other() {}"),
            ]
            .map(|(path, content)| IndexedFile::from_text(path, content))
            .to_vec(),
            ..Default::default()
        };
        base.rebuild_statistics(&cfg.optimizer.entry_points);
        let policy = AnalysisPathPolicy::new(&cfg.ignore_paths, &cfg.optimizer.entry_points);
        let query = "Inspect `active.rs` `live_edition` and `extra.rs` `untracked_symbol`; ignore `gone.rs`, `link.rs`, and `.env.local`";
        let (local, _, _) =
            worker_entry_points(&state, &policy, &base, "main", query, &[], Some(&wt)).await;
        assert_eq!(local.mode, EntryPointMode::Turn0Index);
        for expected in ["active.rs", "live_edition", "extra.rs", "untracked_symbol"] {
            assert!(local.markdown.contains(expected), "{local:?}");
        }
        for absent in ["gone.rs", "link.rs", ".env.local", "escaped", "original"] {
            assert!(!local.markdown.contains(absent), "{local:?}");
        }
        let (remote, _, _) = worker_entry_points(
            &state,
            &policy,
            &base,
            "main",
            "Inspect `active.rs` `original`",
            &[],
            None,
        )
        .await;
        assert!(remote.markdown.contains("fn original"), "{remote:?}");
        assert!(!remote.markdown.contains("live_edition"), "{remote:?}");

        state.store.insert_message(
            "main", MessageKind::Result, Some("Coder"), "Inspected the implementation",
            &[], None, None, None, &HashMap::from([("tool_calls".into(), json!([
                {"kind":"read","input":{"path": wt.join("read.rs"), "start_line":4, "end_line":13}}
            ]))]),
        ).unwrap();
        let (mid_thread, touched, _) = worker_entry_points(
            &state,
            &policy,
            &base,
            "main",
            "Continue checking",
            &[],
            Some(&wt),
        )
        .await;
        assert_eq!(mid_thread.mode, EntryPointMode::ThreadWorkingSet);
        assert!(
            mid_thread.markdown.contains("`read.rs` [read] — L4-13"),
            "{mid_thread:?}"
        );
        assert_eq!(touched, ["read.rs"]);
        let handoff = build_compact_handoff_turns(
            &[],
            SessionRotationReason::ContextCeiling,
            80_000,
            &touched,
        );
        assert!(handoff[0].content.contains("Working-set files: read.rs"));
        state.worktrees.cleanup_worktree(&wt).await.unwrap();
        fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn cited_patch_keeps_stale_sections_and_sections_outside_the_live_budget() {
        let first = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old\n+new\n";
        let second = "diff --git a/b b/b\n--- a/b\n+++ b/b\n@@ -1 +1 @@\n-1\n+2\n";
        let live = format!("{first}{second}");
        let stale = second.replace("+2", "+3");
        let mut refs =
            HashMap::from([(1, live.clone()), (2, stale.clone()), (3, first.to_owned())]);
        remove_duplicate_ref_sections(&mut refs, &live, first.len() + 1);
        assert_eq!(refs, HashMap::from([(1, second.to_owned()), (2, stale)]));
    }

    struct DispatchFixture {
        temp: PathBuf,
        state: AppState,
        cfg: ProjectConfig,
        wt: PathBuf,
        wt_ctx: WorktreeContext,
        review_slot: Option<ReviewSlot>,
    }

    impl Drop for DispatchFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.temp);
        }
    }

    impl DispatchFixture {
        async fn new() -> Self {
            Self::with_tree(
                &[
                    ("active.rs", "pub fn live_edition() {\n    let target = 1;\n}\n"),
                    ("read.rs", "pub fn helper() {}\n"),
                ],
                &[("active.rs", Some("pub fn live_edition() {\n    let target = 2;\n}\n"))],
            )
            .await
        }

        /// Commit `before`, then apply `after` (None deletes) in the thread worktree.
        async fn with_tree(before: &[(&str, &str)], after: &[(&str, Option<&str>)]) -> Self {
            use std::process::Command;

            let temp =
                std::env::temp_dir().join(format!("args0-entry-dispatch-{}", Uuid::new_v4()));
            let repo = temp.join("repo");
            let data = temp.join("data");
            std::fs::create_dir_all(&repo).unwrap();
            std::fs::create_dir_all(&data).unwrap();
            for (path, text) in before {
                let file = repo.join(path);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, text).unwrap();
            }
            let git = |args: &[&str]| {
                let out = Command::new("git")
                    .current_dir(&repo)
                    .args(args)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "git {args:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                String::from_utf8(out.stdout).unwrap()
            };
            git(&["init", "-q", "-b", "main"]);
            git(&["add", "."]);
            git(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-qm",
                "initial",
            ]);
            let cfg = ProjectConfig::default_for_project(&repo);
            let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
            let wt = worktrees.ensure_worktree("thread-main").await.unwrap();
            let store = Store::open(data.join("state.db")).unwrap();
            let state = AppState::new(
                repo.clone(),
                cfg.clone(),
                store,
                BlobStore::open(data.join("blobs")).unwrap(),
                worktrees,
            );
            state
                .repo_analysis
                .refresh(cfg.clone(), state.store.clone(), true)
                .await
                .unwrap();
            for (path, text) in after {
                let file = wt.join(path);
                match text {
                    Some(text) => {
                        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                        std::fs::write(file, text).unwrap();
                    }
                    None => std::fs::remove_file(file).unwrap(),
                }
            }
            let wt_ctx = WorktreeContext {
                slug: "thread-main".into(),
                scope: WorktreeScope::Thread,
                git_policy: GitPolicy::ReviewGated,
                repo_branch: None,
                snapshot_from_worktree: None,
                ..Default::default()
            };
            Self {
                temp,
                state,
                cfg,
                wt,
                wt_ctx,
                review_slot: None,
            }
        }

        fn with_experiment(
            &self,
            id: &str,
            control_pct: u8,
            shadow_pct: u8,
        ) -> ProjectConfig {
            let mut cfg = self.cfg.clone();
            cfg.optimizer.entry_points.experiment =
                args0_core::config::EntryPointsExperimentConfig {
                    id: id.into(),
                    control_pct,
                    shadow_pct,
                };
            cfg
        }

        async fn assemble(
            &self,
            cfg: &ProjectConfig,
            role: &Role,
            conversation_id: &str,
            content: &str,
            include_system: bool,
            isolated_review: bool,
            raw_prior_turns: Vec<Turn>,
            handoff: Option<(SessionRotationReason, u64)>,
        ) -> (ContextPacket, OptimizationReport, EntryPointObservation) {
            assemble_and_optimize_packet(
                &self.state,
                cfg,
                conversation_id,
                role,
                content,
                &[],
                &SessionMode::Fresh,
                include_system,
                isolated_review,
                self.review_slot,
                raw_prior_turns,
                handoff,
                HashMap::new(),
                None,
                Some(&self.wt_ctx),
                Some(&self.wt),
            )
            .await
            .unwrap()
        }
    }

    #[tokio::test]
    async fn away_mode_follows_runtime_flag_in_dispatched_prompts() {
        let fx = DispatchFixture::new().await;
        let cfg = fx.cfg.clone();
        for (include_system, away_mode) in [(true, true), (false, false), (false, true)] {
            fx.state.away_mode.store(away_mode, std::sync::atomic::Ordering::SeqCst);
            let (packet, _, _) = fx
                .assemble(
                    &cfg,
                    &cfg.roles[0],
                    "main",
                    "Check active.rs",
                    include_system,
                    false,
                    Vec::new(),
                    None,
                )
                .await;
            let prompt = packet.render_effective_prompt();
            assert_eq!(prompt.contains("## Away mode"), away_mode);
            assert!(prompt.contains("Check active.rs"));
        }
    }

    #[tokio::test]
    async fn entry_point_dispatch_control_and_shadow_match_with_handoff() {
        let fx = DispatchFixture::new().await;
        let meta = HashMap::from([
            ("diff_files".into(), json!([{"path": "active.rs"}])),
            (
                "tool_calls".into(),
                json!([{"kind": "read", "title": "Read", "input": {"path": "active.rs"}}]),
            ),
        ]);
        fx.state
            .store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "Updated active.rs",
                &[],
                None,
                None,
                None,
                &meta,
            )
            .unwrap();
        let role = fx.cfg.roles[0].clone();
        let content = "Update `active.rs` `live_edition` to handle the edge case.";
        let prior = vec![Turn {
            role: "user".into(),
            content: "Continue the active.rs fix.".into(),
        }];
        let handoff = Some((SessionRotationReason::ContextCeiling, 42_000));
        let control_cfg = fx.with_experiment("dispatch-v1", 100, 0);
        let shadow_cfg = fx.with_experiment("dispatch-v1", 0, 100);
        let active_cfg = fx.with_experiment("dispatch-v1", 0, 0);

        let (control_packet, _, control_obs) = fx
            .assemble(
                &control_cfg,
                &role,
                "main",
                content,
                true,
                false,
                prior.clone(),
                handoff,
            )
            .await;
        let (shadow_packet, _, shadow_obs) = fx
            .assemble(
                &shadow_cfg,
                &role,
                "main",
                content,
                true,
                false,
                prior.clone(),
                handoff,
            )
            .await;
        let (active_packet, _, active_obs) = fx
            .assemble(
                &active_cfg,
                &role,
                "main",
                content,
                true,
                false,
                prior,
                handoff,
            )
            .await;

        assert_eq!(control_packet.user_prompt, shadow_packet.user_prompt);
        assert_eq!(control_packet.system_prompt, shadow_packet.system_prompt);
        assert_eq!(
            control_packet.render_effective_prompt(),
            shadow_packet.render_effective_prompt()
        );
        let rendered_control = control_packet.render_effective_prompt();
        let rendered_shadow = shadow_packet.render_effective_prompt();
        let rendered_active = active_packet.render_effective_prompt();
        assert!(rendered_control.contains("Session rotated (context-ceiling"));
        assert!(rendered_shadow.contains("Session rotated (context-ceiling"));
        assert!(!rendered_control.contains("Working-set files:"));
        assert!(!rendered_shadow.contains("Working-set files:"));
        assert!(rendered_active.contains("Working-set files: active.rs"));

        let orientation = fx
            .state
            .repo_analysis
            .snapshot(&fx.cfg)
            .unwrap()
            .repo_orientation
            .clone();
        assert!(!orientation.is_empty());
        assert!(rendered_control.contains(&orientation));
        assert!(rendered_shadow.contains(&orientation));
        assert!(rendered_active.contains(&orientation));

        assert_eq!(control_obs.arm, EntryPointExperimentArm::Control);
        assert!(control_obs.cold);
        assert!(control_obs.candidate.is_none());
        assert_eq!(control_obs.exposure, EntryPointExposure::Control);
        assert_eq!(control_obs.delivered_chars, 0);
        assert!(control_obs.legacy_plan().is_none());

        assert_eq!(shadow_obs.arm, EntryPointExperimentArm::Shadow);
        assert!(shadow_obs.cold);
        assert_eq!(shadow_obs.exposure, EntryPointExposure::Shadow);
        assert_eq!(shadow_obs.delivered_chars, 0);
        let shadow_card = shadow_obs.candidate.as_ref().expect("shadow candidate");
        assert!(!shadow_card.markdown.is_empty());
        let shadow_meta = observation_meta(&shadow_obs, &role);
        assert_eq!(shadow_meta["arm"], "shadow");
        assert_eq!(shadow_meta["exposure"], "shadow");
        assert_eq!(shadow_meta["candidate_chars"], shadow_card.markdown.chars().count());
        assert_eq!(shadow_meta["delivered_chars"], 0);
        assert!(shadow_obs.legacy_plan().is_none());

        // Every arm is scored against the same per-turn diff.
        let changed = shadow_card.predicted_files[0].clone();
        let diff = test_turn_diff(&[&changed, &changed, "new_file.rs", ".env.local"]);
        let calls = [json!({"kind":"search"}), json!({"kind":"edit"})];
        let ep_cfg = args0_core::config::EntryPointsConfig::default();
        let policy = AnalysisPathPolicy::new(&[], &ep_cfg);
        let shadow_outcome = shadow_obs.outcome(&role, &policy, &calls, Some(&diff));
        assert_eq!(shadow_outcome.target_basis, TargetBasis::TurnDiff);
        assert_eq!(shadow_outcome.eligible_target_count, Some(2));
        assert_eq!(shadow_outcome.top_five_hits, Some(1));
        assert_eq!(shadow_outcome.recall_at_5, Some(0.5));
        assert_eq!(shadow_outcome.calls_before_edit, Some(1));
        let control_outcome = control_obs.outcome(&role, &policy, &calls, Some(&diff));
        assert_eq!(control_outcome.eligible_target_count, Some(2));
        assert_eq!(control_outcome.recall_at_5, None);
        assert_eq!(control_outcome.navigation_calls, 1);
        let unknown = control_obs.outcome(&role, &policy, &calls, None);
        assert_eq!(unknown.target_basis, TargetBasis::Unknown);
        let mut reviewer = role.clone();
        reviewer.role_class = RoleClass::Reviewer;
        let not_applicable = shadow_obs.outcome(&reviewer, &policy, &calls, Some(&diff));
        assert_eq!(not_applicable.target_basis, TargetBasis::NotApplicable);
        assert_eq!(not_applicable.eligible_target_count, None);
        let stored = shadow_obs.metadata(&role, &shadow_outcome);
        assert_eq!(stored["outcome"]["eligible_target_count"], 2);
        assert_eq!(stored["outcome"]["target_basis"], "turn_diff");

        assert_eq!(active_obs.arm, EntryPointExperimentArm::Active);
        assert!(active_obs.cold);
        assert_eq!(active_obs.exposure, EntryPointExposure::Delivered);
        let active_card = active_obs.candidate.as_ref().expect("active candidate");
        assert_eq!(shadow_card.mode, active_card.mode);
        assert_eq!(shadow_card.markdown, active_card.markdown);
        assert_eq!(shadow_card.predicted_files, active_card.predicted_files);
        assert_eq!(
            active_obs.delivered_chars,
            active_card.markdown.chars().count()
        );
        assert!(active_packet.user_prompt.starts_with(&active_card.markdown));
        assert!(!control_packet.user_prompt.starts_with(&active_card.markdown));
        assert!(!shadow_packet.user_prompt.starts_with(&active_card.markdown));
        assert!(active_obs.legacy_plan().is_some());
    }

    #[tokio::test]
    async fn entry_point_dispatch_active_injection_and_dropped_card() {
        let fx = DispatchFixture::new().await;
        let role = fx.cfg.roles[0].clone();
        let content = "Update `active.rs` `live_edition` to handle the edge case.";
        let cfg = fx.with_experiment("dispatch-v1", 0, 0);
        let (packet, _, observation) = fx
            .assemble(&cfg, &role, "main", content, true, false, Vec::new(), None)
            .await;
        assert_eq!(observation.arm, EntryPointExperimentArm::Active);
        assert!(observation.cold);
        assert_eq!(observation.exposure, EntryPointExposure::Delivered);
        let card = observation.candidate.as_ref().expect("candidate");
        assert!(!card.markdown.is_empty());
        assert!(packet.user_prompt.starts_with(&card.markdown));
        assert_eq!(
            observation.delivered_chars,
            card.markdown.chars().count()
        );
        let meta = observation_meta(&observation, &role);
        assert_eq!(meta["version"], 1);
        assert_eq!(meta["arm"], "active");
        assert_eq!(meta["experiment_id"], "dispatch-v1");
        assert_eq!(meta["cold"], true);
        assert_eq!(meta["role_class"], "worker");
        assert_eq!(meta["exposure"], "delivered");
        assert_eq!(meta["candidate_mode"], "turn0_index");
        assert_eq!(meta["candidate_chars"], card.markdown.chars().count());
        assert_eq!(meta["delivered_chars"], card.markdown.chars().count());
        assert!(meta.get("markdown").is_none());
        assert!(!meta.to_string().contains(&card.markdown));
        assert!(observation.acquisition_ms >= card.build_ms);
        assert_eq!(
            observation
                .legacy_plan()
                .expect("delivered active feeds legacy telemetry")
                .mode,
            EntryPointMode::Turn0Index
        );

        let mut dropped_cfg = cfg.clone();
        dropped_cfg.optimizer.max_packet_chars = 10;
        let (dropped_packet, _, dropped) = fx
            .assemble(
                &dropped_cfg,
                &role,
                "main",
                content,
                true,
                false,
                Vec::new(),
                None,
            )
            .await;
        assert_eq!(dropped.arm, EntryPointExperimentArm::Active);
        assert_eq!(dropped.exposure, EntryPointExposure::Dropped);
        assert_eq!(dropped.delivered_chars, 0);
        let dropped_card = dropped.candidate.as_ref().expect("raw candidate retained");
        assert!(!dropped_card.markdown.is_empty());
        assert!(!dropped_packet.user_prompt.starts_with(&dropped_card.markdown));
        let dropped_meta = observation_meta(&dropped, &role);
        assert_eq!(dropped_meta["exposure"], "dropped");
        assert_eq!(
            dropped_meta["candidate_chars"],
            dropped_card.markdown.chars().count()
        );
        assert_eq!(dropped_meta["delivered_chars"], 0);
        assert!(dropped.legacy_plan().is_none());

        let card = observation.candidate.as_ref().unwrap();
        assert_eq!(
            entry_point_exposure(
                true,
                true,
                EntryPointExperimentArm::Active,
                Some(card),
                true,
                "unrelated final prompt",
            ),
            (EntryPointExposure::Dropped, 0)
        );
        let partial = &card.markdown[..card.markdown.find('\n').unwrap_or(8)];
        assert_eq!(
            entry_point_exposure(
                true,
                true,
                EntryPointExperimentArm::Active,
                Some(card),
                true,
                partial,
            ),
            (EntryPointExposure::Partial, partial.chars().count())
        );
    }

    #[tokio::test]
    async fn entry_point_dispatch_warm_turn_bypasses_card_acquisition() {
        let fx = DispatchFixture::new().await;
        let role = fx.cfg.roles[0].clone();
        let cfg = fx.with_experiment("dispatch-v1", 0, 0);
        let content = "Update `active.rs` `live_edition` to handle the edge case.";
        let (packet, _, observation) = fx
            .assemble(&cfg, &role, "main", content, false, false, Vec::new(), None)
            .await;
        assert_eq!(observation.arm, EntryPointExperimentArm::Active);
        assert!(!observation.cold);
        assert!(observation.candidate.is_none());
        assert_eq!(observation.exposure, EntryPointExposure::Warm);
        assert_eq!(observation.delivered_chars, 0);
        assert!(observation.legacy_plan().is_none());
        let meta = observation_meta(&observation, &role);
        assert_eq!(meta["cold"], false);
        assert_eq!(meta["exposure"], "warm");
        assert_eq!(meta["candidate_mode"], Value::Null);
        assert_eq!(meta["candidate_chars"], 0);
        assert_eq!(meta["delivered_chars"], 0);
        assert!(!packet.user_prompt.contains("Pointer Card"));
        assert!(!packet.user_prompt.contains("Thread Working Set"));

        let control_cfg = fx.with_experiment("dispatch-v1", 100, 0);
        let (_, _, warm_control) = fx
            .assemble(
                &control_cfg,
                &role,
                "main",
                content,
                false,
                false,
                Vec::new(),
                None,
            )
            .await;
        assert_eq!(warm_control.arm, EntryPointExperimentArm::Control);
        assert_eq!(warm_control.exposure, EntryPointExposure::Warm);
    }

    #[tokio::test]
    async fn reviewer_relations_are_isolated_and_reject_stale_settings() {
        let fx = DispatchFixture::with_tree(
            &[
                ("api.rs", "pub fn update() {}\n"),
                ("cli.rs", "use crate::api::update;\n"),
            ],
            &[("api.rs", Some("pub fn update(count: usize) {}\n"))],
        )
        .await;
        let mut role = fx
            .cfg
            .roles
            .iter()
            .find(|r| r.role_class == RoleClass::Reviewer)
            .unwrap()
            .clone();
        role.review_strategy = Some(ReviewStrategy::Impact);
        let mut cfg = fx.with_experiment("", 0, 0);
        let (_, _, first) = fx
            .assemble(
                &cfg,
                &role,
                "main",
                "Review update",
                true,
                true,
                vec![],
                None,
            )
            .await;
        let card = first.candidate.unwrap();
        assert!(card.markdown.contains("`cli.rs` L1"));
        let meta = HashMap::from([
            ("diff_files".into(), json!([{"path":"cli.rs"}])),
            (
                "tool_calls".into(),
                json!([{"kind":"read","input":{"path":"api.rs"}}]),
            ),
            (
                "usage".into(),
                json!({"input_tokens":1234,"output_tokens":222}),
            ),
        ]);
        fx.state
            .store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "Investigate cli.rs",
                &[],
                None,
                None,
                None,
                &meta,
            )
            .unwrap();
        fx.state
            .repo_analysis
            .refresh(cfg.clone(), fx.state.store.clone(), false)
            .await
            .unwrap();
        let (_, _, again) = fx
            .assemble(
                &cfg,
                &role,
                "main",
                "Review update",
                true,
                true,
                vec![],
                None,
            )
            .await;
        assert_eq!(again.candidate.unwrap().markdown, card.markdown);
        cfg.ignore_paths.push("cli.rs".into());
        let (_, _, stale) = fx
            .assemble(
                &cfg,
                &role,
                "main",
                "Review update",
                true,
                true,
                vec![],
                None,
            )
            .await;
        assert_eq!(
            observation_meta(&stale, &role)["relations"]["status"],
            "stale"
        );
        let card = stale.candidate.unwrap();
        assert!(card
            .markdown
            .contains("Consumer locations unavailable (stale)"));
        assert!(!card.markdown.contains("- `"));
        assert!(card.predicted_files.is_empty());
    }

    #[tokio::test]
    async fn worker_relations_follow_dirty_tree_only_when_enabled() {
        // Use a distinctive symbol so query stopword filtering preserves the anchor.
        let fx = DispatchFixture::with_tree(
            &[
                ("api.rs", "pub fn reconcile_ledger() {}\n"),
                ("gone.rs", "reconcile_ledger();\n"),
                ("other.rs", "pub fn unrelated() {}\n"),
            ],
            &[("extra.rs", Some("reconcile_ledger();\n")), ("gone.rs", None)],
        )
        .await;
        let mut cfg = fx.with_experiment("", 0, 0);
        cfg.optimizer.entry_points.max_files = 1;
        cfg.optimizer.entry_points.max_commits = 0;
        let role = &cfg.roles[0].clone();
        let query = "Inspect `api.rs` `reconcile_ledger`";
        let (_, _, off) = fx
            .assemble(&cfg, role, "main", query, true, false, vec![], None)
            .await;
        assert_eq!(
            observation_meta(&off, role)["relations"]["status"],
            "not_requested"
        );
        let off = off.candidate.unwrap();
        let base = fx.state.repo_analysis.snapshot(&cfg).unwrap();
        assert_eq!(
            off.markdown,
            format!(
                "## Suggested Entry Points (base `{}`)\n- `api.rs` — `fn reconcile_ledger` (L1)",
                &base.head_sha[..7]
            )
        );
        cfg.optimizer.entry_points.include_relation_rows = true;
        let (_, _, on) = fx
            .assemble(&cfg, role, "main", query, true, false, vec![], None)
            .await;
        assert_eq!(
            observation_meta(&on, role)["relations"],
            json!({"status":"used","rows":1,"omitted":0,"ambiguous":0,"overflowed":0,"complete":true})
        );
        let on = on.candidate.unwrap();
        assert_eq!(
            on.markdown,
            format!(
                "{}\nRelated (one hop, unverified):\n- `extra.rs` L1 — mention of `reconcile_ledger` (lexical)",
                off.markdown
            )
        );
        assert_eq!(on.predicted_files, ["api.rs", "extra.rs"]);
        assert!(on.markdown.chars().count() <= cfg.optimizer.entry_points.max_chars);
        let policy = AnalysisPathPolicy::new(&cfg.ignore_paths, &cfg.optimizer.entry_points);
        let mut stale = (*base).clone();
        stale.head_sha = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".into();
        assert!(matches!(
            live_relations(&fx.state, &policy, &stale, &fx.wt).await,
            Err(RelationStatus::Stale)
        ));
    }

    #[tokio::test]
    async fn review_corpus_strategies_share_evidence_and_never_leak_answers() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let answers: Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("review_corpus_answers.json")).unwrap(),
        )
        .unwrap();
        let mut forbidden: Vec<String> = Vec::new();
        for defects in answers["cases"].as_object().unwrap().values() {
            for defect in defects.as_array().unwrap() {
                forbidden.push(defect["id"].as_str().unwrap().to_owned());
                forbidden.push(defect["note"].as_str().unwrap().to_owned());
            }
        }
        let history_markers = ["Working-set files", "Recent related commits", "thread history", "co-change"];
        let mut cases: Vec<_> = std::fs::read_dir(root.join("review_corpus/cases"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        cases.sort();
        assert_eq!(cases.len(), answers["cases"].as_object().unwrap().len());
        for case_path in cases {
            let id = case_path.file_stem().unwrap().to_str().unwrap().to_owned();
            let case: Value = serde_json::from_str(&std::fs::read_to_string(&case_path).unwrap()).unwrap();
            assert!(answers["cases"].get(&id).is_some(), "{id} has no answer key");
            let pairs = |key: &str| -> Vec<(String, Option<String>)> {
                case[key]
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(path, text)| (path.clone(), text.as_str().map(str::to_owned)))
                    .collect()
            };
            let before = pairs("before");
            let after = pairs("after");
            let before: Vec<(&str, &str)> = before
                .iter()
                .map(|(p, t)| (p.as_str(), t.as_deref().unwrap()))
                .collect();
            let after_refs: Vec<(&str, Option<&str>)> =
                after.iter().map(|(p, t)| (p.as_str(), t.as_deref())).collect();
            let mut fx = DispatchFixture::with_tree(&before, &after_refs).await;
            let role = fx
                .cfg
                .roles
                .iter()
                .find(|role| role.role_class == RoleClass::Reviewer)
                .unwrap()
                .clone();
            let task = case["task"].as_str().unwrap();
            for max_chars in [1_400, 60] {
                let mut cfg = fx.with_experiment("", 0, 0);
                cfg.optimizer.entry_points.review_strategy_allocation = true;
                cfg.optimizer.entry_points.max_chars = max_chars;
                let mut tails = Vec::new();
                let mut strategies = Vec::new();
                for slot in [Some(0), Some(1), Some(2), None] {
                    fx.review_slot = slot.map(|index| ReviewSlot { index, size: 3 });
                    let mut pinned = role.clone();
                    if slot.is_none() {
                        pinned.review_strategy = Some(ReviewStrategy::Current);
                    }
                    let (packet, _, obs) =
                        fx.assemble(&cfg, &pinned, "main", task, true, true, Vec::new(), None).await;
                    let rendered = packet.render_effective_prompt();
                    for secret in forbidden.iter().map(String::as_str).chain(history_markers) {
                        assert!(!rendered.contains(secret), "{id}: leaked {secret:?}");
                    }
                    let card = obs.candidate.as_ref().expect("local reviewer candidate");
                    assert!(card.markdown.chars().count() <= max_chars, "{id}");
                    if slot == Some(1) && max_chars == 1_400 {
                        assert_eq!(observation_meta(&obs, &pinned)["relations"]["status"], "used");
                        let expected = match id.as_str() {
                            "deleted_public_api" => Some("src/cli.rs"),
                            "cross_crate_caller" => Some("app/src/main.rs"),
                            "unchanged_deserializer" => Some("src/loader.rs"),
                            _ => None,
                        };
                        if let Some(path) = expected {
                            assert!(card.markdown.contains(&format!("- `{path}` L")), "{id}: {card:?}");
                            assert!(card.predicted_files.iter().any(|p| p == path));
                        }
                        for (path, _) in &after {
                            assert!(!card.predicted_files.contains(path));
                            assert!(!card.markdown.contains(&format!("- `{path}` L")));
                        }
                        assert!(obs.legacy_plan().is_none());
                    }
                    let shown = if obs.exposure == EntryPointExposure::Delivered {
                        card.markdown.len()
                    } else {
                        0
                    };
                    let tail = packet.user_prompt[shown..].trim_start().to_owned();
                    assert!(tail.contains("## Pre-Packed Review Context"), "{id}");
                    for (path, _) in &after {
                        assert!(tail.contains(path.as_str()), "{id}: diff lost {path}");
                    }
                    tails.push(tail);
                    strategies.push(obs.review_strategy.unwrap());
                }
                assert_eq!(
                    strategies,
                    [ReviewStrategy::Correctness, ReviewStrategy::Impact, ReviewStrategy::Independent, ReviewStrategy::Current],
                    "{id}"
                );
                assert!(tails.windows(2).all(|w| w[0] == w[1]), "{id}: evidence differs ({max_chars})");
            }
        }
    }

    #[test]
    fn review_group_keeps_declared_reviewer_order_and_skips_pinned_roles() {
        let cfg = ProjectConfig::default_for_project(Path::new("/tmp/args0-review-group"));
        let base = cfg
            .roles
            .iter()
            .find(|role| role.role_class == RoleClass::Reviewer)
            .unwrap()
            .clone();
        let named = |name: &str, pinned: Option<ReviewStrategy>| Role {
            name: name.into(),
            review_strategy: pinned,
            ..base.clone()
        };
        let mut worker = named("Coder", None);
        worker.role_class = RoleClass::Worker;
        let roles = vec![
            worker,
            named("Alpha", None),
            named("Pinned", Some(ReviewStrategy::Impact)),
            named("Gamma", None),
        ];
        let targets: Vec<String> =
            ["gamma", "Coder", "Pinned", "alpha", "Gamma"].map(String::from).into();
        assert_eq!(review_group(&roles, &targets), ["Gamma", "Alpha"]);
    }

    #[tokio::test]
    async fn review_strategies_diversify_hints_over_identical_review_evidence() {
        let mut fx = DispatchFixture::new().await;
        // Delete a declaration so correctness can surface removed behaviour.
        std::fs::write(fx.wt.join("read.rs"), "pub fn replacement() {}\n").unwrap();
        let role = fx
            .cfg
            .roles
            .iter()
            .find(|role| role.role_class == RoleClass::Reviewer)
            .unwrap()
            .clone();
        let content = "Review the active.rs change.";
        let mut cfg = fx.with_experiment("", 0, 0);
        cfg.optimizer.entry_points.review_strategy_allocation = true;

        let mut runs = Vec::new();
        for index in 0..3 {
            fx.review_slot = Some(ReviewSlot { index, size: 3 });
            runs.push(fx.assemble(&cfg, &role, "main", content, true, true, Vec::new(), None).await);
        }
        let strategies: Vec<_> = runs.iter().map(|(_, _, obs)| obs.review_strategy).collect();
        assert_eq!(
            strategies,
            [Some(ReviewStrategy::Correctness), Some(ReviewStrategy::Impact), Some(ReviewStrategy::Independent)]
        );
        let cards: Vec<_> = runs
            .iter()
            .map(|(_, _, obs)| obs.candidate.as_ref().unwrap().markdown.clone())
            .collect();
        assert!(cards[0].contains("removed `fn helper`"), "{}", cards[0]);
        assert!(!cards[0].contains("Also check"), "group members get no impact summary");
        assert!(cards[1].contains("## Review Focus (impact)"));
        assert!(cards[1].contains("`fn live_edition`"));
        assert!(cards[2].starts_with("## Independent Review"));
        assert!(!cards[2].contains("active.rs"));

        // Everything after the card is byte-identical: same diff, checks, task.
        let tails: Vec<_> = runs
            .iter()
            .zip(&cards)
            .map(|((packet, _, obs), card)| {
                assert_eq!(obs.exposure, EntryPointExposure::Delivered);
                assert!(packet.user_prompt.starts_with(card.as_str()));
                packet.user_prompt[card.len()..].to_owned()
            })
            .collect();
        assert!(tails[0].contains("## Pre-Packed Review Context"));
        assert!(tails[0].contains("-pub fn helper"));
        assert_eq!(tails[0], tails[1]);
        assert_eq!(tails[1], tails[2]);
        let meta = observation_meta(&runs[2].2, &role);
        assert_eq!(meta["strategy"], "independent");
        assert!(runs[1].2.legacy_plan().is_none(), "location-free cards stay out of legacy hits");
        assert!(runs[0].2.legacy_plan().is_some());

        // Lone reviewer under allocation: correctness plus bounded impact summary.
        fx.review_slot = None;
        let (_, _, lone) = fx.assemble(&cfg, &role, "main", content, true, true, Vec::new(), None).await;
        assert_eq!(lone.review_strategy, Some(ReviewStrategy::Correctness));
        assert!(lone.candidate.unwrap().markdown.contains("Also check unchanged consumers of:"));

        // Explicit override wins; allocation off means current.
        let mut pinned = role.clone();
        pinned.review_strategy = Some(ReviewStrategy::Impact);
        let (_, _, obs) = fx.assemble(&cfg, &pinned, "main", content, true, true, Vec::new(), None).await;
        assert_eq!(obs.review_strategy, Some(ReviewStrategy::Impact));
        let off = fx.with_experiment("", 0, 0);
        let (current_packet, _, obs) =
            fx.assemble(&off, &role, "main", content, true, true, Vec::new(), None).await;
        assert_eq!(obs.review_strategy, Some(ReviewStrategy::Current));
        // Workers never get a strategy.
        let mut worker = role.clone();
        worker.role_class = RoleClass::Worker;
        let (_, _, obs) = fx.assemble(&off, &worker, "main", content, true, false, Vec::new(), None).await;
        assert_eq!(obs.review_strategy, None);

        // Review evidence takes the budget first: the card only uses spare room.
        let full = current_packet.user_prompt.len();
        let mut dropped_with_diff = false;
        for max_packet in (full..full * 3).step_by(16) {
            let mut tight = off.clone();
            tight.optimizer.max_packet_chars = max_packet;
            let (packet, _, obs) =
                fx.assemble(&tight, &role, "main", content, true, true, Vec::new(), None).await;
            let has_diff = packet.user_prompt.contains("-pub fn helper");
            if obs.exposure == EntryPointExposure::Delivered {
                assert!(has_diff, "card delivered at the expense of the diff ({max_packet})");
            }
            dropped_with_diff |= obs.exposure == EntryPointExposure::Dropped && has_diff;
        }
        assert!(dropped_with_diff, "some budget should keep the diff and drop the card");
    }


    #[tokio::test]
    async fn entry_point_dispatch_isolated_reviewer_parity_and_unavailable() {
        let fx = DispatchFixture::new().await;
        let role = fx
            .cfg
            .roles
            .iter()
            .find(|role| role.role_class == RoleClass::Reviewer)
            .unwrap()
            .clone();
        let content = "Review the active.rs change.";
        let control_cfg = fx.with_experiment("review-v1", 100, 0);
        let shadow_cfg = fx.with_experiment("review-v1", 0, 100);
        let active_cfg = fx.with_experiment("review-v1", 0, 0);

        let (control_packet, _, control_obs) = fx
            .assemble(&control_cfg, &role, "main", content, true, true, Vec::new(), None)
            .await;
        let (shadow_packet, _, shadow_obs) = fx
            .assemble(&shadow_cfg, &role, "main", content, true, true, Vec::new(), None)
            .await;
        let (active_packet, _, active_obs) = fx
            .assemble(&active_cfg, &role, "main", content, true, true, Vec::new(), None)
            .await;

        assert_eq!(control_packet.user_prompt, shadow_packet.user_prompt);
        assert_eq!(
            control_packet.render_effective_prompt(),
            shadow_packet.render_effective_prompt()
        );
        let rendered_control = control_packet.render_effective_prompt();
        let rendered_shadow = shadow_packet.render_effective_prompt();
        let rendered_active = active_packet.render_effective_prompt();
        let orientation = fx
            .state
            .repo_analysis
            .snapshot(&fx.cfg)
            .unwrap()
            .repo_orientation
            .clone();
        for rendered in [&rendered_control, &rendered_shadow, &rendered_active] {
            assert!(rendered.contains("## Pre-Packed Review Context"));
            assert!(rendered.contains(&orientation));
        }

        assert_eq!(control_obs.arm, EntryPointExperimentArm::Control);
        assert_eq!(control_obs.exposure, EntryPointExposure::Control);
        assert!(control_obs.candidate.is_none());
        assert!(control_obs.legacy_plan().is_none());
        assert_eq!(shadow_obs.arm, EntryPointExperimentArm::Shadow);
        assert_eq!(shadow_obs.exposure, EntryPointExposure::Shadow);
        let shadow_card = shadow_obs.candidate.as_ref().expect("shadow review card");
        assert_eq!(shadow_card.mode, EntryPointMode::ReviewerDiff);
        assert!(!shadow_card.markdown.is_empty());
        assert_eq!(shadow_obs.delivered_chars, 0);
        assert!(shadow_obs.legacy_plan().is_none());
        let shadow_meta = observation_meta(&shadow_obs, &role);
        assert_eq!(shadow_meta["role_class"], "reviewer");
        assert_eq!(shadow_meta["candidate_mode"], "reviewer_diff");
        assert_eq!(shadow_meta["exposure"], "shadow");

        assert_eq!(active_obs.arm, EntryPointExperimentArm::Active);
        assert_eq!(active_obs.exposure, EntryPointExposure::Delivered);
        let active_card = active_obs.candidate.as_ref().expect("active review card");
        assert_eq!(shadow_card.mode, active_card.mode);
        assert_eq!(shadow_card.markdown, active_card.markdown);
        assert_eq!(shadow_card.predicted_files, active_card.predicted_files);
        assert!(active_packet.user_prompt.starts_with(&active_card.markdown));
        assert_eq!(
            active_obs.delivered_chars,
            active_card.markdown.chars().count()
        );
        assert_eq!(
            active_obs
                .legacy_plan()
                .expect("delivered active reviewer feeds legacy telemetry")
                .mode,
            EntryPointMode::ReviewerDiff
        );
        assert!(!control_packet.user_prompt.starts_with(&active_card.markdown));
        assert!(!shadow_packet.user_prompt.starts_with(&active_card.markdown));

        // Without a verifiable local worktree root the reviewer candidate is unavailable.
        let mut role = role.clone();
        role.review_strategy = Some(ReviewStrategy::Impact);
        let (_, _, unavailable) = assemble_and_optimize_packet(
            &fx.state,
            &active_cfg,
            "main",
            &role,
            content,
            &[],
            &SessionMode::Fresh,
            true,
            true,
            None,
            Vec::new(),
            None,
            HashMap::new(),
            None,
            Some(&fx.wt_ctx),
            None,
        )
        .await
        .unwrap();
        assert_eq!(observation_meta(&unavailable, &role)["relations"]["status"], "unavailable");
        assert_eq!(unavailable.arm, EntryPointExperimentArm::Active);
        assert!(unavailable.candidate.is_none());
        assert_eq!(unavailable.exposure, EntryPointExposure::Unavailable);
        assert_eq!(unavailable.delivered_chars, 0);
        assert!(unavailable.legacy_plan().is_none());
    }

    #[tokio::test]
    async fn entry_point_dispatch_active_abstention_is_preserved() {
        let fx = DispatchFixture::new().await;
        let role = fx.cfg.roles[0].clone();
        let content = "Update `active.rs` `live_edition` to handle the edge case.";
        let mut cfg = fx.with_experiment("dispatch-v1", 0, 0);
        cfg.optimizer.entry_points.max_chars = 0;
        let (packet, _, observation) = fx
            .assemble(&cfg, &role, "main", content, true, false, Vec::new(), None)
            .await;
        assert_eq!(observation.arm, EntryPointExperimentArm::Active);
        assert_eq!(observation.exposure, EntryPointExposure::Abstained);
        assert_eq!(observation.delivered_chars, 0);
        let card = observation.candidate.as_ref().expect("abstained candidate");
        assert_eq!(card.mode, EntryPointMode::Abstained);
        assert!(card.markdown.is_empty());
        let meta = observation_meta(&observation, &role);
        assert_eq!(meta["exposure"], "abstained");
        assert_eq!(meta["candidate_mode"], "abstained");
        assert_eq!(meta["candidate_chars"], 0);
        assert_eq!(meta["delivered_chars"], 0);
        assert_eq!(
            observation
                .legacy_plan()
                .expect("genuine active abstention keeps legacy mode")
                .mode,
            EntryPointMode::Abstained
        );
        assert!(!packet.user_prompt.contains("Pointer Card"));
    }
}
