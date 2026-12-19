use crate::repo_index::RepoAnalysisManager;
use crate::backup::BackupManager;
use crate::checks::CheckManager;
use crate::kernel::KernelManager;
use crate::mcp::McpBridgeHub;
use crate::runner::RunnerManager;
use crate::services::ServiceManager;
use args0_acp::client::{
    binary_exists, probe_availability, resolve_effective_command, unix_now_ms, AcpAvailability,
    AcpSession, PermissionDecision, PermissionOption, ProviderCatalog, ProviderQuota, QuotaPool,
};
use args0_acp::registry::{RegistryIndex, DEFAULT_REGISTRY_URL};
use args0_acp::worktree::WorktreeManager;
use args0_core::config::{
    expand_tilde, external_data_dir, global_agents_dir, project_id, ProjectConfig,
};
use args0_core::interaction::{
    DelegationProposal, DelegationProvenance, QaInteractionRecord, QuestionPrompt, QuestionResponse,
};
use args0_core::models::{AcpProvider, Role, SessionMode, TokenUsage};
use args0_store::artifacts::ArtifactCas;
use args0_store::blobs::BlobStore;
use args0_store::db::Store;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, Weak};
use tokio::sync::{broadcast, oneshot, watch, Mutex as AsyncMutex, Notify};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallState {
    pub tool_call_id: String,
    pub title: String,
    pub kind: Option<String>,
    pub status: String,
    pub input: Value,
    pub output: Value,
    /// Unix epoch ms when the tool call was first observed.
    #[serde(default)]
    pub started_at_ms: Option<i64>,
    /// Unix epoch ms when the tool call reached a terminal status.
    #[serde(default)]
    pub finished_at_ms: Option<i64>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    /// Length of the run's streamed text (in UTF-16 code units, matching JS string
    /// indexing) when the call was first observed; lets the UI interleave text and tool
    /// calls in arrival order. Absent on calls recorded before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_offset: Option<usize>,
}

/// A tool call that outlasted the provider prompt-cache lifetime, so the agent's next
/// request after it resumed against a cold cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColdResume {
    pub tool_call_id: String,
    pub title: String,
    pub duration_ms: u64,
    pub est_prefill_tokens: u64,
}

