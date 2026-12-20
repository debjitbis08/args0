use crate::state::{
    AppState, DelegationDecision, PendingDelegationAction, PendingDelegationEntry,
    PendingDelegationView,
};
use anyhow::{bail, Result};
use args0_core::config::ProjectConfig;
use args0_core::interaction::{DelegationProposal, DelegationProvenance};
use args0_core::models::{DelegationPolicy, Message, MessageKind, Role, RoleClass, SessionMode};
use args0_core::packet::has_structured_verdict;
use args0_core::parser::parse_tokens;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio::sync::{oneshot, watch};
use uuid::Uuid;

const MAX_AWAIT_RESULT_CHARS: usize = 12_000;
const STRUCTURED_VERDICT_CONTENT_POINTER: &str =
    "(omitted — see structured verdict; call ledger_get for full prose)";

struct PendingDelegationCleanup {
    state: AppState,
    request_id: String,
    parent_run_id: Option<String>,
}

impl Drop for PendingDelegationCleanup {
    fn drop(&mut self) {
        let removed = self
            .state
            .pending_delegations
            .lock()
            .unwrap()
            .remove(&self.request_id)
            .is_some();
        if removed {
            self.state.broadcast_json(&json!({
                "type": "delegation_resolved",
                "request_id": self.request_id,
                "parent_run_id": self.parent_run_id,
                "status": "cancelled",
            }));
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct DelegationProposalPatch {
    #[serde(default)]
    pub target_role: Option<String>,
    #[serde(default)]
    pub instruction: Option<String>,
    #[serde(default)]
    pub refs: Option<Vec<i64>>,
    #[serde(default)]
    pub mode: Option<SessionMode>,
    #[serde(default)]
    pub runner_node: Option<String>,
    #[serde(default)]
    pub tier: Option<args0_core::models::ModelTier>,
    #[serde(default)]
    pub binding_id: Option<String>,
    #[serde(default)]
    pub await_result: Option<bool>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub write_paths: Option<Vec<String>>,
    #[serde(default)]
    pub read_only: Option<bool>,
}

impl DelegationProposalPatch {
    pub fn apply_to(&self, orig: &DelegationProposal) -> DelegationProposal {
        DelegationProposal {
            target_role: self
                .target_role
                .as_deref()
                .map(|s| s.trim().trim_start_matches('@').trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| orig.target_role.clone()),
            instruction: self
                .instruction
                .as_deref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| orig.instruction.clone()),
            refs: self.refs.clone().unwrap_or_else(|| orig.refs.clone()),
            mode: self.mode.clone().or_else(|| orig.mode.clone()),
            runner_node: match &self.runner_node {
                Some(rn) => {
                    let trimmed = rn.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    }
                }
                None => orig.runner_node.clone(),
            },
            tier: self.tier.or(orig.tier),
            binding_id: match &self.binding_id {
                Some(b) => {
                    let trimmed = b.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    }
                }
                None => orig.binding_id.clone(),
            },
            await_result: self.await_result.unwrap_or(orig.await_result),
            reason: self.reason.clone().or_else(|| orig.reason.clone()),
            write_paths: self
                .write_paths
                .clone()
                .unwrap_or_else(|| orig.write_paths.clone()),
            read_only: self.read_only.unwrap_or(orig.read_only),
        }
    }
}

fn effective_delegated_tier(role: &Role, proposal: &DelegationProposal) -> args0_core::models::ModelTier {
    proposal
        .tier
        .or_else(|| {
            proposal.binding_id.as_deref().and_then(|bid| {
                role.effective_bindings()
                    .into_iter()
                    .find(|b| b.id.eq_ignore_ascii_case(bid))
                    .map(|b| b.tier)
            })
        })
        .unwrap_or(role.routing.default_tier)
}

/// Tier of the caller's current binding: the live run if still registered, else the
/// turn's agent message meta (turn-end `args0-delegate` blocks run after the run is gone).
pub(crate) fn caller_binding_tier(
    state: &AppState,
    parent_run_id: &str,
    parent_msg: Option<&Message>,
) -> Option<args0_core::models::ModelTier> {
    if let Some(tier) = state
        .active_runs
        .lock()
        .unwrap()
        .get(parent_run_id)
        .and_then(|r| r.view.tier)
    {
        return Some(tier);
    }
    parent_msg
        .and_then(|m| m.meta.get("tier"))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
}

/// Tier a worker -> worker delegation must not run on: the caller's own tier. Such a
/// handoff is a cold session on an equivalent model that must re-read context the caller
/// already holds. `None` when the guard doesn't apply: cheaper/stronger work is the point,
/// reviewer / fresh targets need isolation, an explicit `binding_id` is a deliberate pin,
/// or the caller tier is unknown / the config opts out.
fn peer_excluded_tier(
    cfg: &ProjectConfig,
    from_role: &Role,
    target_role: &Role,
    proposal: &DelegationProposal,
    caller_tier: Option<args0_core::models::ModelTier>,
) -> Option<args0_core::models::ModelTier> {
    let caller_tier = caller_tier?;
    let exempt = cfg.delegation.allow_peer_delegation
        || from_role.role_class == RoleClass::Reviewer
        || target_role.role_class == RoleClass::Reviewer
        || target_role.default_mode == SessionMode::Fresh
        || proposal
            .binding_id
            .as_deref()
            .is_some_and(|b| !b.trim().is_empty());
    (!exempt).then_some(caller_tier)
}

fn peer_delegation_error(from_role: &Role, target_role: &Role, tier: args0_core::models::ModelTier) -> anyhow::Error {
    let alternatives = match tier {
        args0_core::models::ModelTier::Light => "tier=\"standard\" or tier=\"heavy\" for a stronger model",
        args0_core::models::ModelTier::Standard => {
            "tier=\"light\" for a well-specified mechanical slice, or tier=\"heavy\" for a stronger model"
        }
        args0_core::models::ModelTier::Heavy => "tier=\"light\" or tier=\"standard\" for a cheaper model",
    };
    let tier = tier.as_str();
    anyhow::anyhow!(
        "Peer delegation rejected: @{} is already running on a `{tier}` binding and holds this thread's context; \
         delegating to @{} at the same `{tier}` tier gains neither a cheaper nor a stronger model. \
         Implement it in-thread yourself, or delegate with {alternatives}.",
        from_role.name,
        target_role.name,
    )
}

#[derive(Clone)]
pub struct ValidatedDelegation {
    pub target_role: Role,
    pub effective_mode: SessionMode,
    pub cold_reviewer_enforced: bool,
    pub refs: Vec<i64>,
    pub runner_override: Option<String>,
    pub child_provenance: DelegationProvenance,
    pub proposal: DelegationProposal,
}