fn default_local_node() -> String {
    "local".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveRunView {
    pub run_id: String,
    pub conversation_id: String,
    pub invocation_id: i64,
    pub role: String,
    pub provider: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub thinking_level: Option<String>,
    #[serde(default)]
    pub agent_mode: Option<String>,
    pub session_mode: SessionMode,
    pub worktree: String,
    #[serde(default = "default_local_node")]
    pub runner_node: String,
    pub status: String,
    pub text: String,
    pub thinking: String,
    pub tool_calls: Vec<ToolCallState>,
    pub usage: Option<TokenUsage>,
    #[serde(default)]
    pub parent_run_id: Option<String>,
    #[serde(default)]
    pub delegated_by_message_id: Option<i64>,
    #[serde(default)]
    pub delegated_by_role: Option<String>,
    #[serde(default)]
    pub delegation_depth: usize,
    #[serde(default)]
    pub chain_id: Option<String>,
    #[serde(default)]
    pub cold_reviewer_enforced: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<args0_core::models::ModelTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routing_warnings: Vec<String>,
    /// Tool calls that ran longer than the provider cache lifetime (ADR: long tool calls).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cold_resumes: Vec<ColdResume>,
    /// Mid-turn Q&A interactions answered or cancelled while this run is in flight.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub qa_interactions: Vec<QaInteractionRecord>,
    /// Unix epoch ms of the most recent `Usage` event in this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_usage_at_ms: Option<i64>,
    /// Provider prompt-cache lifetime in ms (0 = unknown); lets the UI render cache warmth.
    #[serde(default)]
    pub cache_ttl_ms: i64,
    /// `last_input_tokens` of the live session this turn resumed from (prefill fallback).
    #[serde(default, skip_serializing)]
    pub prior_input_tokens: u64,
    pub started_at: i64,
}

pub struct ActiveRunState {
    pub view: ActiveRunView,
    pub cancel_tx: watch::Sender<bool>,
    pub delegations: Vec<Value>,
    pub child_message_ids: Vec<i64>,
    pub before_tree: Option<String>,
    /// Commits made during this turn via the MCP `git_commit` tool.
    pub git_commits: Vec<Value>,
    pub escalation_request: Option<args0_core::interaction::EscalationRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingPermissionView {
    pub request_id: String,
    pub run_id: String,
    pub conversation_id: String,
    pub role: String,
    pub tool_call: Value,
    pub options: Vec<PermissionOption>,
}

pub struct PendingPermissionEntry {
    pub view: PendingPermissionView,
    pub tx: oneshot::Sender<PermissionDecision>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingQuestionView {
    pub request_id: String,
    pub run_id: String,
    pub conversation_id: String,
    pub role: String,
    pub source: String,
    pub prompt: QuestionPrompt,
    pub created_at: i64,
}

/// A turn-end `args0-question` block that still awaits the user's answer. Only the result
/// messages posted since the thread's latest human invocation count, so a thread stops
/// showing it once the user answers or moves on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnEndQuestionView {
    pub conversation_id: String,
    pub message_id: i64,
    pub role: Option<String>,
    pub question_ids: Vec<String>,
    pub created_at: i64,
}

pub struct PendingQuestionEntry {
    pub view: PendingQuestionView,
    pub tx: oneshot::Sender<QuestionResponse>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingDelegationView {
    pub request_id: String,
    pub conversation_id: String,
    pub source: String,
    pub parent_run_id: Option<String>,
    pub delegated_by_message_id: Option<i64>,
    pub from_role: String,
    pub proposal: DelegationProposal,
    pub effective_mode: SessionMode,
    pub cold_reviewer_enforced: bool,
    pub delegation_depth: usize,
    pub chain_id: String,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub enum DelegationDecision {
    Approved { proposal: DelegationProposal, tier_overridden: bool },
    Rejected { reason: Option<String> },
}

pub enum PendingDelegationAction {
    McpAwait(oneshot::Sender<DelegationDecision>),
    TurnEndSpawn {
        caller_tier: Option<args0_core::models::ModelTier>,
        from_role: Role,
        provenance: DelegationProvenance,
    },
}

pub struct PendingDelegationEntry {
    pub view: PendingDelegationView,
    pub action: PendingDelegationAction,
}

pub struct LiveSessionEntry {
    pub conversation_incarnation: String,
    pub session: AcpSession,
    pub binding_id: String,
    pub provider: String,
    pub config_signature: String,
    /// The ACP command this session was spawned with. A warm session is only reused when
    /// the turn resolves to the same command (user-layer changes can alter it without
    /// changing `config_signature`).
    pub command: args0_core::config::AcpCommandSpec,
    pub worktree_path: PathBuf,
    pub sent_ref_hashes: HashMap<i64, String>,
    pub last_cache_prefix_hash: Option<String>,
    pub mcp_session_token: Option<String>,
    pub kernel_enabled: bool,
    pub artifacts_enabled: bool,
    pub last_used_at_ms: i64,
    pub last_turn_finished_at_ms: i64,
    pub last_input_tokens: u64,
    #[allow(dead_code)]
    pub last_cached_tokens: u64,
    pub turn_count: u32,
    #[allow(dead_code)]
    pub current_thinking_level: Option<String>,
    pub last_turn_stepped_down: bool,
    pub last_slice_id: Option<String>,
    /// Set at turn end under `long_tool_call_action = "rotate"`: the next turn starts from
    /// a compact handoff instead of reusing this session.
    pub pending_long_tool_rotation: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WarmBindingInfo {
    pub binding_id: String,
    pub provider: String,
    pub last_used_at_ms: i64,
    pub last_turn_finished_at_ms: i64,
    pub last_input_tokens: u64,
    pub turn_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_slice_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionWarmthInfo {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_id: Option<String>,
    pub provider: String,
    pub cache_status: String,
    pub cache_expires_at_ms: Option<i64>,
    pub last_input_tokens: u64,
    pub turn_count: u32,
    pub will_auto_rotate: bool,
    pub current_thinking_level: Option<String>,
}

fn normalize_binding_key(binding_id: &str) -> String {
    let trimmed = binding_id.trim();
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_ascii_lowercase()
    }
}

#[derive(Default)]
pub struct SessionPool {
    remote_warm: Mutex<HashMap<(String, String, String, String), WarmBindingInfo>>,
    slots: Mutex<HashMap<(String, String, String), Arc<AsyncMutex<Option<LiveSessionEntry>>>>>,
    mcp: Mutex<Option<Weak<McpBridgeHub>>>,
}

impl SessionPool {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_mcp(mcp: Weak<McpBridgeHub>) -> Self {
        Self {
            remote_warm: Mutex::default(),
            slots: Mutex::new(HashMap::new()),
            mcp: Mutex::new(Some(mcp)),
        }
    }

    fn unregister_entry_mcp(&self, live: &LiveSessionEntry) {
        if let Some(ref token) = live.mcp_session_token {
            if let Some(hub) = self.mcp.lock().unwrap().as_ref().and_then(Weak::upgrade) {
                hub.unregister_session(token);
            }
        }
    }

    pub fn slot(
        &self,
        conversation_id: &str,
        role: &str,
        binding_id: &str,
    ) -> Arc<AsyncMutex<Option<LiveSessionEntry>>> {
        let key = (
            conversation_id.to_string(),
            role.to_ascii_lowercase(),
            normalize_binding_key(binding_id),
        );
        let mut map = self.slots.lock().unwrap();
        map.entry(key)
            .or_insert_with(|| Arc::new(AsyncMutex::new(None)))
            .clone()
    }

    pub async fn reset_session(&self, conversation_id: &str, role: &str, binding_id: Option<&str>) {
        self.clear_remote_warm_binding(conversation_id, None, role, binding_id);
        if let Some(bid) = binding_id {
            let slot = self.slot(conversation_id, role, bid);
            let entry = {
                let mut guard = slot.lock().await;
                guard.take()
            };
            if let Some(mut live) = entry {
                self.unregister_entry_mcp(&live);
                live.session.close_session().await;
                let _ = live.session.shutdown().await;
            }
            return;
        }
        let role_key = role.to_ascii_lowercase();
        let matching_slots: Vec<Arc<AsyncMutex<Option<LiveSessionEntry>>>> = {
            let map = self.slots.lock().unwrap();
            map.iter()
                .filter(|((cid, r, _), _)| cid == conversation_id && r == &role_key)
                .map(|(_, slot)| Arc::clone(slot))
                .collect()
        };
        for slot in matching_slots {
            let entry = {
                let mut guard = slot.lock().await;
                guard.take()
            };
            if let Some(mut live) = entry {
                self.unregister_entry_mcp(&live);
                live.session.close_session().await;
                let _ = live.session.shutdown().await;
            }
        }
    }

    pub async fn reset_conversation_sessions(&self, id: &str, role: Option<&str>, binding: Option<&str>) {
        self.reset_matching_sessions(id, role, binding, false).await;
    }

    pub async fn reset_conversation_incarnation(&self, id: &str, incarnation: &str) {
        self.remote_warm.lock().unwrap().retain(|(cid, inc, _, _), _| {
            cid != id || inc != incarnation
        });
        let matching_slots: Vec<_> = self.slots.lock().unwrap().iter()
            .filter(|((cid, _, _), _)| cid == id)
            .map(|(_, slot)| Arc::clone(slot))
            .collect();
        for slot in matching_slots {
            let entry = {
                let mut guard = slot.lock().await;
                if guard.as_ref().is_some_and(|live| live.conversation_incarnation == incarnation) {
                    guard.take()
                } else {
                    None
                }
            };
            if let Some(mut live) = entry {
                self.unregister_entry_mcp(&live);
                live.session.close_session().await;
                let _ = live.session.shutdown().await;
            }
        }
    }

    pub async fn reset_all_incarnations(&self, id: &str, role: Option<&str>, binding: Option<&str>) {
        self.reset_matching_sessions(id, role, binding, true).await;
    }

    async fn reset_matching_sessions(&self, id: &str, role: Option<&str>, binding: Option<&str>, all: bool) {
        let prefix = format!("{id}#");
        let matches = |cid: &str, name: &str, bid: &str| {
            (cid == id || (all && cid.starts_with(&prefix)))
                && role.is_none_or(|r| r.eq_ignore_ascii_case(name))
                && binding.is_none_or(|b| normalize_binding_key(b) == *bid)
        };
        self.remote_warm.lock().unwrap().retain(|(cid, _, name, bid), _| !matches(cid, name, bid));
        let keys: Vec<_> = self.slots.lock().unwrap().keys()
            .filter(|(cid, name, bid)| matches(cid, name, bid)).cloned().collect();
        for (cid, name, bid) in keys {
            self.reset_session(&cid, &name, Some(&bid)).await;
        }
    }

    pub async fn reset_all_sessions_for_role(&self, role: &str) {
        self.remote_warm.lock().unwrap().retain(|(_, _, r, _), _| !r.eq_ignore_ascii_case(role));
        let role_key = role.to_ascii_lowercase();
        let matching_slots: Vec<Arc<AsyncMutex<Option<LiveSessionEntry>>>> = {
            let map = self.slots.lock().unwrap();
            map.iter()
                .filter(|((_, r, _), _)| r == &role_key)
                .map(|(_, slot)| Arc::clone(slot))
                .collect()
        };
        for slot in matching_slots {
            let entry = {
                let mut guard = slot.lock().await;
                guard.take()
            };
            if let Some(mut live) = entry {
                self.unregister_entry_mcp(&live);
                live.session.close_session().await;
                let _ = live.session.shutdown().await;
            }
        }
    }

    pub async fn reset_all_sessions_for_role_binding(&self, role: &str, binding_id: &str) {
        let role_key = role.to_ascii_lowercase();
        let binding_key = normalize_binding_key(binding_id);
        self.remote_warm.lock().unwrap().retain(|(_, _, r, b), _| r != &role_key || b != &binding_key);
        let matching_slots: Vec<Arc<AsyncMutex<Option<LiveSessionEntry>>>> = {
            let map = self.slots.lock().unwrap();
            map.iter()
                .filter(|((_, r, b), _)| r == &role_key && b == &binding_key)
                .map(|(_, slot)| Arc::clone(slot))
                .collect()
        };
        for slot in matching_slots {
            let entry = {
                let mut guard = slot.lock().await;
                guard.take()
            };
            if let Some(mut live) = entry {
                self.unregister_entry_mcp(&live);
                live.session.close_session().await;
                let _ = live.session.shutdown().await;
            }
        }
    }

    pub fn record_remote_warm_binding(
        &self,
        conversation_id: &str,
        incarnation: &str,
        role: &str,
        info: WarmBindingInfo,
    ) {
        let key = (
            conversation_id.to_owned(),
            incarnation.to_owned(),
            role.to_ascii_lowercase(),
            normalize_binding_key(&info.binding_id),
        );
        self.remote_warm.lock().unwrap().insert(key, info);
    }

    pub fn clear_remote_warm_binding(
        &self,
        conversation_id: &str,
        incarnation: Option<&str>,
        role: &str,
        binding_id: Option<&str>,
    ) {
        let binding = binding_id.map(normalize_binding_key);
        self.remote_warm.lock().unwrap().retain(|(cid, inc, name, bid), _| {
            cid != conversation_id
                || incarnation.is_some_and(|expected| expected != inc)
                || !name.eq_ignore_ascii_case(role)
                || binding.as_ref().is_some_and(|b| b != bid)
        });
    }

    pub fn warm_bindings_for_role(
        &self,
        conversation_id: &str,
        incarnation: Option<&str>,
        role: &str,
    ) -> Vec<WarmBindingInfo> {
        let role_key = role.to_ascii_lowercase();
        let matching: Vec<(String, Arc<AsyncMutex<Option<LiveSessionEntry>>>)> = {
            let map = self.slots.lock().unwrap();
            map.iter()
                .filter(|((cid, r, _), _)| cid == conversation_id && r == &role_key)
                .map(|((_, _, b), slot)| (b.clone(), Arc::clone(slot)))
                .collect()
        };
        let mut out = Vec::new();
        for (_binding_lower, slot) in matching {
            if let Ok(mut guard) = slot.try_lock() {
                let Some(live) = guard.as_mut() else {
                    continue;
                };
                if incarnation.is_some_and(|inc| inc != live.conversation_incarnation)
                    || !live.session.is_alive()
                {
                    continue;
                }
                out.push(WarmBindingInfo {
                    binding_id: live.binding_id.clone(),
                    provider: live.provider.clone(),
                    last_used_at_ms: live.last_used_at_ms,
                    last_turn_finished_at_ms: live.last_turn_finished_at_ms,
                    last_input_tokens: live.last_input_tokens,
                    turn_count: live.turn_count,
                    last_slice_id: live.last_slice_id.clone(),
                });
            }
        }
        out.extend(self.remote_warm.lock().unwrap().iter()
            .filter(|((cid, inc, name, _), _)| {
                cid == conversation_id && name == &role_key && incarnation.is_none_or(|expected| expected == inc)
            })
            .map(|(_, info)| info.clone()));
        out.sort_by(|a, b| b.last_used_at_ms.cmp(&a.last_used_at_ms));
        let mut seen = std::collections::HashSet::new();
        out.retain(|info| seen.insert(normalize_binding_key(&info.binding_id)));
        out
    }

    pub async fn reset_all_sessions(&self) {
        self.remote_warm.lock().unwrap().clear();
        let all_slots: Vec<Arc<AsyncMutex<Option<LiveSessionEntry>>>> = {
            let map = self.slots.lock().unwrap();
            map.values().map(Arc::clone).collect()
        };
        for slot in all_slots {
            let entry = {
                let mut guard = slot.lock().await;
                guard.take()
            };
            if let Some(mut live) = entry {
                self.unregister_entry_mcp(&live);
                live.session.close_session().await;
                let _ = live.session.shutdown().await;
            }
        }
    }

    pub async fn reset_sessions_for_worktree(&self, wt_path: &Path) {
        let canon_target = wt_path.canonicalize().ok();
        let all_slots: Vec<Arc<AsyncMutex<Option<LiveSessionEntry>>>> = {
            let map = self.slots.lock().unwrap();
            map.values().map(Arc::clone).collect()
        };
        for slot in all_slots {
            let entry = {
                let mut guard = slot.lock().await;
                let matches = guard.as_ref().is_some_and(|live| {
                    live.worktree_path == wt_path
                        || canon_target.as_ref().is_some_and(|ct| {
                            live.worktree_path.canonicalize().ok().as_ref() == Some(ct)
                        })
                });
                if matches {
                    guard.take()
                } else {
                    None
                }
            };
            if let Some(mut live) = entry {
                self.unregister_entry_mcp(&live);
                live.session.close_session().await;
                let _ = live.session.shutdown().await;
            }
        }
    }

    pub fn session_warmth_for_conversation(
        &self,
        conversation_id: &str,
        cfg: &ProjectConfig,
        now_ms: i64,
    ) -> Vec<SessionWarmthInfo> {
        let matching: Vec<(String, String, Arc<AsyncMutex<Option<LiveSessionEntry>>>)> = {
            let map = self.slots.lock().unwrap();
            map.iter()
                .filter(|((cid, _, _), _)| cid == conversation_id)
                .map(|((_, role_lower, binding_lower), slot)| {
                    (role_lower.clone(), binding_lower.clone(), Arc::clone(slot))
                })
                .collect()
        };
        let sess_cfg = &cfg.optimizer.session;
        let mut out = Vec::new();
        for (role_lower, binding_lower, slot) in matching {
            let role_obj = cfg
                .roles
                .iter()
                .find(|r| r.name.eq_ignore_ascii_case(&role_lower));
            let role_name = role_obj
                .map(|r| r.name.clone())
                .unwrap_or_else(|| role_lower.clone());
            let provider = role_obj
                .and_then(|r| {
                    r.effective_bindings()
                        .into_iter()
                        .find(|b| b.id.eq_ignore_ascii_case(&binding_lower))
                        .map(|b| b.provider.as_str().to_string())
                })
                .or_else(|| role_obj.map(|r| r.provider.as_str().to_string()))
                .unwrap_or_default();
            if let Ok(mut guard) = slot.try_lock() {
                let Some(live) = guard.as_mut() else {
                    continue;
                };
                if !live.session.is_alive() {
                    continue;
                }
                let ttl_ms = sess_cfg.cache_ttl_ms(&provider);
                let (cache_status, cache_expires_at_ms, is_cold) =
                    if live.last_turn_finished_at_ms > 0 {
                        let exp = live.last_turn_finished_at_ms.saturating_add(ttl_ms);
                        if now_ms <= exp {
                            ("warm".to_string(), Some(exp), false)
                        } else {
                            ("cold".to_string(), Some(exp), true)
                        }
                    } else {
                        ("unknown".to_string(), None, false)
                    };
                let will_auto_rotate = (sess_cfg.max_session_context_tokens > 0
                    && live.last_input_tokens >= sess_cfg.max_session_context_tokens)
                    || (is_cold
                        && sess_cfg.cold_cache_action
                            == args0_core::config::ColdCacheAction::AutoRotate
                        && live.last_input_tokens >= sess_cfg.cold_cache_prefill_threshold_tokens);
                out.push(SessionWarmthInfo {
                    role: role_name,
                    binding_id: Some(live.binding_id.clone()),
                    provider,
                    cache_status,
                    cache_expires_at_ms,
                    last_input_tokens: live.last_input_tokens,
                    turn_count: live.turn_count,
                    will_auto_rotate,
                    current_thinking_level: live.current_thinking_level.clone(),
                });
            }
        }
        out.sort_by(|a, b| {
            a.role
                .cmp(&b.role)
                .then_with(|| a.binding_id.cmp(&b.binding_id))
        });
        out
    }
}

#[derive(Default)]
struct WorktreeLockSlot {
    /// Exclusive holders (reentrant parent -> child stack).
    stack: Vec<String>,
    top_paused: bool,
    /// Concurrent shared holders (non-scratch runs sharing a thread worktree).
    shared: Vec<String>,
}

#[derive(Default)]
struct WorktreeLockEntry {
    inner: Mutex<WorktreeLockSlot>,
    notify: Notify,
    /// Serializes worktree creation/hydration without blocking concurrent turns.
    prepare: Arc<tokio::sync::Mutex<()>>,
}

/// Per-worktree lock pool supporting both exclusive (reentrant-to-child) locks for
/// scratch/destructive operations and shared locks for concurrent roles in a thread
/// worktree.
#[derive(Default)]
pub struct WorktreeLockPool {
    entries: Mutex<HashMap<String, Arc<WorktreeLockEntry>>>,
}

pub struct WorktreeLockGuard {
    entry: Arc<WorktreeLockEntry>,
    run_id: String,
    shared: bool,
}

impl Drop for WorktreeLockGuard {
    fn drop(&mut self) {
        let mut slot = self.entry.inner.lock().unwrap();
        if self.shared {
            if let Some(pos) = slot.shared.iter().rposition(|id| id == &self.run_id) {
                slot.shared.remove(pos);
            }
        } else if slot.stack.last().map(String::as_str) == Some(self.run_id.as_str()) {
            slot.stack.pop();
            slot.top_paused = !slot.stack.is_empty();
        } else if let Some(pos) = slot.stack.iter().rposition(|id| id == &self.run_id) {
            slot.stack.remove(pos);
        }
        self.entry.notify.notify_waiters();
    }
}

pub struct WorktreeYieldGuard {
    entry: Arc<WorktreeLockEntry>,
    parent_run_id: String,
    resumed: bool,
}

impl WorktreeYieldGuard {
    pub async fn resume(mut self) {
        loop {
            let notified = self.entry.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut slot = self.entry.inner.lock().unwrap();
                if slot.stack.last().map(String::as_str) == Some(self.parent_run_id.as_str()) {
                    slot.top_paused = false;
                    self.resumed = true;
                    return;
                }
                if !slot.stack.iter().any(|id| id == &self.parent_run_id) {
                    self.resumed = true;
                    return;
                }
            }
            notified.await;
        }
    }
}

impl Drop for WorktreeYieldGuard {
    fn drop(&mut self) {
        if self.resumed {
            return;
        }
        let mut slot = self.entry.inner.lock().unwrap();
        if slot.stack.last().map(String::as_str) == Some(self.parent_run_id.as_str()) {
            slot.top_paused = false;
            self.entry.notify.notify_waiters();
        }
    }
}

impl WorktreeLockPool {
    fn entry(&self, slug: &str) -> Arc<WorktreeLockEntry> {
        let mut map = self.entries.lock().unwrap();
        map.entry(slug.to_string())
            .or_insert_with(|| Arc::new(WorktreeLockEntry::default()))
            .clone()
    }

    pub async fn acquire(
        &self,
        slug: &str,
        run_id: &str,
        parent_run_id: Option<&str>,
    ) -> WorktreeLockGuard {
        let entry = self.entry(slug);
        loop {
            let notified = entry.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut slot = entry.inner.lock().unwrap();
                let eligible = if !slot.shared.is_empty() {
                    false
                } else if slot.stack.is_empty() {
                    true
                } else if slot.top_paused {
                    parent_run_id
                        .is_some_and(|pid| slot.stack.last().map(String::as_str) == Some(pid))
                } else {
                    false
                };
                if eligible {
                    slot.stack.push(run_id.to_string());
                    slot.top_paused = false;
                    return WorktreeLockGuard {
                        entry: Arc::clone(&entry),
                        run_id: run_id.to_string(),
                        shared: false,
                    };
                }
            }
            notified.await;
        }
    }

    /// Acquires shared access to `slug` so multiple roles (e.g. a delegating Planner and
    /// its background Coder child) can run concurrently in the same thread worktree without
    /// blocking each other, while still tracking active use for cleanup/promotion guards.
    pub async fn acquire_shared(&self, slug: &str, run_id: &str) -> WorktreeLockGuard {
        let entry = self.entry(slug);
        loop {
            let notified = entry.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut slot = entry.inner.lock().unwrap();
                if slot.stack.is_empty() {
                    slot.shared.push(run_id.to_string());
                    return WorktreeLockGuard {
                        entry: Arc::clone(&entry),
                        run_id: run_id.to_string(),
                        shared: true,
                    };
                }
            }
            notified.await;
        }
    }

    /// Serializes worktree directory creation and hydration for `slug` without blocking
    /// concurrent turns once the worktree exists.
    pub async fn prepare_lock(&self, slug: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let entry = self.entry(slug);
        Arc::clone(&entry.prepare).lock_owned().await
    }

    pub fn yield_for_child(&self, slug: &str, parent_run_id: &str) -> Option<WorktreeYieldGuard> {
        let entry = self.entry(slug);
        let mut slot = entry.inner.lock().unwrap();
        if slot.stack.last().map(String::as_str) == Some(parent_run_id) {
            slot.top_paused = true;
            entry.notify.notify_waiters();
            Some(WorktreeYieldGuard {
                entry: Arc::clone(&entry),
                parent_run_id: parent_run_id.to_string(),
                resumed: false,
            })
        } else {
            None
        }
    }

    pub fn is_locked(&self, slug: &str) -> bool {
        self.active_holder_count(slug) > 0
    }

    pub fn active_holder_count(&self, slug: &str) -> usize {
        let entry = {
            let map = self.entries.lock().unwrap();
            map.get(slug).cloned()
        };
        entry.map_or(0, |e| {
            let slot = e.inner.lock().unwrap();
            slot.stack.len() + slot.shared.len()
        })
    }
}

#[derive(Clone)]
pub struct HubServices {
    pub project_root: PathBuf,
    pub data_dir: PathBuf,
    pub config: Arc<RwLock<ProjectConfig>>,
    pub store: Store,
    pub blobs: BlobStore,
    pub worktrees: WorktreeManager,
    pub provider_catalogs: Arc<Mutex<HashMap<String, ProviderCatalog>>>,
    pub provider_quotas: Arc<Mutex<HashMap<String, ProviderQuota>>>,
    pub binding_cooldowns: Arc<Mutex<HashMap<String, i64>>>,
    pub agents_dir: PathBuf,
    pub registry_url: String,
    pub registry_cache: Arc<Mutex<Option<(RegistryIndex, bool, Option<String>)>>>,
    pub tx: broadcast::Sender<String>,
    pub sessions: Arc<SessionPool>,
    pub worktree_locks: Arc<WorktreeLockPool>,
    pub active_runs: Arc<Mutex<HashMap<String, ActiveRunState>>>,
    pub pending_permissions: Arc<Mutex<HashMap<String, PendingPermissionEntry>>>,
    pub pending_questions: Arc<Mutex<HashMap<String, PendingQuestionEntry>>>,
    pub pending_delegations: Arc<Mutex<HashMap<String, PendingDelegationEntry>>>,
    pub kernel: Arc<KernelManager>,
    pub backups: Arc<BackupManager>,
    pub repo_analysis: Arc<RepoAnalysisManager>,
    pub runners: Arc<RunnerManager>,
    pub checks: Arc<CheckManager>,
    pub thread_queue: Arc<crate::thread_queue::ThreadQueue>,
    /// Cancels requested for runs that haven't registered in `active_runs` yet.
    pub pending_cancels: Arc<Mutex<std::collections::HashSet<String>>>,
    pub services: Arc<ServiceManager>,
    pub api_token: Arc<String>,
    pub allowed_origins: Arc<Vec<String>>,
    pub mcp_weak: Weak<McpBridgeHub>,
}

impl HubServices {
    pub fn upgrade_app_state(&self) -> Option<AppState> {
        let mcp = self.mcp_weak.upgrade()?;
        Some(AppState {
            project_root: self.project_root.clone(),
            data_dir: self.data_dir.clone(),
            config: Arc::clone(&self.config),
            store: self.store.clone(),
            blobs: self.blobs.clone(),
            worktrees: self.worktrees.clone(),
            provider_catalogs: Arc::clone(&self.provider_catalogs),
            provider_quotas: Arc::clone(&self.provider_quotas),
            binding_cooldowns: Arc::clone(&self.binding_cooldowns),
            agents_dir: self.agents_dir.clone(),
            registry_url: self.registry_url.clone(),
            registry_cache: Arc::clone(&self.registry_cache),
            tx: self.tx.clone(),
            sessions: Arc::clone(&self.sessions),
            worktree_locks: Arc::clone(&self.worktree_locks),
            active_runs: Arc::clone(&self.active_runs),
            pending_permissions: Arc::clone(&self.pending_permissions),
            pending_questions: Arc::clone(&self.pending_questions),
            pending_delegations: Arc::clone(&self.pending_delegations),
            kernel: Arc::clone(&self.kernel),
            backups: Arc::clone(&self.backups),
            repo_analysis: Arc::clone(&self.repo_analysis),
            runners: Arc::clone(&self.runners),
            checks: Arc::clone(&self.checks),
            thread_queue: Arc::clone(&self.thread_queue),
            pending_cancels: Arc::clone(&self.pending_cancels),
            services: Arc::clone(&self.services),
            api_token: Arc::clone(&self.api_token),
            allowed_origins: Arc::clone(&self.allowed_origins),
            mcp,
        })
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn generate_api_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

#[derive(Clone)]
pub struct AppState {
    pub project_root: PathBuf,
    pub data_dir: PathBuf,
    pub config: Arc<RwLock<ProjectConfig>>,
    pub store: Store,
    pub blobs: BlobStore,
    pub worktrees: WorktreeManager,
    pub provider_catalogs: Arc<Mutex<HashMap<String, ProviderCatalog>>>,
    pub provider_quotas: Arc<Mutex<HashMap<String, ProviderQuota>>>,
    pub binding_cooldowns: Arc<Mutex<HashMap<String, i64>>>,
    pub agents_dir: PathBuf,
    pub registry_url: String,
    pub registry_cache: Arc<Mutex<Option<(RegistryIndex, bool, Option<String>)>>>,
    pub tx: broadcast::Sender<String>,
    pub sessions: Arc<SessionPool>,
    pub worktree_locks: Arc<WorktreeLockPool>,
    pub active_runs: Arc<Mutex<HashMap<String, ActiveRunState>>>,
    pub pending_permissions: Arc<Mutex<HashMap<String, PendingPermissionEntry>>>,
    pub pending_questions: Arc<Mutex<HashMap<String, PendingQuestionEntry>>>,
    pub pending_delegations: Arc<Mutex<HashMap<String, PendingDelegationEntry>>>,
    pub kernel: Arc<KernelManager>,
    pub backups: Arc<BackupManager>,
    pub repo_analysis: Arc<RepoAnalysisManager>,
    pub runners: Arc<RunnerManager>,
    pub checks: Arc<CheckManager>,
    pub thread_queue: Arc<crate::thread_queue::ThreadQueue>,
    /// Cancels requested for runs that haven't registered in `active_runs` yet.
    pub pending_cancels: Arc<Mutex<std::collections::HashSet<String>>>,
    pub services: Arc<ServiceManager>,
    pub api_token: Arc<String>,
    pub allowed_origins: Arc<Vec<String>>,
    pub mcp: Arc<McpBridgeHub>,
}

impl AppState {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(
        project_root: PathBuf,
        config: ProjectConfig,
        store: Store,
        blobs: BlobStore,
        worktrees: WorktreeManager,
    ) -> Self {
        Self::new_with_security(
            project_root,
            config,
            store,
            blobs,
            worktrees,
            generate_api_token(),
            Vec::new(),
        )
    }

    pub fn new_with_security(
        project_root: PathBuf,
        config: ProjectConfig,
        store: Store,
        blobs: BlobStore,
        worktrees: WorktreeManager,
        api_token: String,
        allowed_origins: Vec<String>,
    ) -> Self {
        let data_dir = store
            .db_path()
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| external_data_dir(&project_root));
        let acp_status = probe_availability(&config.acp);
        let claude_prog = resolve_effective_command(&config.acp, &AcpProvider::ClaudeCode)
            .map(|s| s.program)
            .unwrap_or_else(|| config.acp.claude_code.program.clone());

        let mut catalogs = HashMap::new();
        catalogs.insert(
            "agy".to_string(),
            ProviderCatalog::unprobed("agy", &config.acp.agy.program, acp_status.agy),
        );
        catalogs.insert(
            "claude-code".to_string(),
            ProviderCatalog::unprobed("claude-code", &claude_prog, acp_status.claude_code),
        );
        catalogs.insert(
            "codex".to_string(),
            ProviderCatalog::unprobed("codex", &config.acp.codex.program, acp_status.codex),
        );
        for (name, spec) in &config.acp.custom {
            catalogs.insert(
                name.clone(),
                ProviderCatalog::unprobed(name, &spec.program, binary_exists(&spec.program)),
            );
        }

        let mut quotas = HashMap::new();
        quotas.insert(
            "agy".to_string(),
            ProviderQuota::initial("agy", acp_status.agy),
        );
        quotas.insert(
            "claude-code".to_string(),
            ProviderQuota::initial("claude-code", acp_status.claude_code),
        );
        quotas.insert(
            "codex".to_string(),
            ProviderQuota::initial("codex", acp_status.codex),
        );
        for (name, spec) in &config.acp.custom {
            quotas.insert(
                name.clone(),
                ProviderQuota::initial(name, binary_exists(&spec.program)),
            );
        }

        let runners = Arc::new(RunnerManager::new(
            config.project_name.clone(),
            &config.runners,
        ));
        let (tx, _) = broadcast::channel::<String>(1024);
        let mcp = McpBridgeHub::new_hub();
        let sessions = Arc::new(SessionPool::with_mcp(Arc::downgrade(&mcp)));
        let worktree_locks = Arc::new(WorktreeLockPool::default());
        let api_token = Arc::new(api_token);
        let allowed_origins = Arc::new(allowed_origins);
        let services = Arc::new(ServiceManager::new(project_id(&project_root)));
        let repo_analysis = Arc::new(RepoAnalysisManager::new(&project_root, &data_dir, &config));
        let state = Self {
            project_root,
            data_dir,
            config: register_open_config(config, &sessions),
            store,
            blobs,
            worktrees,
            provider_catalogs: Arc::new(Mutex::new(catalogs)),
            provider_quotas: Arc::new(Mutex::new(quotas)),
            binding_cooldowns: Arc::new(Mutex::new(HashMap::new())),
            agents_dir: global_agents_dir(),
            registry_url: DEFAULT_REGISTRY_URL.to_string(),
            registry_cache: Arc::new(Mutex::new(None)),
            tx,
            sessions,
            worktree_locks,
            active_runs: Arc::new(Mutex::new(HashMap::new())),
            pending_permissions: Arc::new(Mutex::new(HashMap::new())),
            pending_questions: Arc::new(Mutex::new(HashMap::new())),
            pending_delegations: Arc::new(Mutex::new(HashMap::new())),
            kernel: Arc::new(KernelManager::new()),
            backups: Arc::new(BackupManager::new()),
            repo_analysis,
            runners,
            checks: Arc::new(CheckManager::new()),
            thread_queue: Arc::new(crate::thread_queue::ThreadQueue::default()),
            pending_cancels: Arc::new(Mutex::new(std::collections::HashSet::new())),
            services,
            api_token: Arc::clone(&api_token),
            allowed_origins: Arc::clone(&allowed_origins),
            mcp,
        };
        let services = HubServices {
            project_root: state.project_root.clone(),
            data_dir: state.data_dir.clone(),
            config: Arc::clone(&state.config),
            store: state.store.clone(),
            blobs: state.blobs.clone(),
            worktrees: state.worktrees.clone(),
            provider_catalogs: Arc::clone(&state.provider_catalogs),
            provider_quotas: Arc::clone(&state.provider_quotas),
            binding_cooldowns: Arc::clone(&state.binding_cooldowns),
            agents_dir: state.agents_dir.clone(),
            registry_url: state.registry_url.clone(),
            registry_cache: Arc::clone(&state.registry_cache),
            tx: state.tx.clone(),
            sessions: Arc::clone(&state.sessions),
            worktree_locks: Arc::clone(&state.worktree_locks),
            active_runs: Arc::clone(&state.active_runs),
            pending_permissions: Arc::clone(&state.pending_permissions),
            pending_questions: Arc::clone(&state.pending_questions),
            pending_delegations: Arc::clone(&state.pending_delegations),
            kernel: Arc::clone(&state.kernel),
            backups: Arc::clone(&state.backups),
            repo_analysis: Arc::clone(&state.repo_analysis),
            runners: Arc::clone(&state.runners),
            checks: Arc::clone(&state.checks),
            thread_queue: Arc::clone(&state.thread_queue),
            pending_cancels: Arc::clone(&state.pending_cancels),
            services: Arc::clone(&state.services),
            api_token,
            allowed_origins,
            mcp_weak: Arc::downgrade(&state.mcp),
        };
        state.mcp.attach_hub_services(services);
        state
    }

    pub fn api_token(&self) -> &str {
        self.api_token.as_str()
    }

    pub fn artifact_cas_dir(&self) -> PathBuf {
        let cfg = self.config_snapshot();
        cfg.artifacts
            .cas_dir
            .as_deref()
            .map(expand_tilde)
            .unwrap_or_else(|| self.data_dir.join("artifacts"))
    }

    pub fn artifact_cas(&self) -> anyhow::Result<ArtifactCas> {
        ArtifactCas::open(self.artifact_cas_dir())
    }

    pub fn backup_target_dir(&self) -> PathBuf {
        let cfg = self.config_snapshot();
        cfg.backup
            .target_dir
            .as_deref()
            .map(expand_tilde)
            .unwrap_or_else(|| self.data_dir.join("backups"))
    }

    pub fn config_snapshot(&self) -> ProjectConfig {
        self.config.read().unwrap().clone()
    }

    pub fn acp_availability(&self) -> AcpAvailability {
        probe_availability(&self.config_snapshot().acp)
    }

    pub fn set_catalog(&self, catalog: ProviderCatalog) {
        let mut map = self.provider_catalogs.lock().unwrap();
        map.insert(catalog.provider.clone(), catalog);
    }

    pub fn remove_catalog(&self, provider: &str) {
        let mut map = self.provider_catalogs.lock().unwrap();
        map.remove(provider);
    }

    pub fn snapshot_catalogs(&self) -> Vec<ProviderCatalog> {
        let map = self.provider_catalogs.lock().unwrap();
        let mut out = Vec::new();
        for key in ["agy", "claude-code", "codex"] {
            if let Some(c) = map.get(key) {
                out.push(c.clone());
            }
        }
        let mut custom_keys: Vec<&String> = map
            .keys()
            .filter(|k| !matches!(k.as_str(), "agy" | "claude-code" | "codex"))
            .collect();
        custom_keys.sort();
        for key in custom_keys {
            if let Some(c) = map.get(key) {
                out.push(c.clone());
            }
        }
        out
    }

    pub fn set_quota(&self, quota: ProviderQuota) {
        let mut map = self.provider_quotas.lock().unwrap();
        map.insert(quota.provider.clone(), quota);
    }

    pub fn remove_quota(&self, provider: &str) {
        let mut map = self.provider_quotas.lock().unwrap();
        map.remove(provider);
    }

    pub fn update_quota_pools(&self, provider: &str, pools: Vec<QuotaPool>) -> ProviderQuota {
        let mut map = self.provider_quotas.lock().unwrap();
        let entry = map
            .entry(provider.to_string())
            .or_insert_with(|| ProviderQuota::initial(provider, true));
        entry.available = true;
        entry.supported = true;
        entry.source = "acp".to_string();
        entry.loading = false;
        entry.fetched = true;
        entry.error = None;
        entry.updated_at_ms = Some(unix_now_ms());
        entry.pools = pools;
        entry.clone()
    }

    pub fn snapshot_quotas(&self) -> Vec<ProviderQuota> {
        let map = self.provider_quotas.lock().unwrap();
        let mut out = Vec::new();
        for key in ["agy", "claude-code", "codex"] {
            if let Some(q) = map.get(key) {
                out.push(q.clone());
            }
        }
        let mut custom_keys: Vec<&String> = map
            .keys()
            .filter(|k| !matches!(k.as_str(), "agy" | "claude-code" | "codex"))
            .collect();
        custom_keys.sort();
        for key in custom_keys {
            if let Some(q) = map.get(key) {
                out.push(q.clone());
            }
        }
        out
    }

    pub fn binding_cooldown_key(
        provider: &args0_core::models::AcpProvider,
        model: Option<&str>,
    ) -> String {
        format!(
            "{}:{}",
            provider.as_str().to_ascii_lowercase(),
            model.unwrap_or("").trim().to_ascii_lowercase()
        )
    }

    pub fn record_binding_cooldown(
        &self,
        provider: &args0_core::models::AcpProvider,
        model: Option<&str>,
        expires_at_ms: i64,
    ) {
        let key = Self::binding_cooldown_key(provider, model);
        let mut map = self.binding_cooldowns.lock().unwrap();
        let now_ms = unix_now_ms();
        map.retain(|_, exp| *exp > now_ms);
        let entry = map.entry(key).or_insert(expires_at_ms);
        if expires_at_ms > *entry {
            *entry = expires_at_ms;
        }
    }

    pub fn active_binding_cooldowns_for_role(
        &self,
        role: &args0_core::models::Role,
        now_ms: i64,
    ) -> HashMap<String, i64> {
        let mut map = self.binding_cooldowns.lock().unwrap();
        map.retain(|_, exp| *exp > now_ms);
        let mut out = HashMap::new();
        for b in role.effective_bindings() {
            let key = Self::binding_cooldown_key(&b.provider, b.model.as_deref());
            if let Some(&exp) = map.get(&key) {
                if exp > now_ms {
                    out.insert(b.id.to_ascii_lowercase(), exp);
                }
            }
        }
        out
    }

    pub fn broadcast_json(&self, val: &Value) {
        let _ = self.tx.send(val.to_string());
    }

    pub fn snapshot_active_runs(&self) -> Vec<ActiveRunView> {
        let runs = self.active_runs.lock().unwrap();
        let mut out: Vec<ActiveRunView> = runs.values().map(|r| r.view.clone()).collect();
        out.sort_by(|a, b| a.started_at.cmp(&b.started_at));
        out
    }

    /// Appends a resolved mid-turn Q&A record to the owning active run (idempotent by
    /// `request_id`), keeping live snapshots and the persisted turn message in sync.
    pub fn record_run_qa_interaction(&self, run_id: &str, record: QaInteractionRecord) {
        if let Some(run) = self.active_runs.lock().unwrap().get_mut(run_id) {
            if !run
                .view
                .qa_interactions
                .iter()
                .any(|existing| existing.request_id == record.request_id)
            {
                run.view.qa_interactions.push(record);
            }
        }
    }

    pub fn snapshot_pending_permissions(&self) -> Vec<PendingPermissionView> {
        let perms = self.pending_permissions.lock().unwrap();
        perms.values().map(|p| p.view.clone()).collect()
    }

    pub fn snapshot_pending_questions(&self) -> Vec<PendingQuestionView> {
        let qs = self.pending_questions.lock().unwrap();
        let mut out: Vec<PendingQuestionView> = qs.values().map(|q| q.view.clone()).collect();
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        out
    }

    pub fn snapshot_turn_end_questions(&self) -> Vec<TurnEndQuestionView> {
        let msgs = match self.store.list_turn_end_question_messages_since_human() {
            Ok(msgs) => msgs,
            Err(err) => {
                tracing::warn!("failed to list turn-end questions: {err}");
                return Vec::new();
            }
        };
        msgs.into_iter()
            .filter_map(|m| {
                let question_ids: Vec<String> =
                    args0_core::interaction::unanswered_turn_end_questions(&m.meta)
                        .into_iter()
                        .map(|q| q.id)
                        .collect();
                (!question_ids.is_empty()).then(|| TurnEndQuestionView {
                    conversation_id: m.conversation_id,
                    message_id: m.id,
                    role: m.role,
                    question_ids,
                    created_at: m.created_at,
                })
            })
            .collect()
    }

    pub fn snapshot_pending_delegations(&self) -> Vec<PendingDelegationView> {
        let dels = self.pending_delegations.lock().unwrap();
        let mut out: Vec<PendingDelegationView> = dels.values().map(|d| d.view.clone()).collect();
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        out
    }

    pub fn in_flight_chain_runs(&self, chain_id: &str) -> usize {
        let runs = self.active_runs.lock().unwrap();
        runs.values()
            .filter(|r| r.view.chain_id.as_deref() == Some(chain_id))
            .count()
    }

    /// Cancels a run, or, if it hasn't registered yet (e.g. a delegated child still waiting
    /// for its worktree lock), records the cancel so the run stops as soon as it registers.
    pub fn cancel_run_or_defer(&self, run_id: &str) {
        let runs = self.active_runs.lock().unwrap();
        match runs.get(run_id) {
            Some(run) => {
                run.cancel_tx.send_replace(true);
            }
            None => {
                self.pending_cancels.lock().unwrap().insert(run_id.to_string());
            }
        }
    }

    /// Registers a run. Returns true if it was cancelled before it registered; its
    /// `cancel_tx` is then already set and the caller should stop before starting the agent.
    pub fn register_active_run(&self, run_id: &str, run: ActiveRunState) -> bool {
        let mut runs = self.active_runs.lock().unwrap();
        let cancelled = self.pending_cancels.lock().unwrap().remove(run_id);
        if cancelled {
            run.cancel_tx.send_replace(true);
        }
        runs.insert(run_id.to_string(), run);
        cancelled
    }

    /// Drops a deferred cancel for a run that is finishing without ever registering.
    pub fn forget_pending_cancel(&self, run_id: &str) {
        self.pending_cancels.lock().unwrap().remove(run_id);
    }

    pub fn has_active_run_in_worktree(&self, slug: &str) -> bool {
        if self.worktree_locks.is_locked(slug) {
            return true;
        }
        let runs = self.active_runs.lock().unwrap();
        runs.values()
            .any(|r| r.view.worktree == slug && r.view.runner_node == "local")
    }
}

/// Every project config open in this process (with its session pool), so a change to the
/// shared user-level ACP layer made through one project can be applied to the others.
type OpenConfig = (Weak<RwLock<ProjectConfig>>, Weak<SessionPool>);
static OPEN_PROJECT_CONFIGS: Mutex<Vec<OpenConfig>> = Mutex::new(Vec::new());

fn register_open_config(
    config: ProjectConfig,
    sessions: &Arc<SessionPool>,
) -> Arc<RwLock<ProjectConfig>> {
    let arc = Arc::new(RwLock::new(config));
    let mut open = OPEN_PROJECT_CONFIGS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    open.retain(|(c, _)| c.strong_count() > 0);
    open.push((Arc::downgrade(&arc), Arc::downgrade(sessions)));
    arc
}

fn provider_specs(
    acp: &args0_core::config::AcpConfig,
) -> Vec<(String, args0_core::config::AcpCommandSpec)> {
    let mut out = vec![
        ("agy".to_string(), acp.agy.clone()),
        ("claude-code".to_string(), acp.claude_code.clone()),
        ("codex".to_string(), acp.codex.clone()),
    ];
    let mut custom: Vec<_> = acp
        .custom
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    custom.sort_by(|a, b| a.0.cmp(&b.0));
    out.extend(custom);
    out
}

/// Re-reads the user-level ACP layer into every other open project config that uses the
/// same user config file as `changed`, and resets the live sessions of those whose effective
/// provider commands changed (warm sessions are not keyed by the command).
pub async fn propagate_user_acp_layer(changed: &Arc<RwLock<ProjectConfig>>) {
    let Some(path) = changed
        .read()
        .unwrap()
        .acp
        .layers
        .as_ref()
        .map(|l| l.user_config_path.clone())
    else {
        return;
    };
    let others: Vec<(Arc<RwLock<ProjectConfig>>, Option<Arc<SessionPool>>)> = {
        let mut open = OPEN_PROJECT_CONFIGS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        open.retain(|(c, _)| c.strong_count() > 0);
        open.iter()
            .filter_map(|(c, s)| Some((c.upgrade()?, s.upgrade())))
            .filter(|(c, _)| !Arc::ptr_eq(c, changed))
            .collect()
    };
    let mut to_reset = Vec::new();
    for (other, sessions) in others {
        let specs_changed = {
            let mut cfg = other.write().unwrap();
            if !cfg
                .acp
                .layers
                .as_ref()
                .is_some_and(|l| l.user_config_path == path)
            {
                continue;
            }
            let before = provider_specs(&cfg.acp);
            cfg.acp.reload_user_layer();
            provider_specs(&cfg.acp) != before
        };
        if specs_changed {
            to_reset.extend(sessions);
        }
    }
    for sessions in to_reset {
        sessions.reset_all_sessions().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn worktree_lock_pool_serializes_unrelated_runs_and_yields_reentrantly() {
        let pool = Arc::new(WorktreeLockPool::default());

        // Parent acquires lock on thread-main.
        let parent_guard = pool.acquire("thread-main", "run-parent", None).await;
        assert!(pool.is_locked("thread-main"));

        // Unrelated run cannot acquire while parent holds lock.
        let unrelated_acquired = Arc::new(AtomicBool::new(false));
        let unrelated_flag = Arc::clone(&unrelated_acquired);
        let pool_u = Arc::clone(&pool);
        let unrelated_task = tokio::spawn(async move {
            let _g = pool_u.acquire("thread-main", "run-other", None).await;
            unrelated_flag.store(true, Ordering::SeqCst);
        });

        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!unrelated_acquired.load(Ordering::SeqCst));

        // Parent yields to child (and child yields to grandchild) without deadlocking,
        // while unrelated run stays blocked until parent finishes.
        let y_parent = pool.yield_for_child("thread-main", "run-parent").unwrap();
        let child_guard = pool
            .acquire("thread-main", "run-child", Some("run-parent"))
            .await;
        assert!(!unrelated_acquired.load(Ordering::SeqCst));

        let y_child = pool.yield_for_child("thread-main", "run-child").unwrap();
        let grandchild_guard = pool
            .acquire("thread-main", "run-grandchild", Some("run-child"))
            .await;
        assert!(!unrelated_acquired.load(Ordering::SeqCst));

        drop(grandchild_guard);
        y_child.resume().await;
        assert!(!unrelated_acquired.load(Ordering::SeqCst));

        drop(child_guard);
        y_parent.resume().await;
        assert!(!unrelated_acquired.load(Ordering::SeqCst));

        drop(parent_guard);
        unrelated_task.await.unwrap();
        assert!(unrelated_acquired.load(Ordering::SeqCst));
        assert!(!pool.is_locked("thread-main"));
    }

    #[tokio::test]
    async fn worktree_lock_pool_allows_concurrent_shared_holders_and_blocks_exclusive() {
        let pool = Arc::new(WorktreeLockPool::default());

        let planner_guard = pool.acquire_shared("thread-main", "run-planner").await;
        assert!(pool.is_locked("thread-main"));
        assert_eq!(pool.active_holder_count("thread-main"), 1);

        // Delegated Coder acquires shared access on the same thread worktree immediately.
        let coder_guard = pool.acquire_shared("thread-main", "run-coder").await;
        assert!(pool.is_locked("thread-main"));
        assert_eq!(pool.active_holder_count("thread-main"), 2);

        // Exclusive lock waits until all shared holders release.
        let excl_acquired = Arc::new(AtomicBool::new(false));
        let excl_flag = Arc::clone(&excl_acquired);
        let pool_e = Arc::clone(&pool);
        let excl_task = tokio::spawn(async move {
            let _g = pool_e.acquire("thread-main", "run-exclusive", None).await;
            excl_flag.store(true, Ordering::SeqCst);
        });

        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!excl_acquired.load(Ordering::SeqCst));

        drop(planner_guard);
        assert!(pool.is_locked("thread-main"));
        assert_eq!(pool.active_holder_count("thread-main"), 1);
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!excl_acquired.load(Ordering::SeqCst));

        drop(coder_guard);
        excl_task.await.unwrap();
        assert!(excl_acquired.load(Ordering::SeqCst));
        assert!(!pool.is_locked("thread-main"));
        assert_eq!(pool.active_holder_count("thread-main"), 0);
    }

    #[tokio::test]
    async fn session_pool_isolates_slots_by_binding_id() {
        let pool = SessionPool::new();
        let slot_hydrogen = pool.slot("main", "Coder", "hydrogen");
        let slot_hydrogen_upper = pool.slot("main", "coder", "HYDROGEN");
        let slot_opus = pool.slot("main", "Coder", "opus");
        let slot_default = pool.slot("main", "Coder", "");

        assert!(Arc::ptr_eq(&slot_hydrogen, &slot_hydrogen_upper));
        assert!(!Arc::ptr_eq(&slot_hydrogen, &slot_opus));
        assert!(!Arc::ptr_eq(&slot_default, &slot_opus));

        // Locking `opus` does not block resetting `hydrogen`.
        let _opus_guard = slot_opus.lock().await;
        pool.reset_all_sessions_for_role_binding("Coder", "hydrogen")
            .await;
        pool.reset_session("main", "Coder", Some("hydrogen")).await;
    }
}