#[allow(clippy::too_many_arguments)]
pub fn validate_delegation(
    state: &AppState,
    cfg: &ProjectConfig,
    from_role: &Role,
    parent_provenance: &DelegationProvenance,
    parent_run_id: &str,
    delegated_by_message_id: Option<i64>,
    raw_proposal: &DelegationProposal,
    is_awaiting: bool,
    caller_tier: Option<args0_core::models::ModelTier>,
) -> Result<ValidatedDelegation> {
    if !from_role.can_delegate {
        bail!("Role @{} does not have `can_delegate` enabled", from_role.name);
    }

    let clean_target_name = raw_proposal
        .target_role
        .trim()
        .trim_start_matches('@')
        .trim();
    if clean_target_name.is_empty() {
        bail!("target_role cannot be empty");
    }

    let target_role = cfg
        .roles
        .iter()
        .find(|r| r.name.eq_ignore_ascii_case(clean_target_name))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Unknown target role `@{clean_target_name}`"))?;

    let instruction = raw_proposal.instruction.trim().to_string();
    if instruction.is_empty() {
        bail!("delegation instruction cannot be empty");
    }

    let chain_id = parent_provenance
        .chain_id
        .clone()
        .unwrap_or_else(|| parent_run_id.to_string());
    let next_depth = parent_provenance.delegation_depth + 1;
    if next_depth > cfg.delegation.max_depth {
        bail!(
            "Delegation max depth ({}) exceeded at depth {next_depth}",
            cfg.delegation.max_depth
        );
    }

    let mut ancestors = parent_provenance.ancestor_roles.clone();
    if !ancestors
        .iter()
        .any(|r| r.eq_ignore_ascii_case(&from_role.name))
    {
        ancestors.push(from_role.name.clone());
    }
    if cfg.delegation.detect_cycles
        && ancestors
            .iter()
            .any(|r| r.eq_ignore_ascii_case(&target_role.name))
    {
        let chain_disp = ancestors
            .iter()
            .map(|r| format!("@{r}"))
            .collect::<Vec<_>>()
            .join(" -> ");
        bail!(
            "Delegation cycle detected: {chain_disp} -> @{}",
            target_role.name
        );
    }

    // Cold-reviewer invariant: delegating to a reviewer role or fresh role
    // always starts an isolated cold session with only explicitly cited #ID refs.
    let cold_reviewer_enforced = target_role.role_class == RoleClass::Reviewer
        || target_role.default_mode == SessionMode::Fresh;
    let effective_mode = if cold_reviewer_enforced {
        SessionMode::Fresh
    } else {
        raw_proposal
            .mode
            .clone()
            .unwrap_or_else(|| target_role.default_mode.clone())
    };

    // Synchronous ancestor-await guard (`#895 Minor`):
    // - Warm `Continue` sessions hold `SessionPool::slot(conv, role, binding)` and would
    //   self-deadlock on reentrant await;
    // - Ephemeral `Fresh` sessions are separately rejected here as an intentional acyclic
    //   synchronous call-stack policy (`await_result = false` background queueing remains allowed).
    if is_awaiting
        && ancestors
            .iter()
            .any(|r| r.eq_ignore_ascii_case(&target_role.name))
    {
        bail!(
            "Cannot await delegation to ancestor @{} (would deadlock on its warm session or violate acyclic synchronous call policy); delegate with await_result=false",
            target_role.name
        );
    }

    let (completed_runs, completed_tokens) = state.store.chain_usage_totals(&chain_id)?;
    let in_flight = state.in_flight_chain_runs(&chain_id);
    if cfg.delegation.max_chain_runs > 0
        && completed_runs + in_flight >= cfg.delegation.max_chain_runs
    {
        bail!(
            "Delegation chain run cap ({}) reached (completed={completed_runs}, in_flight={in_flight})",
            cfg.delegation.max_chain_runs
        );
    }
    if let Some(max_tok) = cfg.delegation.max_chain_tokens {
        if max_tok > 0 && completed_tokens >= max_tok {
            bail!(
                "Delegation chain token cap ({max_tok}) reached (used={completed_tokens})"
            );
        }
    }

    let mut refs = raw_proposal.refs.clone();
    for r in parse_tokens(&instruction).refs {
        if !refs.contains(&r) {
            refs.push(r);
        }
    }

    let runner_override = raw_proposal
        .runner_node
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    if raw_proposal.read_only && !raw_proposal.write_paths.is_empty() {
        bail!("Delegation cannot combine `read_only = true` with non-empty `write_paths`");
    }
    let mut normalized_write_paths: Vec<String> = Vec::new();
    for raw_glob in &raw_proposal.write_paths {
        let norm = args0_core::policy::normalize_lease_glob(raw_glob)
            .map_err(|e| anyhow::anyhow!("Invalid write_paths glob `{raw_glob}`: {e}"))?;
        if !normalized_write_paths
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&norm))
        {
            normalized_write_paths.push(norm);
        }
    }
    let effective_node = runner_override
        .as_deref()
        .or(target_role.runner_node.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));
    if effective_node.is_some() && !normalized_write_paths.is_empty() {
        bail!(
            "Scoped `write_paths` leases are only supported on local shared worktrees in v1 (target runner node `{}`)",
            effective_node.unwrap_or("remote")
        );
    }

    // If the parent itself holds a `ScopedWrite` lease, any child `write_paths` on an awaited
    // delegation must stay within (or not overlap an unyielded sibling of) the parent's lease.
    if !parent_provenance.write_paths.is_empty() && !raw_proposal.read_only {
        if is_awaiting && normalized_write_paths.is_empty() {
            bail!(
                "A scoped writer ({:?}) cannot await an unscoped exclusive writer child; pass explicit `write_paths` or `read_only = true`",
                parent_provenance.write_paths
            );
        }
    }

    let effective_tier = effective_delegated_tier(&target_role, raw_proposal);
    if effective_tier == args0_core::models::ModelTier::Light
        && cfg.delegation.max_light_cycles > 0
    {
        let light_cycles = state
            .store
            .chain_light_cycles_for_role(&chain_id, &target_role.name)?;
        if light_cycles >= cfg.delegation.max_light_cycles {
            bail!(
                "Light tier cycle cap ({}) reached for @{} in chain `{}` (used={light_cycles}); escalate to `standard` or `heavy`",
                cfg.delegation.max_light_cycles,
                target_role.name,
                chain_id
            );
        }
    }

    // Reject early when the requested/default tier is the caller's; routing additionally
    // excludes that tier so affinity or tier fallback can't land on it at dispatch.
    let excluded_peer_tier = peer_excluded_tier(cfg, from_role, &target_role, raw_proposal, caller_tier);
    if excluded_peer_tier == Some(effective_tier) {
        return Err(peer_delegation_error(from_role, &target_role, effective_tier));
    }

    let mut child_ancestors = ancestors;
    child_ancestors.push(target_role.name.clone());

    let mut proposal = raw_proposal.clone();
    proposal.target_role = target_role.name.clone();
    proposal.instruction = instruction;
    proposal.refs = refs.clone();
    proposal.mode = Some(effective_mode.clone());
    proposal.runner_node = runner_override.clone();
    proposal.write_paths = normalized_write_paths.clone();

    Ok(ValidatedDelegation {
        target_role,
        effective_mode,
        cold_reviewer_enforced,
        refs,
        runner_override,
        child_provenance: DelegationProvenance {
            chain_id: Some(chain_id),
            parent_run_id: Some(parent_run_id.to_string()),
            delegated_by_message_id,
            delegated_by_role: Some(from_role.name.clone()),
            delegation_depth: next_depth,
            ancestor_roles: child_ancestors,
            requested_tier: proposal.tier,
            explicit_binding_id: proposal.binding_id.clone(),
            excluded_peer_tier,
            write_paths: normalized_write_paths,
            read_only: proposal.read_only,
            ..Default::default()
        },
        proposal,
    })
}

/// Rejects an agent-initiated delegation once the same two roles have delegated to each
/// other `max_role_pair_cycles` times since the last human message in the thread. Counted
/// per conversation (not per chain) because each delivered result starts a fresh chain.
pub(crate) fn check_role_pair_cycles(
    state: &AppState,
    cfg: &ProjectConfig,
    conversation_id: &str,
    from_role: &str,
    target_role: &str,
) -> Result<()> {
    let cap = cfg.delegation.max_role_pair_cycles;
    if cap == 0 {
        return Ok(());
    }
    let used = state
        .store
        .role_pair_delegations_since_human(conversation_id, from_role, target_role)?;
    if used >= cap {
        bail!(
            "Role-pair cycle cap ({cap}) reached between @{from_role} and @{target_role} since the last human message (used={used}). Stop delegating: summarize the outstanding issues and ask the user how to proceed."
        );
    }
    Ok(())
}

pub async fn request_mcp_delegation(
    state: &AppState,
    conversation_id: &str,
    from_role: &Role,
    parent_provenance: &DelegationProvenance,
    parent_run_id: &str,
    proposal: DelegationProposal,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<Value> {
    let cfg = state.config_snapshot();
    let initial_caller_tier = caller_binding_tier(state, parent_run_id, None);
    let mut validated = validate_delegation(
        state,
        &cfg,
        from_role,
        parent_provenance,
        parent_run_id,
        None,
        &proposal,
        proposal.await_result,
        initial_caller_tier,
    )?;
    check_role_pair_cycles(
        state,
        &cfg,
        conversation_id,
        &from_role.name,
        &validated.target_role.name,
    )?;

    let effective_tier = effective_delegated_tier(&validated.target_role, &validated.proposal);
    let scoped_auto_approved = (cfg.delegation.auto_approve_reviews
        && validated.target_role.role_class == RoleClass::Reviewer)
        || cfg.delegation.auto_approve_tiers.contains(&effective_tier);

    if cfg.delegation.policy == DelegationPolicy::ApprovalGated && !scoped_auto_approved {
        let request_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        let view = PendingDelegationView {
            request_id: request_id.clone(),
            conversation_id: conversation_id.to_string(),
            source: "mcp_delegate".into(),
            parent_run_id: Some(parent_run_id.to_string()),
            delegated_by_message_id: None,
            from_role: from_role.name.clone(),
            proposal: validated.proposal.clone(),
            effective_mode: validated.effective_mode.clone(),
            cold_reviewer_enforced: validated.cold_reviewer_enforced,
            delegation_depth: validated.child_provenance.delegation_depth,
            chain_id: validated
                .child_provenance
                .chain_id
                .clone()
                .unwrap_or_else(|| parent_run_id.to_string()),
            created_at: Utc::now().timestamp(),
        };

        state.pending_delegations.lock().unwrap().insert(
            request_id.clone(),
            PendingDelegationEntry {
                view: view.clone(),
                action: PendingDelegationAction::McpAwait(tx),
            },
        );
        let _cleanup = PendingDelegationCleanup {
            state: state.clone(),
            request_id: request_id.clone(),
            parent_run_id: Some(parent_run_id.to_string()),
        };

        state.broadcast_json(&json!({
            "type": "delegation_request",
            "delegation": view,
        }));

        let decision = if *cancel_rx.borrow() {
            DelegationDecision::Rejected {
                reason: Some("Parent run cancelled".into()),
            }
        } else {
            tokio::select! {
                res = rx => res.unwrap_or(DelegationDecision::Rejected {
                    reason: Some("Delegation cancelled".into()),
                }),
                changed = cancel_rx.changed() => {
                    if changed.is_ok() && *cancel_rx.borrow() {
                        DelegationDecision::Rejected {
                            reason: Some("Parent run cancelled".into()),
                        }
                    } else {
                        DelegationDecision::Rejected {
                            reason: Some("Delegation cancelled".into()),
                        }
                    }
                }
            }
        };

        match decision {
            DelegationDecision::Rejected { reason } => {
                return Ok(json!({
                    "status": "rejected",
                    "target_role": validated.target_role.name,
                    "reason": reason.unwrap_or_else(|| "Rejected by user".into()),
                }));
            }
            DelegationDecision::Approved { proposal: edited, tier_overridden } => {
                let latest_cfg = state.config_snapshot();
                validated = validate_delegation(
                    state,
                    &latest_cfg,
                    from_role,
                    parent_provenance,
                    parent_run_id,
                    None,
                    &edited,
                    edited.await_result,
                    if tier_overridden { None } else { initial_caller_tier },
                )?;
            }
        }
    }

    execute_validated_delegation(
        state,
        conversation_id,
        validated,
        "mcp_delegate",
        Some(cancel_rx),
    )
    .await
}

pub async fn execute_validated_delegation(
    state: &AppState,
    conversation_id: &str,
    validated: ValidatedDelegation,
    source: &str,
    cancel_rx: Option<watch::Receiver<bool>>,
) -> Result<Value> {
    let mut inv_meta = HashMap::new();
    if let Some(ref pid) = validated.child_provenance.parent_run_id {
        inv_meta.insert("parent_run_id".into(), Value::String(pid.clone()));
    }
    if let Some(mid) = validated.child_provenance.delegated_by_message_id {
        inv_meta.insert("delegated_by_message_id".into(), Value::from(mid));
    }
    if let Some(ref by_role) = validated.child_provenance.delegated_by_role {
        inv_meta.insert("delegated_by_role".into(), Value::String(by_role.clone()));
    }
    inv_meta.insert(
        "delegation_depth".into(),
        Value::from(validated.child_provenance.delegation_depth as u64),
    );
    if let Some(ref cid) = validated.child_provenance.chain_id {
        inv_meta.insert("chain_id".into(), Value::String(cid.clone()));
    }
    inv_meta.insert(
        "cold_reviewer_enforced".into(),
        Value::Bool(validated.cold_reviewer_enforced),
    );
    inv_meta.insert("delegation_source".into(), Value::String(source.to_string()));
    if let Some(ref reason) = validated.proposal.reason {
        inv_meta.insert("delegation_reason".into(), Value::String(reason.clone()));
    }
    if !validated.child_provenance.write_paths.is_empty() {
        inv_meta.insert(
            "write_paths".into(),
            serde_json::to_value(&validated.child_provenance.write_paths).unwrap_or(Value::Null),
        );
    }
    if validated.child_provenance.read_only {
        inv_meta.insert("read_only".into(), Value::Bool(true));
    }

    // For background writer delegations (`ScopedWrite` or unscoped `ExclusiveWrite`) from a
    // live local parent sharing the same worktree, flush pre-transfer parent edits into
    // `canonical_tree` and either carve `write_paths` or downgrade the parent's remaining turn
    // to `ReadOnly` BEFORE inserting `child_inv` so parallel background children start
    // immediately while same-parent sibling overlaps fail fast (`#887`, `#895 B1`).
    let child_run_id = Uuid::new_v4().to_string();
    let mut exclusive_undo = None;
    let mut carve_guard = None;
    if !validated.proposal.await_result
        && validated.target_role.git_policy != args0_core::models::GitPolicy::Scratch
    {
        if let Some(ref pid) = validated.child_provenance.parent_run_id {
            let cfg_snap = state.config_snapshot();
            let child_scope = validated
                .target_role
                .effective_worktree_scope(cfg_snap.worktree_scope);
            let child_shared_slug = match validated.target_role.git_policy {
                args0_core::models::GitPolicy::WorkspaceRepo => Some("workspace-repo".to_string()),
                args0_core::models::GitPolicy::ReviewGated
                | args0_core::models::GitPolicy::BranchAuto
                    if child_scope == args0_core::models::WorktreeScope::Thread =>
                {
                    Some(args0_acp::worktree::thread_worktree_slug(conversation_id))
                }
                _ => None,
            };
            let child_lease = crate::dispatch::classify_worktree_lease(
                &validated.target_role,
                child_scope,
                &validated.proposal.instruction,
                true,
                &validated.child_provenance,
            );
            let parent_local_wt = {
                let runs = state.active_runs.lock().unwrap();
                runs.get(pid)
                    .filter(|r| r.view.runner_node == "local")
                    .map(|r| r.view.worktree.clone())
            };
            if let Some(slug) = parent_local_wt
                .filter(|s| child_shared_slug.as_deref() == Some(s.as_str()))
            {
                match child_lease {
                    crate::state::WorktreeLeaseKind::ScopedWrite { globs } => {
                        crate::dispatch::flush_owned_baseline_transfer(state, &slug, pid, &globs)
                            .await;
                        state
                            .worktree_locks
                            .carve_for_background_child_run(
                                &slug,
                                pid,
                                Some(&child_run_id),
                                &globs,
                            )
                            .map_err(|e| {
                                anyhow::anyhow!("Cannot delegate overlapping parallel slice: {e}")
                            })?;
                        carve_guard = Some(crate::state::ChildCarveGuard {
                            pool: state.worktree_locks.clone(),
                            child_run_id: child_run_id.clone(),
                            slug,
                        });
                    }
                    crate::state::WorktreeLeaseKind::ExclusiveWrite { .. } => {
                        crate::dispatch::flush_owned_baseline_transfer(state, &slug, pid, &[])
                            .await;
                        let downgraded = state
                            .worktree_locks
                            .handoff_exclusive_to_background_writer(&slug, pid)
                            .map_err(|e| {
                                anyhow::anyhow!("Cannot delegate overlapping parallel slice: {e}")
                            })?;
                        if downgraded {
                            if let Some(run) = state.active_runs.lock().unwrap().get_mut(pid) {
                                run.view.lease_mode = Some("read-only".to_string());
                            }
                            exclusive_undo = Some((slug, pid.clone()));
                        }
                    }
                    crate::state::WorktreeLeaseKind::ReadOnly => {}
                }
            }
        }
    }

    let Some((child_inv, child_incarnation)) = state.store.insert_message_with_incarnation(
        conversation_id,
        MessageKind::Invocation,
        Some(&validated.target_role.name),
        &validated.proposal.instruction,
        &validated.refs,
        None,
        None,
        None,
        &inv_meta,
    )?
    else {
        if let Some((slug, pid)) = exclusive_undo {
            state
                .worktree_locks
                .undo_handoff_exclusive_to_background_writer(&slug, &pid);
            if let Some(run) = state.active_runs.lock().unwrap().get_mut(&pid) {
                run.view.lease_mode = Some("exclusive".to_string());
            }
        }
        return Err(anyhow::anyhow!("conversation `{conversation_id}` no longer exists"));
    };
    state.broadcast_json(&json!({
        "type": "message",
        "message": child_inv,
    }));

    if let Some(ref parent_run_id) = validated.child_provenance.parent_run_id {
        if validated.child_provenance.delegated_by_message_id.is_none() {
            if let Some(run) = state.active_runs.lock().unwrap().get_mut(parent_run_id) {
                run.child_message_ids.push(child_inv.id);
            }
        }
    }

    let requester = RequesterTarget::capture(
        state,
        conversation_id,
        &child_incarnation,
        &validated.child_provenance,
    );

    if validated.proposal.await_result {
        let (parent_wt_slug, parent_is_local) =
            if let Some(ref pid) = validated.child_provenance.parent_run_id {
                let runs = state.active_runs.lock().unwrap();
                if let Some(run) = runs.get(pid) {
                    (
                        Some(run.view.worktree.clone()),
                        run.view.runner_node == "local",
                    )
                } else {
                    (None, false)
                }
            } else {
                (None, false)
            };

        // Pre-transfer flush (`#895 B1`): record any dirty parent edits in `canonical_tree`
        // before yielding ownership so child rollback restores the parent's pre-yield bytes.
        if parent_is_local {
            if let (Some(ref pid), Some(ref slug)) =
                (&validated.child_provenance.parent_run_id, &parent_wt_slug)
            {
                crate::dispatch::flush_owned_baseline_transfer(
                    state,
                    slug,
                    pid,
                    &validated.child_provenance.write_paths,
                )
                .await;
            }
        }

        let yield_guard = if parent_is_local {
            if let (Some(ref pid), Some(ref slug)) =
                (&validated.child_provenance.parent_run_id, &parent_wt_slug)
            {
                state
                    .worktree_locks
                    .yield_for_child_target(slug, pid, &child_run_id)
            } else {
                None
            }
        } else {
            None
        };

        let slice_cap = state
            .config_snapshot()
            .workflow
            .max_parallel_slices_per_thread;
        let slice_permit_yield = validated
            .child_provenance
            .parent_run_id
            .as_deref()
            .and_then(|pid| {
                state
                    .slice_permits
                    .yield_for_awaited_child(conversation_id, pid, slice_cap)
            });

        let child_fut = crate::dispatch::run_role_dispatch_with_incarnation(
            state.clone(),
            conversation_id.to_string(),
            Some(child_incarnation),
            child_inv.id,
            validated.target_role.clone(),
            validated.proposal.instruction.clone(),
            validated.refs.clone(),
            Some(validated.effective_mode.clone()),
            validated.runner_override.clone(),
            validated.child_provenance.clone(),
            Some(child_run_id.clone()),
        );

        // The child runs on its own task so that dropping this future (e.g. the MCP HTTP
        // client timing out and disconnecting) never aborts it mid-turn. Cancel forwarding,
        // worktree-lock resume, and slice-permit resume live in that task too.
        let (result_tx, result_rx) = oneshot::channel();
        let cancel_state = state.clone();
        let cancel_run_id = child_run_id.clone();
        let detached_state = state.clone();
        let detached_parent = validated.child_provenance.parent_run_id.clone();
        let detached_inv_id = child_inv.id;
        let detached_requester = requester.clone();
        tokio::spawn(async move {
            let msg = drive_child_with_parent_cancel(child_fut, cancel_rx, move || {
                cancel_state.cancel_run_or_defer(&cancel_run_id)
            })
            .await;
            if let Some(yg) = yield_guard {
                yg.resume().await;
            }
            if let Some(spy) = slice_permit_yield {
                spy.resume().await;
            }
            if let Err(Some(msg)) = result_tx.send(msg) {
                // Nobody is awaiting any more: link the result like a queued delegation.
                if let Some(parent_rid) = detached_parent {
                    link_detached_child_result(&detached_state, &msg, &parent_rid, detached_inv_id);
                }
                if let Some(target) = detached_requester {
                    notify_requester(&detached_state, target, &msg, detached_inv_id);
                }
            }
        });

        let child_msg = result_rx.await.map_err(|_| {
            anyhow::anyhow!(
                "Delegated run task for @{} ended unexpectedly",
                validated.target_role.name
            )
        })?;

        let Some(msg) = child_msg else {
            bail!(
                "Delegated run for @{} produced no result message",
                validated.target_role.name
            );
        };

        if let Some(ref parent_run_id) = validated.child_provenance.parent_run_id {
            if validated.child_provenance.delegated_by_message_id.is_none() {
                let parent_active = {
                    let mut runs = state.active_runs.lock().unwrap();
                    if let Some(run) = runs.get_mut(parent_run_id) {
                        run.child_message_ids.push(msg.id);
                        run.delegations.push(json!({
                            "target_role": validated.target_role.name,
                            "invocation_id": child_inv.id,
                            "child_message_id": msg.id,
                            "status": "completed",
                            "delegation_depth": validated.child_provenance.delegation_depth,
                            "cold_reviewer_enforced": validated.cold_reviewer_enforced,
                        }));
                        true
                    } else {
                        false
                    }
                };
                // The parent turn ended while we waited (e.g. its MCP call timed out):
                // link the result to the parent's persisted message instead.
                if !parent_active {
                    link_detached_child_result(state, &msg, parent_run_id, child_inv.id);
                }
            }
        }

        // A structured verdict already carries the findings; avoid duplicating prose.
        let content_bounded = if msg.verdict.as_ref().is_some_and(has_structured_verdict) {
            STRUCTURED_VERDICT_CONTENT_POINTER.to_string()
        } else {
            truncate_utf8(&msg.content, MAX_AWAIT_RESULT_CHARS)
        };
        let resolved_binding = msg.meta.get("binding_id").and_then(Value::as_str).map(|bid| {
            json!({
                "binding_id": bid,
                "provider": msg.meta.get("provider"),
                "model": msg.meta.get("model"),
                "tier": msg.meta.get("tier"),
                "family": msg.meta.get("family"),
                "selection_reason": msg.meta.get("selection_reason"),
            })
        });
        let chain_id_for_cycles = validated
            .child_provenance
            .chain_id
            .as_deref()
            .unwrap_or("");
        let cycle_count = if !chain_id_for_cycles.is_empty() {
            state
                .store
                .chain_light_cycles_for_role(chain_id_for_cycles, &validated.target_role.name)
                .unwrap_or(0)
        } else {
            0
        };
        let cfg = state.config_snapshot();
        let checks_summary = if !cfg.checks.is_empty() {
            let wt_slug = msg
                .meta
                .get("worktree")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !wt_slug.is_empty() {
                if let Ok(wt_path) = state.worktrees.resolve_worktree_path(wt_slug) {
                    let view = crate::checks::worktree_checks_view(state, wt_slug, &wt_path).await;
                    Some(serde_json::to_value(view.summary).unwrap_or(Value::Null))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        return Ok(json!({
            "status": "completed",
            "target_role": validated.target_role.name,
            "invocation_id": child_inv.id,
            "child_message_id": msg.id,
            "content": content_bounded,
            "verdict": msg.verdict,
            "diff_summary": msg.diff_blob.as_ref().map(|_| json!({
                "files": msg.meta.get("diff_files"),
                "additions": msg.meta.get("diff_additions"),
                "deletions": msg.meta.get("diff_deletions"),
            })),
            "lease_violations": msg.meta.get("lease_violations"),
            "checks_summary": checks_summary,
            "resolved_binding": resolved_binding,
            "cycle_count": cycle_count,
            "max_light_cycles": cfg.delegation.max_light_cycles,
            "delegation_depth": validated.child_provenance.delegation_depth,
            "cold_reviewer_enforced": validated.cold_reviewer_enforced,
        }));
    }

    if let Some(ref parent_run_id) = validated.child_provenance.parent_run_id {
        if validated.child_provenance.delegated_by_message_id.is_none() {
            let mut runs = state.active_runs.lock().unwrap();
            if let Some(run) = runs.get_mut(parent_run_id) {
                run.delegations.push(json!({
                    "target_role": validated.target_role.name,
                    "invocation_id": child_inv.id,
                    "status": "queued",
                    "delegation_depth": validated.child_provenance.delegation_depth,
                    "cold_reviewer_enforced": validated.cold_reviewer_enforced,
                }));
            }
        }
    }

    let st = state.clone();
    let conv = conversation_id.to_string();
    let role = validated.target_role.clone();
    let instr = validated.proposal.instruction.clone();
    let refs = validated.refs.clone();
    let eff_mode = validated.effective_mode.clone();
    let runner_ov = validated.runner_override.clone();
    let child_prov = validated.child_provenance.clone();
    let inv_id = child_inv.id;
    let parent_run_for_patch = validated.child_provenance.parent_run_id.clone();

    // Created before spawning so the thread stays busy (for the user-message queue) from now on.
    let child_fut = crate::dispatch::run_role_dispatch_with_incarnation(
        st.clone(),
        conv,
        Some(child_incarnation),
        inv_id,
        role,
        instr,
        refs,
        Some(eff_mode),
        runner_ov,
        child_prov,
        Some(child_run_id),
    );
    tokio::spawn(async move {
        let child_res = child_fut.await;
        drop(carve_guard);

        if let (Some(child_msg), Some(parent_rid)) = (child_res.as_ref(), parent_run_for_patch) {
            link_detached_child_result(&st, child_msg, &parent_rid, inv_id);
        }
        if let (Some(child_msg), Some(target)) = (child_res.as_ref(), requester) {
            notify_requester(&st, target, child_msg, inv_id);
        }
    });

    Ok(json!({
        "status": "queued",
        "target_role": validated.target_role.name,
        "invocation_id": child_inv.id,
        "delegation_depth": validated.child_provenance.delegation_depth,
        "cold_reviewer_enforced": validated.cold_reviewer_enforced,
    }))
}

/// Polls a delegated child run while forwarding an explicit parent cancellation to it.
///
/// Only `cancel_tx.send(true)` counts as a cancel. The parent's sender is also dropped
/// when its turn ends normally (its `ActiveRunState` is removed); that closes the channel,
/// and we then simply stop watching instead of cancelling the child.
pub(crate) async fn drive_child_with_parent_cancel<F, C>(
    child_fut: F,
    parent_cancel: Option<watch::Receiver<bool>>,
    cancel_child: C,
) -> F::Output
where
    F: std::future::Future,
    C: FnOnce(),
{
    let Some(mut parent_cancel) = parent_cancel else {
        return child_fut.await;
    };
    tokio::pin!(child_fut);
    let mut cancel_child = Some(cancel_child);
    // Cancelled before we started watching (no change notification would follow).
    if *parent_cancel.borrow_and_update() {
        if let Some(f) = cancel_child.take() {
            f();
        }
    }
    loop {
        tokio::select! {
            out = &mut child_fut => return out,
            changed = parent_cancel.changed(), if cancel_child.is_some() => {
                match changed {
                    Ok(()) if *parent_cancel.borrow() => {
                        if let Some(f) = cancel_child.take() {
                            f();
                        }
                    }
                    Ok(()) => {}
                    // Sender dropped: parent finished normally. Stop watching; don't cancel.
                    Err(_) => {
                        cancel_child = None;
                    }
                }
            }
        }
    }
}

/// Header line identifying a delegated-result follow-up message.
pub const DELEGATION_FOLLOWUP_HEADER: &str = "[args0 delegation result]";

/// Where to deliver a delegated run's result when nobody is awaiting it: the role (and
/// model binding) that requested the delegation, in the same conversation incarnation.
#[derive(Debug, Clone)]
struct RequesterTarget {
    conversation_id: String,
    conversation_incarnation: String,
    role: String,
    binding_id: Option<String>,
}

impl RequesterTarget {
    fn capture(
        state: &AppState,
        conversation_id: &str,
        incarnation: &str,
        prov: &DelegationProvenance,
    ) -> Option<Self> {
        let role = prov.delegated_by_role.clone()?;
        let binding_id = prov
            .parent_run_id
            .as_ref()
            .and_then(|rid| {
                state
                    .active_runs
                    .lock()
                    .unwrap()
                    .get(rid)
                    .and_then(|r| r.view.binding_id.clone())
            })
            .or_else(|| {
                let mid = prov.delegated_by_message_id?;
                let parent = state.store.get_message(mid).ok().flatten()?;
                parent
                    .meta
                    .get("binding_id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            });
        Some(Self {
            conversation_id: conversation_id.to_string(),
            conversation_incarnation: incarnation.to_string(),
            role,
            binding_id,
        })
    }
}

/// Formats a finished delegated run as a follow-up message for the requesting role.
pub(crate) fn format_delegation_followup(child_msg: &Message, invocation_id: i64) -> String {
    let child_role = child_msg.role.as_deref().unwrap_or("unknown");
    let mut out = format!(
        "{DELEGATION_FOLLOWUP_HEADER}\n@{child_role} finished the work you delegated (invocation #{invocation_id}, result #{}).",
        child_msg.id
    );
    if let Some(v) = child_msg.verdict.as_ref() {
        let kind = serde_json::to_value(&v.verdict)
            .ok()
            .and_then(|x| x.as_str().map(str::to_string))
            .unwrap_or_else(|| format!("{:?}", v.verdict));
        out.push_str(&format!(" Verdict: **{kind}**."));
    }
    if let Some(lv) = child_msg
        .meta
        .get("lease_violations")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let items: Vec<&str> = lv.iter().filter_map(Value::as_str).collect();
        if !items.is_empty() {
            out.push_str(&format!(
                " Lease warnings: `{}`.",
                items.join("`, `")
            ));
        }
    }
    out.push_str(&format!(
        " Call `ledger_get` with id {} for full details. Act on the result as appropriate.\n",
        child_msg.id
    ));
    if let Some(v) = child_msg.verdict.as_ref().filter(|v| has_structured_verdict(v)) {
        let raw = serde_json::to_string_pretty(v).unwrap_or_default();
        out.push_str(&format!(
            "\nStructured verdict:\n```json\n{}\n```\n",
            truncate_utf8(&raw, MAX_AWAIT_RESULT_CHARS)
        ));
    } else {
        let body = child_msg.content.trim();
        if !body.is_empty() {
            out.push_str(&format!(
                "\nResult:\n\n{}\n",
                truncate_utf8(body, MAX_AWAIT_RESULT_CHARS)
            ));
        }
    }
    out
}

/// Queues a delegated run's result as a new message to the role that requested it, so the
/// requester picks it up (mid-turn or as a fresh turn) without a human relaying it.
fn notify_requester(state: &AppState, target: RequesterTarget, child_msg: &Message, invocation_id: i64) {
    crate::checks::deliver_followup(
        state,
        crate::checks::CheckFollowup {
            content: format_delegation_followup(child_msg, invocation_id),
            conversation_id: target.conversation_id,
            conversation_incarnation: Some(target.conversation_incarnation),
            role: target.role,
            binding_id: target.binding_id,
            scratch: None,
        },
    );
}

/// Links a child result to its parent when no caller is awaiting it any more: either to
/// the still-running parent turn, or to the parent's persisted message if it has finished.
fn link_detached_child_result(st: &AppState, child_msg: &Message, parent_rid: &str, inv_id: i64) {
    if child_msg.delegated_by_message_id.is_some() {
        return;
    }
    let parent_still_active = {
        let mut runs = st.active_runs.lock().unwrap();
        if let Some(run) = runs.get_mut(parent_rid) {
            run.child_message_ids.push(child_msg.id);
            true
        } else {
            false
        }
    };
    if parent_still_active {
        return;
    }
    if let Ok(Some(inv_loaded)) = st.store.get_message(inv_id) {
        if let Some(parent_mid) = inv_loaded.delegated_by_message_id {
            if let Ok(Some(patched)) = st.store.update_delegated_by_message(child_msg.id, parent_mid)
            {
                st.broadcast_json(&json!({
                    "type": "message_updated",
                    "message": patched,
                }));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn handle_turn_end_delegations(
    state: &AppState,
    cfg: &ProjectConfig,
    conversation_id: &str,
    parent_msg: &Message,
    from_role: &Role,
    parent_run_id: &str,
    parent_provenance: &DelegationProvenance,
    proposals: Vec<DelegationProposal>,
) {
    if proposals.is_empty() {
        return;
    }

    let mut errors: Vec<Value> = Vec::new();
    let mut auto_to_spawn: Vec<ValidatedDelegation> = Vec::new();
    let mut batch_scoped_globs: Vec<String> = Vec::new();

    for raw in proposals {
        let caller_tier = caller_binding_tier(state, parent_run_id, Some(parent_msg));
        match validate_delegation(
            state,
            cfg,
            from_role,
            parent_provenance,
            parent_run_id,
            Some(parent_msg.id),
            &raw,
            false,
            caller_tier,
        )
        .and_then(|v| {
            check_role_pair_cycles(state, cfg, conversation_id, &from_role.name, &v.target_role.name)?;
            if !v.child_provenance.write_paths.is_empty()
                && v.target_role.git_policy != args0_core::models::GitPolicy::Scratch
            {
                if args0_core::policy::lease_sets_overlap(
                    &batch_scoped_globs,
                    &v.child_provenance.write_paths,
                ) {
                    bail!(
                        "Overlapping write_paths {:?} with an earlier sibling delegation in the same turn ({:?}); slice into disjoint paths",
                        v.child_provenance.write_paths,
                        batch_scoped_globs
                    );
                }
                batch_scoped_globs.extend(v.child_provenance.write_paths.iter().cloned());
            }
            Ok(v)
        }) {
            Ok(mut validated) => {
                validated.proposal.await_result = false;
                if cfg.delegation.policy == DelegationPolicy::Auto {
                    auto_to_spawn.push(validated);
                } else {
                    let request_id = Uuid::new_v4().to_string();
                    let view = PendingDelegationView {
                        request_id: request_id.clone(),
                        conversation_id: conversation_id.to_string(),
                        source: "turn_end_block".into(),
                        parent_run_id: Some(parent_run_id.to_string()),
                        delegated_by_message_id: Some(parent_msg.id),
                        from_role: from_role.name.clone(),
                        proposal: validated.proposal.clone(),
                        effective_mode: validated.effective_mode.clone(),
                        cold_reviewer_enforced: validated.cold_reviewer_enforced,
                        delegation_depth: validated.child_provenance.delegation_depth,
                        chain_id: validated
                            .child_provenance
                            .chain_id
                            .clone()
                            .unwrap_or_else(|| parent_run_id.to_string()),
                        created_at: Utc::now().timestamp(),
                    };
                    state.pending_delegations.lock().unwrap().insert(
                        request_id.clone(),
                        PendingDelegationEntry {
                            view: view.clone(),
                            action: PendingDelegationAction::TurnEndSpawn {
                                caller_tier,
                                from_role: from_role.clone(),
                                provenance: parent_provenance.clone(),
                            },
                        },
                    );
                    state.broadcast_json(&json!({
                        "type": "delegation_request",
                        "delegation": view,
                    }));
                }
            }
            Err(err) => {
                errors.push(json!({
                    "target_role": raw.target_role,
                    "error": err.to_string(),
                }));
            }
        }
    }

    if !errors.is_empty() {
        let mut patch = HashMap::new();
        patch.insert("delegation_errors".into(), Value::Array(errors));
        if let Ok(Some(updated)) = state.store.merge_message_meta(parent_msg.id, &patch) {
            state.broadcast_json(&json!({
                "type": "message_updated",
                "message": updated,
            }));
        }
    }

    for validated in auto_to_spawn {
        let st = state.clone();
        let conv = conversation_id.to_string();
        let parent_id = parent_msg.id;
        // Keep the child's role marked busy across the spawn without blocking unrelated roles.
        let busy = crate::dispatch::ThreadBusyGuard::enter_background(
            state,
            conversation_id,
            &validated.target_role.name,
        );
        tokio::spawn(async move {
            let _busy = busy;
            if let Err(err) =
                execute_validated_delegation(&st, &conv, validated, "turn_end_block", None).await
            {
                tracing::warn!(parent_message_id = parent_id, error = %err, "Auto turn-end delegation failed");
            }
        });
    }
}

fn patch_overrides_peer_tier(patch: Option<&DelegationProposalPatch>, orig: &DelegationProposal) -> bool {
    patch.is_some_and(|p| {
        (p.tier.is_some() && p.tier != orig.tier)
            || p.binding_id.as_deref().is_some_and(|id| !id.trim().is_empty())
    })
}

pub async fn resolve_pending_delegation(
    state: &AppState,
    request_id: &str,
    approve: bool,
    patch: Option<DelegationProposalPatch>,
    reason: Option<String>,
) -> Result<Value> {
    let entry = state
        .pending_delegations
        .lock()
        .unwrap()
        .remove(request_id)
        .ok_or_else(|| anyhow::anyhow!("Pending delegation `{request_id}` not found"))?;

    let view = entry.view;
    let tier_overridden = patch_overrides_peer_tier(patch.as_ref(), &view.proposal);
    match entry.action {
        PendingDelegationAction::McpAwait(tx) => {
            let decision = if approve {
                let merged = match patch {
                    Some(ref p) => p.apply_to(&view.proposal),
                    None => view.proposal.clone(),
                };
                DelegationDecision::Approved { proposal: merged, tier_overridden }
            } else {
                DelegationDecision::Rejected {
                    reason: reason.clone(),
                }
            };
            let status_str = if approve { "approved" } else { "rejected" };
            let _ = tx.send(decision);
            state.broadcast_json(&json!({
                "type": "delegation_resolved",
                "request_id": request_id,
                "parent_run_id": view.parent_run_id,
                "delegated_by_message_id": view.delegated_by_message_id,
                "status": status_str,
            }));
            Ok(json!({
                "request_id": request_id,
                "status": status_str,
            }))
        }
        PendingDelegationAction::TurnEndSpawn {
            caller_tier,
            from_role,
            provenance,
        } => {
            if !approve {
                if let Some(parent_mid) = view.delegated_by_message_id {
                    append_parent_delegation_record(
                        state,
                        parent_mid,
                        json!({
                            "request_id": request_id,
                            "target_role": view.proposal.target_role,
                            "status": "rejected",
                            "reason": reason,
                        }),
                    );
                }
                state.broadcast_json(&json!({
                    "type": "delegation_resolved",
                    "request_id": request_id,
                    "parent_run_id": view.parent_run_id,
                    "delegated_by_message_id": view.delegated_by_message_id,
                    "status": "rejected",
                }));
                return Ok(json!({
                    "request_id": request_id,
                    "status": "rejected",
                }));
            }

            let merged = match patch {
                Some(ref p) => p.apply_to(&view.proposal),
                None => view.proposal.clone(),
            };
            let cfg = state.config_snapshot();
            let parent_run_id = view
                .parent_run_id
                .clone()
                .unwrap_or_else(|| request_id.to_string());
            let mut validated = validate_delegation(
                state,
                &cfg,
                &from_role,
                &provenance,
                &parent_run_id,
                view.delegated_by_message_id,
                &merged,
                false,
                if tier_overridden { None } else { caller_tier },
            )?;
            validated.proposal.await_result = false;

            let exec_res = execute_validated_delegation(
                state,
                &view.conversation_id,
                validated,
                "turn_end_block",
                None,
            )
            .await?;

            if let Some(parent_mid) = view.delegated_by_message_id {
                let mut rec = exec_res.clone();
                if let Some(obj) = rec.as_object_mut() {
                    obj.insert("request_id".into(), Value::String(request_id.to_string()));
                    obj.insert("status".into(), Value::String("approved".into()));
                }
                append_parent_delegation_record(state, parent_mid, rec);
            }

            state.broadcast_json(&json!({
                "type": "delegation_resolved",
                "request_id": request_id,
                "parent_run_id": view.parent_run_id,
                "delegated_by_message_id": view.delegated_by_message_id,
                "status": "approved",
            }));
            Ok(exec_res)
        }
    }
}

fn append_parent_delegation_record(state: &AppState, parent_message_id: i64, record: Value) {
    let Ok(Some(msg)) = state.store.get_message(parent_message_id) else {
        return;
    };
    let mut list = msg
        .meta
        .get("delegations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    list.push(record);
    let mut patch = HashMap::new();
    patch.insert("delegations".into(), Value::Array(list));
    if let Ok(Some(updated)) = state.store.merge_message_meta(parent_message_id, &patch) {
        state.broadcast_json(&json!({
            "type": "message_updated",
            "message": updated,
        }));
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if max_bytes == 0 || s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n... [truncated; {} bytes total]",
        &s[..end],
        s.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use args0_core::models::{AcpProvider, ModelTier, RoleModelBinding, RoleRoutingPolicy};
    use args0_store::blobs::BlobStore;
    use args0_store::db::{Store, TokenLedgerEntry};
    use args0_acp::worktree::WorktreeManager;

    #[test]
    fn role_pair_cycle_cap_counts_both_directions_and_resets_on_human_message() {
        let root = std::env::temp_dir().join(format!("args0-del-pair-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(root.join("state.db")).unwrap();
        let blobs = BlobStore::open(root.join("blobs")).unwrap();
        let wt = WorktreeManager::new(&root, root.join("wt"));
        let mut cfg = ProjectConfig::default_for_profile(&root, args0_core::models::WorkspaceProfile::Dev);
        cfg.delegation.max_role_pair_cycles = 3;
        let state = AppState::new(root.clone(), cfg.clone(), store, blobs, wt);
        let conv = state.store.create_conversation(Some("pair-thread"), "Pair").unwrap().id;

        let invoke = |role: &str, by: Option<&str>, content: &str| {
            let mut meta = HashMap::new();
            if let Some(by) = by {
                meta.insert("delegated_by_role".into(), json!(by));
            }
            state
                .store
                .insert_message(&conv, MessageKind::Invocation, Some(role), content, &[], None, None, None, &meta)
                .unwrap();
        };
        let check = |cfg: &ProjectConfig, from: &str, to: &str| check_role_pair_cycles(&state, cfg, &conv, from, to);

        invoke("Coder", None, "@Coder fix the bug");
        invoke("Reviewer", Some("Coder"), "review #1");
        // An args0 follow-up is not a human message and must not reset the budget.
        invoke("Coder", None, "[args0 delegation result]\n@Reviewer finished ...");
        invoke("Coder", Some("Reviewer"), "please fix findings");
        assert!(check(&cfg, "Coder", "Reviewer").is_ok());
        invoke("Reviewer", Some("Coder"), "review #2");

        // Three delegations between the pair (either direction): the next one is refused.
        let err = check(&cfg, "Coder", "Reviewer").unwrap_err().to_string();
        assert!(err.contains("Role-pair cycle cap (3)"), "{err}");
        assert!(err.contains("ask the user"), "{err}");
        assert!(check(&cfg, "reviewer", "coder").is_err(), "case-insensitive, both directions");
        // Other pairs keep their own budget.
        assert!(check(&cfg, "Planner", "Coder").is_ok());
        // 0 disables the cap.
        let mut off = cfg.clone();
        off.delegation.max_role_pair_cycles = 0;
        assert!(check(&off, "Coder", "Reviewer").is_ok());

        // A new human message resets the budget.
        invoke("Coder", None, "@Coder ok, one more round");
        assert!(check(&cfg, "Coder", "Reviewer").is_ok());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn queued_delegation_result_is_delivered_to_requesting_role() {
        let root = std::env::temp_dir().join(format!("args0-del-notify-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(root.join("state.db")).unwrap();
        let blobs = BlobStore::open(root.join("blobs")).unwrap();
        let wt = WorktreeManager::new(&root, root.join("wt"));
        let cfg = ProjectConfig::default_for_profile(&root, args0_core::models::WorkspaceProfile::Dev);
        let state = AppState::new(root.clone(), cfg, store, blobs, wt);
        let conv = state.store.create_conversation(Some("notify-thread"), "Notify").unwrap();

        let delivered: std::sync::Arc<std::sync::Mutex<Vec<crate::checks::CheckFollowup>>> =
            Default::default();
        {
            let sink = std::sync::Arc::clone(&delivered);
            *state.checks.followup_hook.lock().unwrap() = Some(Box::new(
                move |f: &crate::checks::CheckFollowup| sink.lock().unwrap().push(f.clone()),
            ));
        }

        // Requesting Coder turn has already ended: binding comes from its persisted message.
        let mut parent_meta = HashMap::new();
        parent_meta.insert("binding_id".into(), json!("coder-binding"));
        let (parent, incarnation) = state
            .store
            .insert_message_with_incarnation(
                &conv.id, MessageKind::Result, Some("Coder"), "asked for review", &[], None, None,
                None, &parent_meta,
            )
            .unwrap()
            .unwrap();
        let prov = DelegationProvenance {
            parent_run_id: Some("gone-run".into()),
            delegated_by_message_id: Some(parent.id),
            delegated_by_role: Some("Coder".into()),
            ..Default::default()
        };
        let target = RequesterTarget::capture(&state, &conv.id, &incarnation, &prov).unwrap();
        assert_eq!(target.binding_id.as_deref(), Some("coder-binding"));

        let review = state
            .store
            .insert_message(
                &conv.id, MessageKind::Result, Some("Reviewer"), "LGTM, one nit in foo.rs", &[],
                None, None, None, &HashMap::new(),
            )
            .unwrap();
        notify_requester(&state, target, &review, 42);

        let got = delivered.lock().unwrap();
        assert_eq!(got.len(), 1);
        let f = &got[0];
        assert_eq!(f.role, "Coder");
        assert_eq!(f.binding_id.as_deref(), Some("coder-binding"));
        assert_eq!(f.conversation_id, conv.id);
        assert_eq!(f.conversation_incarnation.as_deref(), Some(incarnation.as_str()));
        assert!(f.content.starts_with(DELEGATION_FOLLOWUP_HEADER), "{}", f.content);
        assert!(f.content.contains("@Reviewer finished"), "{}", f.content);
        assert!(f.content.contains("invocation #42"), "{}", f.content);
        assert!(f.content.contains(&format!("result #{}", review.id)), "{}", f.content);
        assert!(f.content.contains("LGTM, one nit in foo.rs"), "{}", f.content);
        drop(got);

        // Without a requesting role (no delegation provenance) nothing is targeted.
        assert!(RequesterTarget::capture(&state, &conv.id, &incarnation, &DelegationProvenance::default())
            .is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn validate_delegation_enforces_max_light_cycles_and_advises_escalation() {
        let root = std::env::temp_dir().join(format!("args0-del-cycles-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(root.join("state.db")).unwrap();
        let blobs = BlobStore::open(root.join("blobs")).unwrap();
        let wt = WorktreeManager::new(&root, root.join("wt"));
        let mut cfg = ProjectConfig::default_for_profile(&root, args0_core::models::WorkspaceProfile::Dev);
        cfg.delegation.max_light_cycles = 2;
        if let Some(coder) = cfg.roles.iter_mut().find(|r| r.name == "Coder") {
            coder.routing = RoleRoutingPolicy {
                default_tier: ModelTier::Light,
                ..Default::default()
            };
            coder.models = vec![RoleModelBinding {
                id: "hydrogen".into(),
                provider: AcpProvider::Agy,
                model: Some("gemini-4-hydrogen".into()),
                thinking_level: None,
                agent_mode: None,
                acp_config: HashMap::new(),
                tier: ModelTier::Light,
                family: None,
                quota_pool: None,
                runner_node: None,
                priority: 0,
                enabled: true,
                description: None,
            }];
        }
        let state = AppState::new(root.clone(), cfg.clone(), store, blobs, wt);

        for _ in 0..2 {
            state
                .store
                .insert_token_ledger(&TokenLedgerEntry {
                    conversation_id: "main".into(),
                    role: "Coder".into(),
                    provider: "agy".into(),
                    session_mode: "fresh".into(),
                    chain_id: Some("chain-1".into()),
                    tier: Some("light".into()),
                    ..Default::default()
                })
                .unwrap();
        }

        let planner = cfg.roles.iter().find(|r| r.name == "Planner").unwrap().clone();
        let parent_prov = DelegationProvenance {
            chain_id: Some("chain-1".into()),
            ..Default::default()
        };
        let prop = DelegationProposal {
            target_role: "Coder".into(),
            instruction: "Retry light".into(),
            refs: Vec::new(),
            mode: None,
            runner_node: None,
            tier: Some(ModelTier::Light),
            binding_id: None,
            await_result: false,
            reason: None,
            write_paths: Vec::new(),
            read_only: false,
        };
        let err = validate_delegation(&state, &cfg, &planner, &parent_prov, "run-p", None, &prop, false, None)
            .err()
            .unwrap();
        assert!(err.to_string().contains("Light tier cycle cap"), "{err}");

        // Escalating to `standard` bypasses the light cycle cap.
        let mut std_prop = prop;
        std_prop.tier = Some(ModelTier::Standard);
        let ok = validate_delegation(&state, &cfg, &planner, &parent_prov, "run-p", None, &std_prop, false, None).unwrap();
        assert_eq!(ok.child_provenance.requested_tier, Some(ModelTier::Standard));

        let _ = std::fs::remove_dir_all(&root);
    }
    #[tokio::test]
    async fn validate_delegation_rejects_same_tier_worker_handoff() {
        let root = std::env::temp_dir().join(format!("args0-del-peer-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(root.join("state.db")).unwrap();
        let blobs = BlobStore::open(root.join("blobs")).unwrap();
        let wt = WorktreeManager::new(&root, root.join("wt"));
        let mut cfg = ProjectConfig::default_for_profile(&root, args0_core::models::WorkspaceProfile::Dev);
        cfg.delegation.max_light_cycles = 0;
        let state = AppState::new(root.clone(), cfg.clone(), store, blobs, wt);
        let planner = cfg.roles.iter().find(|r| r.name == "Planner").unwrap().clone();
        let prov = DelegationProvenance::default();
        let mut prop = DelegationProposal {
            target_role: "Coder".into(),
            instruction: "Implement the spec".into(),
            refs: Vec::new(),
            mode: None,
            runner_node: None,
            tier: Some(ModelTier::Standard),
            binding_id: None,
            await_result: true,
            reason: None,
            write_paths: Vec::new(),
            read_only: false,
        };
        let run = |cfg: &ProjectConfig, prop: &DelegationProposal, caller: Option<ModelTier>| {
            validate_delegation(&state, cfg, &planner, &prov, "run-p", None, prop, false, caller)
        };

        // Standard Planner -> standard Coder: rejected with in-thread guidance.
        let err = run(&cfg, &prop, Some(ModelTier::Standard)).err().unwrap().to_string();
        assert!(err.contains("Peer delegation rejected"), "{err}");
        assert!(err.contains("in-thread"), "{err}");

        // Tier omitted falls back to the target's default tier (standard): still a peer.
        prop.tier = None;
        assert!(run(&cfg, &prop, Some(ModelTier::Standard)).is_err());

        // Cheaper or stronger tier is allowed, and routing is told to keep off the
        // caller's tier so affinity / tier fallback can't land there at dispatch.
        prop.tier = Some(ModelTier::Light);
        let ok = run(&cfg, &prop, Some(ModelTier::Standard)).unwrap();
        assert_eq!(ok.child_provenance.excluded_peer_tier, Some(ModelTier::Standard));
        for (edit, overridden) in [
            (None, false),
            (Some(json!({"instruction":"edited"})), false),
            (Some(json!({"tier":"light"})), false),
            (Some(json!({"tier":"standard"})), true),
            (Some(json!({"binding_id":"custom"})), true),
        ] {
            let patch: Option<DelegationProposalPatch> = edit.map(|e| serde_json::from_value(e).unwrap());
            let view = PendingDelegationView {
                request_id: "pending".into(),
                conversation_id: "main".into(),
                source: "mcp".into(),
                parent_run_id: Some("run-p".into()),
                delegated_by_message_id: None,
                from_role: planner.name.clone(),
                proposal: prop.clone(),
                effective_mode: SessionMode::Continue,
                cold_reviewer_enforced: false,
                delegation_depth: 1,
                chain_id: "run-p".into(),
                created_at: 0,
            };
            let (tx, rx) = oneshot::channel();
            state.pending_delegations.lock().unwrap().insert("pending".into(), PendingDelegationEntry {
                view: view.clone(),
                action: PendingDelegationAction::McpAwait(tx),
            });
            resolve_pending_delegation(&state, "pending", true, patch.clone(), None).await.unwrap();
            let DelegationDecision::Approved { proposal, tier_overridden } = rx.await.unwrap() else {
                panic!("expected approval");
            };
            assert_eq!(tier_overridden, overridden);
            let approved = run(&cfg, &proposal, (!tier_overridden).then_some(ModelTier::Standard)).unwrap();
            assert_eq!(approved.child_provenance.excluded_peer_tier, (!overridden).then_some(ModelTier::Standard));

            if !overridden {
                // Revalidation must still reject a peer on the turn-end path.
                state.pending_delegations.lock().unwrap().insert("pending".into(), PendingDelegationEntry {
                    view,
                    action: PendingDelegationAction::TurnEndSpawn {
                        caller_tier: Some(ModelTier::Light),
                        from_role: planner.clone(),
                        provenance: prov.clone(),
                    },
                });
                let error = resolve_pending_delegation(&state, "pending", true, patch, None).await.unwrap_err();
                assert!(error.to_string().contains("Peer delegation rejected"), "{error}");
            }
        }
        prop.tier = Some(ModelTier::Heavy);
        assert!(run(&cfg, &prop, Some(ModelTier::Standard)).is_ok());

        // Explicit binding pin, unknown caller tier, and config opt-out are allowed.
        prop.tier = Some(ModelTier::Standard);
        prop.binding_id = Some("opus".into());
        let ok = run(&cfg, &prop, Some(ModelTier::Standard)).unwrap();
        assert_eq!(ok.child_provenance.excluded_peer_tier, None);
        prop.binding_id = None;
        assert!(run(&cfg, &prop, None).is_ok());
        let mut open_cfg = cfg.clone();
        open_cfg.delegation.allow_peer_delegation = true;
        assert!(run(&open_cfg, &prop, Some(ModelTier::Standard)).is_ok());

        // Reviews keep cold-session isolation at any tier.
        let review = DelegationProposal {
            target_role: "Reviewer".into(),
            ..prop.clone()
        };
        assert!(run(&cfg, &review, Some(ModelTier::Standard)).is_ok());

        // Awaiting any delegation back to an ancestor deadlocks on its session slot, in
        // Fresh mode as well as Continue (Fresh resets every slot of the role first).
        let mut no_cycles = open_cfg.clone();
        no_cycles.delegation.detect_cycles = false;
        let ancestor_prov = DelegationProvenance {
            ancestor_roles: vec!["Coder".into()],
            ..Default::default()
        };
        for mode in [SessionMode::Fresh, SessionMode::Continue] {
            let p = DelegationProposal {
                mode: Some(mode.clone()),
                ..prop.clone()
            };
            let err = validate_delegation(&state, &no_cycles, &planner, &ancestor_prov, "run-p", None, &p, true, None)
                .err()
                .unwrap_or_else(|| panic!("awaited {mode:?} ancestor delegation must be rejected"))
                .to_string();
            assert!(err.contains("would deadlock"), "{err}");
            // Not awaiting is fine: the child simply queues behind the ancestor.
            assert!(validate_delegation(&state, &no_cycles, &planner, &ancestor_prov, "run-p", None, &p, false, None).is_ok());
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
