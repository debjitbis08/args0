use crate::repo_index::RepoAnalysisManager;
use crate::backup::BackupManager;
use crate::checks::CheckManager;
use crate::kernel::KernelManager;
use crate::mcp::McpBridgeHub;
use crate::runner::RunnerManager;
use crate::services::ServiceManager;
use args0_acp::client::{
    binary_exists, probe_availability, probe_provider_catalog, resolve_effective_command,
    unix_now_ms, AcpAvailability, AcpSession, PermissionDecision, PermissionOption,
    ProviderCatalog, ProviderQuota, QuotaPool,
};
use args0_acp::registry::{RegistryIndex, DEFAULT_REGISTRY_URL};
use args0_acp::worktree::WorktreeManager;
use args0_core::config::{
    args0_user_config_path, expand_tilde, external_data_dir, global_agents_dir, project_id,
    ProjectConfig,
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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

/// `project_settings` key holding the project-wide Away mode flag.
pub const AWAY_MODE_SETTING: &str = "away_mode";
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
    /// Shared-worktree lease mode held by this run (`"read-only"`, `"scoped"`, `"exclusive"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_mode: Option<String>,
    /// Leased `write_paths` globs when `lease_mode == Some("scoped")`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write_paths: Vec<String>,
    /// Active run IDs this turn is currently waiting on in the FIFO worktree lease queue.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_on_runs: Vec<String>,
    /// True when executing in an isolated one-shot parallel ACP session (skips warm-session mid-turn injection).
    #[serde(default)]
    pub ephemeral_session: bool,
}

pub struct ActiveRunState {
    pub view: ActiveRunView,
    pub cancel_tx: watch::Sender<bool>,
    pub delegations: Vec<Value>,
    pub child_message_ids: Vec<i64>,
    pub before_tree: Option<String>,
    /// Disk tree captured right before this turn's ACP session started (for restricted leases),
    /// enabling accurate detection of out-of-lease shell writes even while a parent writer is `Paused`.
    pub turn_start_disk_tree: Option<String>,
    /// Commits made during this turn via the MCP `git_commit` tool.
    pub git_commits: Vec<Value>,
    pub escalation_request: Option<args0_core::interaction::EscalationRequest>,
    /// Normalized relative paths evidenced in this run's mutating tool calls mapped to
    /// the post-tool-call raw-bytes SHA-256 (`None` if deleted on disk).
    pub evidenced_write_paths: HashMap<String, Option<String>>,
    /// Unified diffs flushed into `canonical_tree` prior to mid-turn ownership transfers
    /// (`carve_for_background_child`, `yield_for_child`, or `git_commit`).
    pub pre_transfer_diffs: Vec<args0_acp::worktree::TurnDiff>,
    /// Out-of-lease paths flagged during this run.
    pub lease_violations: Vec<String>,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum WorktreeLeaseKind {
    ReadOnly,
    ScopedWrite {
        #[serde(default)]
        globs: Vec<String>,
    },
    ExclusiveWrite {
        #[serde(default)]
        carved_to_children: Vec<String>,
    },
}

impl WorktreeLeaseKind {
    pub fn is_writer(&self) -> bool {
        !matches!(self, Self::ReadOnly)
    }

    pub fn mode_label(&self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::ScopedWrite { .. } => "scoped",
            Self::ExclusiveWrite { .. } => "exclusive",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeaseLifecycle {
    Active,
    Paused { yielded_to_run_id: String },
    Finalizing,
    RemoteFencing { until_ms: i64 },
}

#[derive(Clone, Debug)]
struct ActiveLease {
    run_id: String,
    parent_run_id: Option<String>,
    #[allow(dead_code)]
    role: String,
    #[allow(dead_code)]
    is_remote: bool,
    runner_node: Option<String>,
    kind: WorktreeLeaseKind,
    lifecycle: LeaseLifecycle,
}

#[derive(Clone, Debug)]
struct LeaseWaiter {
    ticket: u64,
    run_id: String,
    kind: WorktreeLeaseKind,
}

#[derive(Debug, Default)]
pub struct CanonicalTreeState {
    pub canonical_tree: Option<String>,
    pub seeded_checkout_generation: u64,
    pub seeded_baseline_epoch: u64,
    pub seeded_by_active_writer: bool,
}

struct WorktreeLockSlot {
    /// Exclusive holders (reentrant parent -> child stack for scratch / destructive ops).
    stack: Vec<String>,
    top_paused: bool,
    /// Typed leases on shared / role worktrees.
    leases: Vec<ActiveLease>,
    /// Ticketed FIFO wait queue preventing writer starvation.
    waiters: std::collections::VecDeque<LeaseWaiter>,
    next_ticket: u64,
    /// Bumped on checkout creation/reset/cleanup so hydration readiness never aliases stale dirs.
    checkout_generation: u64,
    /// Monotonic baseline epoch bumped synchronously under `inner` whenever all holders drain,
    /// `checkout_generation` bumps, or a deferred resync completes once active writers drain.
    baseline_epoch: u64,
    /// Deferred resync requested when an aborted writer could not reconcile while siblings were active.
    needs_resync_when_writers_drain: bool,
    /// Active background carves keyed by `child_run_id -> (parent_run_id, carved_globs)`.
    carved_by_child: HashMap<String, (String, Vec<String>)>,
    /// Set under `prepare` mutex once `prepare_worktree` + `hydrate_worktree` + baseline init complete.
    prepared_generation: Option<u64>,
    /// Active bounded wave check IDs holding new FIFO writer admission until completion.
    active_wave_checks: std::collections::HashSet<String>,
    /// Quiescence wave checks currently parked waiting for active writers to finish; holds
    /// new external FIFO writer tickets (while allowing yielded/carved children of live writers)
    /// so a queued outsider writer cannot beat the waiting wave check on wakeup ordering.
    waiting_wave_checks: std::collections::HashSet<String>,
}

impl Default for WorktreeLockSlot {
    fn default() -> Self {
        Self {
            stack: Vec::new(),
            top_paused: false,
            leases: Vec::new(),
            waiters: std::collections::VecDeque::new(),
            next_ticket: 0,
            checkout_generation: 1,
            baseline_epoch: 1,
            needs_resync_when_writers_drain: false,
            carved_by_child: HashMap::new(),
            prepared_generation: None,
            active_wave_checks: std::collections::HashSet::new(),
            waiting_wave_checks: std::collections::HashSet::new(),
        }
    }
}

fn release_child_carve_locked(slot: &mut WorktreeLockSlot, child_run_id: &str) {
    let Some((parent_id, released_globs)) = slot.carved_by_child.remove(child_run_id) else {
        return;
    };
    if let Some(parent) = slot.leases.iter_mut().find(|l| l.run_id == parent_id) {
        if let WorktreeLeaseKind::ExclusiveWrite {
            ref mut carved_to_children,
        } = parent.kind
        {
            carved_to_children.retain(|c| {
                !released_globs.iter().any(|g| g.eq_ignore_ascii_case(c))
                    || slot.carved_by_child.values().any(|(pid, gs)| {
                        pid == &parent_id && gs.iter().any(|g| g.eq_ignore_ascii_case(c))
                    })
            });
        }
    }
}

fn on_slot_holders_drained_check(slot: &mut WorktreeLockSlot) {
    let has_any_holders = !slot.leases.is_empty() || !slot.stack.is_empty();
    let has_any_writers =
        !slot.stack.is_empty() || slot.leases.iter().any(|l| l.kind.is_writer());
    if !has_any_holders || !has_any_writers {
        slot.baseline_epoch += 1;
        slot.needs_resync_when_writers_drain = false;
    }
}

#[derive(Default)]
struct WorktreeLockEntry {
    inner: Mutex<WorktreeLockSlot>,
    notify: Notify,
    /// Serializes worktree creation/hydration without blocking concurrent turns.
    prepare: Arc<tokio::sync::Mutex<()>>,
    /// Serializes `canonical_tree` baseline initialization, transfers, and turn-end reconciliation.
    finalize: Arc<tokio::sync::Mutex<CanonicalTreeState>>,
}

impl WorktreeLockEntry {
    fn lock_slot(&self) -> std::sync::MutexGuard<'_, WorktreeLockSlot> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseAcquireError {
    Cancelled,
    TimedOut { blocking_run_ids: Vec<String> },
}

impl std::fmt::Display for LeaseAcquireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(f, "cancelled while waiting for worktree lease"),
            Self::TimedOut { blocking_run_ids } => write!(
                f,
                "timed out waiting for worktree lease held by [{}]",
                blocking_run_ids.join(", ")
            ),
        }
    }
}

/// Synchronous pre-spawn guard constructed *before* `tokio::spawn` when an unfinalized
/// writer lease drops (`#895 Major 2`). If Tokio drops the reconciliation future before
/// its first poll, or no runtime exists, or reconciliation fails without calling
/// `mark_reconciled()`, `Drop` marks `needs_resync = true`, removes the `Finalizing`
/// lease entry, and wakes queued waiters.
pub struct FinalizingCleanupGuard {
    entry: Arc<WorktreeLockEntry>,
    run_id: String,
    reconciled: bool,
}

impl FinalizingCleanupGuard {
    pub fn mark_reconciled(&mut self) {
        self.reconciled = true;
    }
}

impl Drop for FinalizingCleanupGuard {
    fn drop(&mut self) {
        {
            let mut slot = self.entry.lock_slot();
            if let Some(pos) = slot.leases.iter().rposition(|l| l.run_id == self.run_id) {
                slot.leases.remove(pos);
            }
            release_child_carve_locked(&mut slot, &self.run_id);
            if !self.reconciled {
                slot.needs_resync_when_writers_drain = true;
            }
            on_slot_holders_drained_check(&mut slot);
        }
        self.entry.notify.notify_waiters();
    }
}

/// RAII guard for a bounded wave check holding new FIFO writer admission until dropped.
pub struct WaveCheckHoldGuard {
    entry: Arc<WorktreeLockEntry>,
    check_run_id: String,
}

impl Drop for WaveCheckHoldGuard {
    fn drop(&mut self) {
        let mut slot = self.entry.lock_slot();
        if slot.active_wave_checks.remove(&self.check_run_id) {
            drop(slot);
            self.entry.notify.notify_waiters();
        }
    }
}

/// Per-worktree lock pool supporting exclusive (reentrant-to-child) locks for scratch /
/// destructive operations and typed FIFO leases (`ReadOnly`, `ScopedWrite`, `ExclusiveWrite`)
/// for concurrent roles sharing a thread worktree.
#[derive(Default)]
pub struct WorktreeLockPool {
    entries: Mutex<HashMap<String, Arc<WorktreeLockEntry>>>,
}

pub struct WorktreeLockGuard {
    entry: Arc<WorktreeLockEntry>,
    run_id: String,
    is_lease: bool,
    is_writer: bool,
    is_remote: bool,
    remote_fence_ms: i64,
    finalized: bool,
    kill_on_unfinalized_drop: Option<Arc<dyn Fn() + Send + Sync>>,
    unfinalized_reconciler: Option<Box<dyn FnOnce(FinalizingCleanupGuard) + Send>>,
}

impl WorktreeLockGuard {
    pub fn mark_finalized(&mut self) {
        self.finalized = true;
    }

    pub fn set_kill_handle(&mut self, f: Arc<dyn Fn() + Send + Sync>) {
        self.kill_on_unfinalized_drop = Some(f);
    }

    pub fn clear_kill_handle(&mut self) {
        self.kill_on_unfinalized_drop = None;
    }

    pub fn set_remote_runner_node(&self, runner_node: &str) {
        if !self.is_lease {
            return;
        }
        let mut slot = self.entry.lock_slot();
        if let Some(l) = slot.leases.iter_mut().find(|l| l.run_id == self.run_id) {
            l.runner_node = Some(runner_node.to_string());
        }
    }

    pub fn set_unfinalized_reconciler<F>(&mut self, f: F)
    where
        F: FnOnce(FinalizingCleanupGuard) + Send + 'static,
    {
        self.unfinalized_reconciler = Some(Box::new(f));
    }
}

impl Drop for WorktreeLockGuard {
    fn drop(&mut self) {
        if self.is_lease {
            let still_writer = self.is_writer && {
                let slot = self.entry.lock_slot();
                slot.leases
                    .iter()
                    .find(|l| l.run_id == self.run_id)
                    .is_some_and(|l| l.kind.is_writer())
            };
            if !self.finalized && still_writer {
                if let Some(ref kill) = self.kill_on_unfinalized_drop {
                    kill();
                }
                if self.is_remote && self.remote_fence_ms > 0 {
                    let until_ms = unix_now_ms() + self.remote_fence_ms;
                    let mut slot = self.entry.lock_slot();
                    if let Some(l) = slot.leases.iter_mut().find(|l| l.run_id == self.run_id) {
                        l.lifecycle = LeaseLifecycle::RemoteFencing { until_ms };
                    }
                    drop(slot);
                    self.entry.notify.notify_waiters();
                    return;
                }
                if let Some(reconciler) = self.unfinalized_reconciler.take() {
                    // Transition to `Finalizing` and construct `FinalizingCleanupGuard`
                    // synchronously BEFORE spawning so an unpolled future still cleans up!
                    {
                        let mut slot = self.entry.lock_slot();
                        if let Some(l) = slot.leases.iter_mut().find(|l| l.run_id == self.run_id) {
                            l.lifecycle = LeaseLifecycle::Finalizing;
                        }
                    }
                    let cleanup_guard = FinalizingCleanupGuard {
                        entry: Arc::clone(&self.entry),
                        run_id: self.run_id.clone(),
                        reconciled: false,
                    };
                    reconciler(cleanup_guard);
                    return;
                }
            }
            let mut slot = self.entry.lock_slot();
            if let Some(pos) = slot.leases.iter().rposition(|l| l.run_id == self.run_id) {
                slot.leases.remove(pos);
            }
            release_child_carve_locked(&mut slot, &self.run_id);
            on_slot_holders_drained_check(&mut slot);
            drop(slot);
            self.entry.notify.notify_waiters();
            return;
        }

        let mut slot = self.entry.lock_slot();
        if slot.stack.last().map(String::as_str) == Some(self.run_id.as_str()) {
            slot.stack.pop();
            slot.top_paused = !slot.stack.is_empty();
        } else if let Some(pos) = slot.stack.iter().rposition(|id| id == &self.run_id) {
            slot.stack.remove(pos);
        }
        on_slot_holders_drained_check(&mut slot);
        drop(slot);
        self.entry.notify.notify_waiters();
    }
}

pub struct WorktreeYieldGuard {
    entry: Arc<WorktreeLockEntry>,
    parent_run_id: String,
    yielded_to_run_id: Option<String>,
    is_lease: bool,
    resumed: bool,
}

impl WorktreeYieldGuard {
    pub async fn resume(mut self) {
        if self.is_lease {
            loop {
                let notified = self.entry.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                {
                    let mut slot = self.entry.lock_slot();
                    prune_expired_fences(&mut slot, unix_now_ms());
                    let parent_exists = slot.leases.iter().any(|l| l.run_id == self.parent_run_id);
                    if !parent_exists {
                        self.resumed = true;
                        return;
                    }
                    let descendant_still_live = self.yielded_to_run_id.as_deref().is_some_and(|cid| {
                        slot.leases.iter().any(|l| {
                            l.run_id != self.parent_run_id
                                && is_descendant_of_yielded(
                                    &slot.leases,
                                    &l.run_id,
                                    l.parent_run_id.as_deref(),
                                    cid,
                                )
                        })
                    });
                    if !descendant_still_live {
                        let parent_is_writer = slot
                            .leases
                            .iter()
                            .find(|l| l.run_id == self.parent_run_id)
                            .is_some_and(|l| l.kind.is_writer());
                        if parent_is_writer && !slot.active_wave_checks.is_empty() {
                            // Do not unpause a writer parent in the middle of an active wave check.
                        } else {
                            if let Some(p) = slot
                                .leases
                                .iter_mut()
                                .find(|l| l.run_id == self.parent_run_id)
                            {
                                if matches!(p.lifecycle, LeaseLifecycle::Paused { .. }) {
                                    p.lifecycle = LeaseLifecycle::Active;
                                }
                            }
                            self.resumed = true;
                            drop(slot);
                            self.entry.notify.notify_waiters();
                            return;
                        }
                    }
                }
                notified.await;
            }
        }

        loop {
            let notified = self.entry.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut slot = self.entry.lock_slot();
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
        let mut slot = self.entry.lock_slot();
        if self.is_lease {
            if let Some(p) = slot
                .leases
                .iter_mut()
                .find(|l| l.run_id == self.parent_run_id)
            {
                if matches!(p.lifecycle, LeaseLifecycle::Paused { .. }) {
                    p.lifecycle = LeaseLifecycle::Active;
                }
            }
            drop(slot);
            self.entry.notify.notify_waiters();
            return;
        }
        if slot.stack.last().map(String::as_str) == Some(self.parent_run_id.as_str()) {
            slot.top_paused = false;
            drop(slot);
            self.entry.notify.notify_waiters();
        }
    }
}

fn prune_expired_fences(slot: &mut WorktreeLockSlot, now_ms: i64) {
    let mut expired_ids = Vec::new();
    slot.leases.retain(|l| {
        let expired =
            matches!(l.lifecycle, LeaseLifecycle::RemoteFencing { until_ms } if now_ms >= until_ms);
        if expired {
            expired_ids.push(l.run_id.clone());
        }
        !expired
    });
    if !expired_ids.is_empty() {
        for id in expired_ids {
            release_child_carve_locked(slot, &id);
        }
        on_slot_holders_drained_check(slot);
    }
}

fn parent_glob_covers_child_glob(parent_glob: &str, child_glob: &str) -> bool {
    let Ok(pg) = args0_core::policy::normalize_lease_glob(parent_glob) else {
        return false;
    };
    let Ok(cg) = args0_core::policy::normalize_lease_glob(child_glob) else {
        return false;
    };
    if pg.eq_ignore_ascii_case(&cg) {
        return true;
    }
    if !cg.contains(['*', '?']) {
        return args0_core::policy::path_matches_lease(&cg, std::slice::from_ref(&pg));
    }
    if let Some(prefix) = pg.strip_suffix("/**") {
        let p_low = format!("{}/", prefix.to_ascii_lowercase());
        return cg.to_ascii_lowercase().starts_with(&p_low);
    }
    false
}

fn parent_lease_covers_child(parent_kind: &WorktreeLeaseKind, child_kind: &WorktreeLeaseKind) -> bool {
    match (parent_kind, child_kind) {
        (WorktreeLeaseKind::ReadOnly, _) => false,
        (_, WorktreeLeaseKind::ReadOnly) => true,
        (
            WorktreeLeaseKind::ExclusiveWrite {
                carved_to_children,
            },
            WorktreeLeaseKind::ExclusiveWrite { .. },
        ) => carved_to_children.is_empty(),
        (
            WorktreeLeaseKind::ExclusiveWrite {
                carved_to_children,
            },
            WorktreeLeaseKind::ScopedWrite { globs },
        ) => !globs.is_empty() && !args0_core::policy::lease_sets_overlap(carved_to_children, globs),
        (WorktreeLeaseKind::ScopedWrite { .. }, WorktreeLeaseKind::ExclusiveWrite { .. }) => false,
        (
            WorktreeLeaseKind::ScopedWrite { globs: p_globs },
            WorktreeLeaseKind::ScopedWrite { globs: c_globs },
        ) => {
            !c_globs.is_empty()
                && c_globs
                    .iter()
                    .all(|cg| p_globs.iter().any(|pg| parent_glob_covers_child_glob(pg, cg)))
        }
    }
}

fn is_descendant_of_yielded(
    leases: &[ActiveLease],
    candidate_run_id: &str,
    candidate_parent: Option<&str>,
    yielded_to_run_id: &str,
) -> bool {
    if candidate_run_id == yielded_to_run_id {
        return true;
    }
    let mut cur = candidate_parent;
    let mut steps = 0;
    while let Some(pid) = cur {
        if pid == yielded_to_run_id {
            return true;
        }
        steps += 1;
        if steps > leases.len() + 2 {
            break;
        }
        cur = leases
            .iter()
            .find(|l| l.run_id == pid)
            .and_then(|l| l.parent_run_id.as_deref());
    }
    false
}

fn kinds_conflict_raw(a: &WorktreeLeaseKind, b: &WorktreeLeaseKind) -> bool {
    match (a, b) {
        (WorktreeLeaseKind::ReadOnly, _) | (_, WorktreeLeaseKind::ReadOnly) => false,
        (
            WorktreeLeaseKind::ScopedWrite { globs: ga },
            WorktreeLeaseKind::ScopedWrite { globs: gb },
        ) => args0_core::policy::lease_sets_overlap(ga, gb),
        (
            WorktreeLeaseKind::ExclusiveWrite {
                carved_to_children: carved,
            },
            WorktreeLeaseKind::ScopedWrite { globs },
        )
        | (
            WorktreeLeaseKind::ScopedWrite { globs },
            WorktreeLeaseKind::ExclusiveWrite {
                carved_to_children: carved,
            },
        ) => {
            // Compatible iff every glob requested by the scoped child was explicitly carved out.
            !globs.is_empty()
                && !globs
                    .iter()
                    .all(|g| carved.iter().any(|c| c.eq_ignore_ascii_case(g)))
                || globs.is_empty()
        }
        (WorktreeLeaseKind::ExclusiveWrite { .. }, WorktreeLeaseKind::ExclusiveWrite { .. }) => {
            true
        }
    }
}

fn lease_blocks_candidate(
    existing: &ActiveLease,
    all_leases: &[ActiveLease],
    candidate_run_id: &str,
    candidate_parent: Option<&str>,
    candidate_kind: &WorktreeLeaseKind,
) -> bool {
    if !candidate_kind.is_writer() || !existing.kind.is_writer() {
        return false;
    }
    if let LeaseLifecycle::Paused {
        ref yielded_to_run_id,
    } = existing.lifecycle
    {
        if is_descendant_of_yielded(
            all_leases,
            candidate_run_id,
            candidate_parent,
            yielded_to_run_id,
        ) {
            return false;
        }
    }
    // Check background-carved child compatibility when `candidate_parent` is `existing.run_id`.
    if let (
        WorktreeLeaseKind::ExclusiveWrite {
            ref carved_to_children,
        },
        WorktreeLeaseKind::ScopedWrite { ref globs },
    ) = (&existing.kind, candidate_kind)
    {
        if candidate_parent == Some(existing.run_id.as_str())
            && !globs.is_empty()
            && globs
                .iter()
                .all(|g| carved_to_children.iter().any(|c| c.eq_ignore_ascii_case(g)))
        {
            return false;
        }
        return true;
    }
    kinds_conflict_raw(&existing.kind, candidate_kind)
}

struct WaiterCleanupGuard {
    entry: Arc<WorktreeLockEntry>,
    ticket: Option<u64>,
}

impl Drop for WaiterCleanupGuard {
    fn drop(&mut self) {
        if let Some(t) = self.ticket.take() {
            let mut slot = self.entry.lock_slot();
            if let Some(pos) = slot.waiters.iter().position(|w| w.ticket == t) {
                slot.waiters.remove(pos);
                drop(slot);
                self.entry.notify.notify_waiters();
            }
        }
    }
}

/// Armed immediately after carving, including while the child future is still unpolled.
pub(crate) struct ChildCarveGuard {
    pub pool: Arc<WorktreeLockPool>,
    pub slug: String,
    pub child_run_id: String,
}

impl Drop for ChildCarveGuard {
    fn drop(&mut self) {
        self.pool.release_child_carve_if_unheld(&self.slug, &self.child_run_id);
    }
}

impl WorktreeLockPool {
    fn entry(&self, slug: &str) -> Arc<WorktreeLockEntry> {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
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
                let mut slot = entry.lock_slot();
                prune_expired_fences(&mut slot, unix_now_ms());
                let eligible = if !slot.leases.is_empty() {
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
                        is_lease: false,
                        is_writer: true,
                        is_remote: false,
                        remote_fence_ms: 0,
                        finalized: true,
                        kill_on_unfinalized_drop: None,
                        unfinalized_reconciler: None,
                    };
                }
            }
            notified.await;
        }
    }

    /// Acquires a typed shared-worktree lease with ticketed FIFO fairness, lineage-scoped
    /// paused-parent exemption, wave-check writer barrier, cancellation, and timeout.
    #[allow(clippy::too_many_arguments)]
    pub async fn acquire_lease<F>(
        &self,
        slug: &str,
        run_id: &str,
        parent_run_id: Option<&str>,
        role: &str,
        is_remote: bool,
        remote_fence_ms: i64,
        kind: WorktreeLeaseKind,
        timeout: Option<std::time::Duration>,
        mut cancel_rx: Option<watch::Receiver<bool>>,
        mut on_waiting: F,
    ) -> Result<WorktreeLockGuard, LeaseAcquireError>
    where
        F: FnMut(Vec<String>),
    {
        let entry = self.entry(slug);
        let mut waiter_guard = WaiterCleanupGuard {
            entry: Arc::clone(&entry),
            ticket: None,
        };
        let deadline = timeout.map(|d| tokio::time::Instant::now() + d);
        let mut last_reported_blockers: Vec<String> = Vec::new();

        loop {
            if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                return Err(LeaseAcquireError::Cancelled);
            }
            let notified = entry.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let blockers = {
                let mut slot = entry.lock_slot();
                prune_expired_fences(&mut slot, unix_now_ms());

                let is_yielded_descendant = kind.is_writer()
                    && slot.leases.iter().any(|l| {
                        parent_lease_covers_child(&l.kind, &kind)
                            && matches!(
                                l.lifecycle,
                                LeaseLifecycle::Paused {
                                    ref yielded_to_run_id
                                } if is_descendant_of_yielded(
                                    &slot.leases,
                                    run_id,
                                    parent_run_id,
                                    yielded_to_run_id,
                                )
                            )
                    });
                let is_carved_child = match &kind {
                    WorktreeLeaseKind::ScopedWrite { globs } if !globs.is_empty() => {
                        parent_run_id.is_some_and(|pid| {
                            slot.carved_by_child
                                .get(run_id)
                                .is_some_and(|(carve_pid, _)| carve_pid == pid)
                                || slot.leases.iter().any(|l| {
                                    l.run_id == pid
                                        && matches!(
                                            l.kind,
                                            WorktreeLeaseKind::ExclusiveWrite {
                                                ref carved_to_children
                                            } if globs.iter().all(|g| {
                                                carved_to_children
                                                    .iter()
                                                    .any(|c| c.eq_ignore_ascii_case(g))
                                            })
                                        )
                                })
                        })
                    }
                    _ => false,
                };
                let exempt_from_fifo =
                    !kind.is_writer() || is_yielded_descendant || is_carved_child;

                if !exempt_from_fifo && waiter_guard.ticket.is_none() {
                    slot.next_ticket += 1;
                    let t = slot.next_ticket;
                    slot.waiters.push_back(LeaseWaiter {
                        ticket: t,
                        run_id: run_id.to_string(),
                        kind: kind.clone(),
                    });
                    waiter_guard.ticket = Some(t);
                }

                let mut blocking_ids: Vec<String> = Vec::new();
                if !slot.stack.is_empty() {
                    blocking_ids.extend(slot.stack.iter().cloned());
                }
                if kind.is_writer()
                    && (!slot.active_wave_checks.is_empty()
                        || (!exempt_from_fifo && !slot.waiting_wave_checks.is_empty()))
                {
                    blocking_ids.push("wave-checks".to_string());
                }
                for l in &slot.leases {
                    if lease_blocks_candidate(l, &slot.leases, run_id, parent_run_id, &kind) {
                        blocking_ids.push(l.run_id.clone());
                    }
                }
                if let Some(my_ticket) = waiter_guard.ticket {
                    for w in &slot.waiters {
                        if w.ticket < my_ticket && kinds_conflict_raw(&w.kind, &kind) {
                            blocking_ids.push(w.run_id.clone());
                        }
                    }
                }

                if blocking_ids.is_empty() {
                    if let Some(t) = waiter_guard.ticket.take() {
                        if let Some(pos) = slot.waiters.iter().position(|w| w.ticket == t) {
                            slot.waiters.remove(pos);
                        }
                    }
                    if is_carved_child {
                        if let (
                            Some(pid),
                            WorktreeLeaseKind::ScopedWrite { ref globs },
                        ) = (parent_run_id, &kind)
                        {
                            slot.carved_by_child
                                .entry(run_id.to_string())
                                .or_insert_with(|| (pid.to_string(), globs.clone()));
                        }
                    }
                    let is_writer = kind.is_writer();
                    slot.leases.push(ActiveLease {
                        run_id: run_id.to_string(),
                        parent_run_id: parent_run_id.map(ToString::to_string),
                        role: role.to_string(),
                        is_remote,
                        runner_node: None,
                        kind,
                        lifecycle: LeaseLifecycle::Active,
                    });
                    return Ok(WorktreeLockGuard {
                        entry: Arc::clone(&entry),
                        run_id: run_id.to_string(),
                        is_lease: true,
                        is_writer,
                        is_remote,
                        remote_fence_ms,
                        finalized: !is_writer,
                        kill_on_unfinalized_drop: None,
                        unfinalized_reconciler: None,
                    });
                }
                blocking_ids
            };

            if blockers != last_reported_blockers {
                last_reported_blockers = blockers.clone();
                on_waiting(blockers.clone());
            }

            let sleep_fut = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            let cancel_fut = async {
                match cancel_rx.as_mut() {
                    Some(rx) => {
                        while !*rx.borrow_and_update() {
                            if rx.changed().await.is_err() {
                                std::future::pending::<()>().await;
                            }
                        }
                    }
                    None => std::future::pending().await,
                }
            };

            tokio::select! {
                biased;
                _ = cancel_fut => return Err(LeaseAcquireError::Cancelled),
                _ = sleep_fut => {
                    return Err(LeaseAcquireError::TimedOut {
                        blocking_run_ids: last_reported_blockers,
                    });
                }
                _ = notified => {}
            }
        }
    }

    /// Acquires shared read-only access (backward-compatible helper).
    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn acquire_shared(&self, slug: &str, run_id: &str) -> WorktreeLockGuard {
        self.acquire_lease(
            slug,
            run_id,
            None,
            "shared",
            false,
            0,
            WorktreeLeaseKind::ReadOnly,
            None,
            None,
            |_| {},
        )
        .await
        .expect("unbounded ReadOnly acquire cannot fail")
    }

    /// Serializes worktree directory creation and hydration for `slug` without blocking
    /// concurrent turns once the worktree exists.
    pub async fn prepare_lock(&self, slug: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let entry = self.entry(slug);
        Arc::clone(&entry.prepare).lock_owned().await
    }

    /// Serializes `canonical_tree` baseline seeding, pre-transfer flushes, and turn-end reconciliation.
    pub async fn finalize_lock(
        &self,
        slug: &str,
    ) -> tokio::sync::OwnedMutexGuard<CanonicalTreeState> {
        let entry = self.entry(slug);
        Arc::clone(&entry.finalize).lock_owned().await
    }

    /// Current `(checkout_generation, is_prepared)` pair under `prepare_lock`.
    pub fn preparation_status(&self, slug: &str) -> (u64, bool) {
        let entry = self.entry(slug);
        let slot = entry.lock_slot();
        (
            slot.checkout_generation,
            slot.prepared_generation == Some(slot.checkout_generation),
        )
    }

    pub fn mark_prepared(&self, slug: &str, generation: u64) {
        let entry = self.entry(slug);
        let mut slot = entry.lock_slot();
        if slot.checkout_generation == generation {
            slot.prepared_generation = Some(generation);
        }
    }

    pub fn bump_checkout_generation(&self, slug: &str) -> u64 {
        let entry = self.entry(slug);
        let mut slot = entry.lock_slot();
        slot.checkout_generation += 1;
        slot.prepared_generation = None;
        slot.baseline_epoch += 1;
        slot.needs_resync_when_writers_drain = false;
        slot.checkout_generation
    }

    /// Returns `(checkout_generation, baseline_epoch)` synchronously under `inner` lock.
    pub fn baseline_epoch_status(&self, slug: &str) -> (u64, u64) {
        let entry = self.entry(slug);
        let slot = entry.lock_slot();
        (slot.checkout_generation, slot.baseline_epoch)
    }

    /// Schedules a `baseline_epoch` bump as soon as all active writers on `slug` drain
    /// (or bumps immediately if no writers are currently active).
    pub fn request_resync_when_writers_drain(&self, slug: &str) {
        let entry = self.entry(slug);
        let mut slot = entry.lock_slot();
        slot.needs_resync_when_writers_drain = true;
        on_slot_holders_drained_check(&mut slot);
    }

    /// Yields an exclusive stack lock or active writer lease exclusively to `child_run_id`
    /// (and its causal descendants) while continuing to block all unrelated external writers.
    pub fn yield_for_child_target(
        &self,
        slug: &str,
        parent_run_id: &str,
        child_run_id: &str,
    ) -> Option<WorktreeYieldGuard> {
        let entry = self.entry(slug);
        let mut slot = entry.lock_slot();
        if let Some(lease) = slot.leases.iter_mut().find(|l| l.run_id == parent_run_id) {
            if lease.kind.is_writer() && matches!(lease.lifecycle, LeaseLifecycle::Active) {
                lease.lifecycle = LeaseLifecycle::Paused {
                    yielded_to_run_id: child_run_id.to_string(),
                };
                drop(slot);
                entry.notify.notify_waiters();
                return Some(WorktreeYieldGuard {
                    entry: Arc::clone(&entry),
                    parent_run_id: parent_run_id.to_string(),
                    yielded_to_run_id: Some(child_run_id.to_string()),
                    is_lease: true,
                    resumed: false,
                });
            }
            return None;
        }
        if slot.stack.last().map(String::as_str) == Some(parent_run_id) {
            slot.top_paused = true;
            drop(slot);
            entry.notify.notify_waiters();
            Some(WorktreeYieldGuard {
                entry: Arc::clone(&entry),
                parent_run_id: parent_run_id.to_string(),
                yielded_to_run_id: Some(child_run_id.to_string()),
                is_lease: false,
                resumed: false,
            })
        } else {
            None
        }
    }

    pub fn yield_for_child(&self, slug: &str, parent_run_id: &str) -> Option<WorktreeYieldGuard> {
        let entry = self.entry(slug);
        let mut slot = entry.lock_slot();
        if slot.stack.last().map(String::as_str) == Some(parent_run_id) {
            slot.top_paused = true;
            drop(slot);
            entry.notify.notify_waiters();
            Some(WorktreeYieldGuard {
                entry: Arc::clone(&entry),
                parent_run_id: parent_run_id.to_string(),
                yielded_to_run_id: None,
                is_lease: false,
                resumed: false,
            })
        } else {
            None
        }
    }

    /// Dynamically carves `child_globs` out of an active `ExclusiveWrite` parent's lease so a
    /// background `ScopedWrite(child_globs)` child can start immediately while the parent finishes.
    /// Rejects if `child_globs` overlaps an already-carved sibling from the same parent.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn carve_for_background_child(
        &self,
        slug: &str,
        parent_run_id: &str,
        child_globs: &[String],
    ) -> Result<(), String> {
        self.carve_for_background_child_run(slug, parent_run_id, None, child_globs)
    }

    pub fn carve_for_background_child_run(
        &self,
        slug: &str,
        parent_run_id: &str,
        child_run_id: Option<&str>,
        child_globs: &[String],
    ) -> Result<(), String> {
        if child_globs.is_empty() {
            return Ok(());
        }
        let entry = self.entry(slug);
        let mut slot = entry.lock_slot();
        let Some(parent) = slot.leases.iter_mut().find(|l| l.run_id == parent_run_id) else {
            return Ok(());
        };
        match parent.kind {
            WorktreeLeaseKind::ReadOnly => Ok(()),
            WorktreeLeaseKind::ScopedWrite { ref globs } => {
                if args0_core::policy::lease_sets_overlap(globs, child_globs) {
                    Err(format!(
                        "background child write_paths {:?} overlaps parent ScopedWrite lease {:?}; use await_result=true or disjoint paths",
                        child_globs, globs
                    ))
                } else {
                    Ok(())
                }
            }
            WorktreeLeaseKind::ExclusiveWrite {
                ref mut carved_to_children,
            } => {
                if args0_core::policy::lease_sets_overlap(carved_to_children, child_globs) {
                    return Err(format!(
                        "overlapping write_paths {:?} with an already-delegated sibling slice in {:?}",
                        child_globs, carved_to_children
                    ));
                }
                for g in child_globs {
                    carved_to_children.push(g.clone());
                }
                if let Some(cid) = child_run_id {
                    slot.carved_by_child.insert(
                        cid.to_string(),
                        (parent_run_id.to_string(), child_globs.to_vec()),
                    );
                }
                drop(slot);
                entry.notify.notify_waiters();
                Ok(())
            }
        }
    }

    /// Ensures a pre-registered background carve for `child_run_id` is released if the child
    /// task exited before ever entering `acquire_lease` (ignored while `child_run_id` is still
    /// present in `slot.leases` as `Finalizing` or `RemoteFencing`, whose own cleanup releases it).
    pub fn release_child_carve_if_unheld(&self, slug: &str, child_run_id: &str) {
        let entry = self.entry(slug);
        let mut slot = entry.lock_slot();
        if slot.leases.iter().any(|l| l.run_id == child_run_id) {
            return;
        }
        if slot.carved_by_child.contains_key(child_run_id) {
            release_child_carve_locked(&mut slot, child_run_id);
            drop(slot);
            entry.notify.notify_waiters();
        }
    }

    /// Transfers write ownership from an active `ExclusiveWrite` parent to an unscoped
    /// background writer child (`await_result = false`, `write_paths = []`) on the same
    /// worktree by downgrading the parent's remaining turn to `ReadOnly` (after the caller
    /// flushes any pre-handoff parent edits into `canonical_tree`).
    /// Rejects if the parent already carved scoped parallel slices in the same turn.
    pub fn handoff_exclusive_to_background_writer(
        &self,
        slug: &str,
        parent_run_id: &str,
    ) -> Result<bool, String> {
        let entry = self.entry(slug);
        let mut slot = entry.lock_slot();
        let Some(parent) = slot.leases.iter_mut().find(|l| l.run_id == parent_run_id) else {
            return Ok(false);
        };
        match parent.kind {
            WorktreeLeaseKind::ReadOnly => Ok(false),
            WorktreeLeaseKind::ScopedWrite { ref globs } => Err(format!(
                "ScopedWrite parent {:?} cannot delegate an unscoped background writer; specify subset/disjoint write_paths or await_result=true",
                globs
            )),
            WorktreeLeaseKind::ExclusiveWrite {
                ref carved_to_children,
            } => {
                if !carved_to_children.is_empty() {
                    return Err(format!(
                        "parent already carved scoped parallel slices {:?}; specify disjoint write_paths for this slice too",
                        carved_to_children
                    ));
                }
                parent.kind = WorktreeLeaseKind::ReadOnly;
                drop(slot);
                entry.notify.notify_waiters();
                Ok(true)
            }
        }
    }

    /// Restores `ExclusiveWrite` on `parent_run_id` if child invocation persistence fails
    /// immediately after `handoff_exclusive_to_background_writer` and no other writer entered.
    pub fn undo_handoff_exclusive_to_background_writer(&self, slug: &str, parent_run_id: &str) {
        let entry = self.entry(slug);
        let mut slot = entry.lock_slot();
        let any_other_writer = slot
            .leases
            .iter()
            .any(|l| l.run_id != parent_run_id && l.kind.is_writer());
        if !any_other_writer {
            if let Some(parent) = slot.leases.iter_mut().find(|l| l.run_id == parent_run_id) {
                if matches!(parent.kind, WorktreeLeaseKind::ReadOnly) {
                    parent.kind = WorktreeLeaseKind::ExclusiveWrite {
                        carved_to_children: Vec::new(),
                    };
                }
            }
        }
    }

    /// Clears a remote fence early once the remote runner confirms `run_id` terminated.
    pub fn clear_remote_fence(&self, slug: &str, run_id: &str) {
        let entry = self.entry(slug);
        let mut slot = entry.lock_slot();
        let before = slot.leases.len();
        slot.leases.retain(|l| {
            !(l.run_id == run_id && matches!(l.lifecycle, LeaseLifecycle::RemoteFencing { .. }))
        });
        if slot.leases.len() != before {
            release_child_carve_locked(&mut slot, run_id);
            on_slot_holders_drained_check(&mut slot);
            drop(slot);
            entry.notify.notify_waiters();
        }
    }

    /// Clears `RemoteFencing` leases on all worktrees for `runner_node` whose `run_id` is
    /// confirmed no longer running (`still_active_run_ids` comes from a live runner status probe).
    pub fn clear_confirmed_remote_fences(
        &self,
        runner_node: &str,
        still_active_run_ids: &[String],
    ) {
        let entries: Vec<Arc<WorktreeLockEntry>> = {
            let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            map.values().cloned().collect()
        };
        for entry in entries {
            let mut slot = entry.lock_slot();
            let mut cleared = Vec::new();
            slot.leases.retain(|l| {
                let is_confirmed_done = matches!(l.lifecycle, LeaseLifecycle::RemoteFencing { .. })
                    && l.runner_node.as_deref() == Some(runner_node)
                    && !still_active_run_ids.iter().any(|active| active == &l.run_id);
                if is_confirmed_done {
                    cleared.push(l.run_id.clone());
                }
                !is_confirmed_done
            });
            if !cleared.is_empty() {
                for id in cleared {
                    release_child_carve_locked(&mut slot, &id);
                }
                on_slot_holders_drained_check(&mut slot);
                drop(slot);
                entry.notify.notify_waiters();
            }
        }
    }

    pub fn lease_for_run(&self, slug: &str, run_id: &str) -> Option<WorktreeLeaseKind> {
        let entry = {
            let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            map.get(slug).cloned()
        }?;
        let mut slot = entry.lock_slot();
        prune_expired_fences(&mut slot, unix_now_ms());
        slot.leases
            .iter()
            .find(|l| l.run_id == run_id)
            .map(|l| l.kind.clone())
    }

    /// Snapshot of all active/paused/finalizing sibling writer leases excluding `exclude_run_id`.
    pub fn sibling_writer_leases(
        &self,
        slug: &str,
        exclude_run_id: &str,
    ) -> Vec<(String, WorktreeLeaseKind)> {
        let Some(entry) = ({
            let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            map.get(slug).cloned()
        }) else {
            return Vec::new();
        };
        let mut slot = entry.lock_slot();
        prune_expired_fences(&mut slot, unix_now_ms());
        slot.leases
            .iter()
            .filter(|l| l.run_id != exclude_run_id && l.kind.is_writer())
            .map(|l| (l.run_id.clone(), l.kind.clone()))
            .collect()
    }

    /// Snapshot of active/finalizing (non-`Paused`) sibling writer leases excluding `exclude_run_id`.
    pub fn active_non_paused_sibling_writer_leases(
        &self,
        slug: &str,
        exclude_run_id: &str,
    ) -> Vec<(String, WorktreeLeaseKind)> {
        let Some(entry) = ({
            let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            map.get(slug).cloned()
        }) else {
            return Vec::new();
        };
        let mut slot = entry.lock_slot();
        prune_expired_fences(&mut slot, unix_now_ms());
        slot.leases
            .iter()
            .filter(|l| {
                l.run_id != exclude_run_id
                    && l.kind.is_writer()
                    && !matches!(l.lifecycle, LeaseLifecycle::Paused { .. })
            })
            .map(|l| (l.run_id.clone(), l.kind.clone()))
            .collect()
    }

    /// Count of non-paused active/finalizing writer leases excluding `exclude_run_id`.
    pub fn active_non_paused_writers_other_than(
        &self,
        slug: &str,
        exclude_run_id: Option<&str>,
    ) -> usize {
        let Some(entry) = ({
            let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            map.get(slug).cloned()
        }) else {
            return 0;
        };
        let mut slot = entry.lock_slot();
        prune_expired_fences(&mut slot, unix_now_ms());
        let stack_writers = if slot.stack.is_empty() || slot.top_paused {
            0
        } else {
            slot.stack
                .iter()
                .filter(|id| exclude_run_id != Some(id.as_str()))
                .count()
        };
        let lease_writers = slot
            .leases
            .iter()
            .filter(|l| {
                exclude_run_id != Some(l.run_id.as_str())
                    && l.kind.is_writer()
                    && !matches!(l.lifecycle, LeaseLifecycle::Paused { .. })
            })
            .count();
        stack_writers + lease_writers
    }

    /// Waits until all non-paused writers on `slug` finish, then registers `check_run_id`
    /// as an active wave check holding new FIFO writer admission until the returned guard drops.
    pub async fn wait_for_writers_idle_and_hold_wave(
        &self,
        slug: &str,
        check_run_id: &str,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Option<WaveCheckHoldGuard> {
        struct WaitingWaveCleanup {
            entry: Arc<WorktreeLockEntry>,
            check_run_id: String,
            armed: bool,
        }
        impl Drop for WaitingWaveCleanup {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                let mut slot = self.entry.lock_slot();
                if slot.waiting_wave_checks.remove(&self.check_run_id) {
                    drop(slot);
                    self.entry.notify.notify_waiters();
                }
            }
        }

        let entry = self.entry(slug);
        let mut waiting_guard = WaitingWaveCleanup {
            entry: Arc::clone(&entry),
            check_run_id: check_run_id.to_string(),
            armed: false,
        };
        loop {
            if *cancel_rx.borrow() {
                return None;
            }
            let notified = entry.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut slot = entry.lock_slot();
                prune_expired_fences(&mut slot, unix_now_ms());
                let non_paused_writers = slot
                    .leases
                    .iter()
                    .filter(|l| {
                        l.kind.is_writer()
                            && !matches!(l.lifecycle, LeaseLifecycle::Paused { .. })
                    })
                    .count()
                    + usize::from(!slot.stack.is_empty() && !slot.top_paused);
                if non_paused_writers == 0 {
                    slot.waiting_wave_checks.remove(check_run_id);
                    waiting_guard.armed = false;
                    slot.active_wave_checks.insert(check_run_id.to_string());
                    return Some(WaveCheckHoldGuard {
                        entry: Arc::clone(&entry),
                        check_run_id: check_run_id.to_string(),
                    });
                }
                if slot.waiting_wave_checks.insert(check_run_id.to_string()) {
                    waiting_guard.armed = true;
                }
            }
            tokio::select! {
                biased;
                _ = async {
                    while !*cancel_rx.borrow_and_update() {
                        if cancel_rx.changed().await.is_err() {
                            std::future::pending::<()>().await;
                        }
                    }
                } => return None,
                _ = notified => {}
            }
        }
    }

    pub fn is_locked(&self, slug: &str) -> bool {
        self.active_holder_count(slug) > 0
    }

    pub fn has_active_writers(&self, slug: &str) -> bool {
        let Some(entry) = ({
            let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            map.get(slug).cloned()
        }) else {
            return false;
        };
        let mut slot = entry.lock_slot();
        prune_expired_fences(&mut slot, unix_now_ms());
        !slot.stack.is_empty() || slot.leases.iter().any(|l| l.kind.is_writer())
    }

    pub fn active_holder_count(&self, slug: &str) -> usize {
        let entry = {
            let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            map.get(slug).cloned()
        };
        entry.map_or(0, |e| {
            let mut slot = e.lock_slot();
            prune_expired_fences(&mut slot, unix_now_ms());
            slot.stack.len() + slot.leases.len()
        })
    }
}

#[derive(Default)]
struct SlicePermitEntry {
    inner: Mutex<SlicePermitState>,
    notify: Notify,
}

#[derive(Default)]
struct SlicePermitState {
    holders: std::collections::HashSet<String>,
    paused_holders: std::collections::HashSet<String>,
    resume_waiters: usize,
    fresh_waiters: std::collections::VecDeque<u64>,
    next_ticket: u64,
}

/// Per-thread concurrency cap for ephemeral parallel ACP sessions (`max_parallel_slices_per_thread`)
/// supporting deadlock-free permit release and priority re-acquisition across `await_result = true`.
#[derive(Default)]
pub struct SlicePermitPool {
    entries: Mutex<HashMap<String, Arc<SlicePermitEntry>>>,
}

pub struct SlicePermitGuard {
    entry: Arc<SlicePermitEntry>,
    run_id: String,
}

pub struct OwnedSlicePermitYield {
    entry: Arc<SlicePermitEntry>,
    parent_run_id: String,
    cap: usize,
    resumed: bool,
}

impl OwnedSlicePermitYield {
    pub async fn resume(mut self) {
        let cap = self.cap.max(1);
        {
            let mut st = self.entry.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !st.paused_holders.contains(&self.parent_run_id) {
                self.resumed = true;
                return;
            }
            st.resume_waiters += 1;
        }
        loop {
            let notified = self.entry.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = self.entry.inner.lock().unwrap_or_else(|e| e.into_inner());
                if !st.paused_holders.contains(&self.parent_run_id) {
                    st.resume_waiters = st.resume_waiters.saturating_sub(1);
                    self.resumed = true;
                    drop(st);
                    self.entry.notify.notify_waiters();
                    return;
                }
                if st.holders.len() < cap {
                    st.resume_waiters = st.resume_waiters.saturating_sub(1);
                    st.paused_holders.remove(&self.parent_run_id);
                    st.holders.insert(self.parent_run_id.clone());
                    self.resumed = true;
                    drop(st);
                    self.entry.notify.notify_waiters();
                    return;
                }
            }
            notified.await;
        }
    }
}

impl Drop for OwnedSlicePermitYield {
    fn drop(&mut self) {
        if !self.resumed {
            let mut st = self.entry.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.paused_holders.remove(&self.parent_run_id);
            drop(st);
            self.entry.notify.notify_waiters();
        }
    }
}

impl Drop for SlicePermitGuard {
    fn drop(&mut self) {
        let mut st = self.entry.inner.lock().unwrap_or_else(|e| e.into_inner());
        let removed_active = st.holders.remove(&self.run_id);
        let removed_paused = st.paused_holders.remove(&self.run_id);
        if removed_active || removed_paused {
            drop(st);
            self.entry.notify.notify_waiters();
        }
    }
}

impl SlicePermitPool {
    fn entry(&self, conversation_id: &str) -> Arc<SlicePermitEntry> {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(conversation_id.to_string())
            .or_insert_with(|| Arc::new(SlicePermitEntry::default()))
            .clone()
    }

    /// Releases `parent_run_id`'s slice concurrency permit while parked awaiting a child run
    /// so $N$ paused parents at `cap = N` can never deadlock their children (`#895 Major 3`).
    pub fn yield_for_awaited_child(
        &self,
        conversation_id: &str,
        parent_run_id: &str,
        cap: usize,
    ) -> Option<OwnedSlicePermitYield> {
        let entry = {
            let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            map.get(conversation_id).cloned()
        }?;
        let mut st = entry.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.holders.remove(parent_run_id) {
            st.paused_holders.insert(parent_run_id.to_string());
            drop(st);
            entry.notify.notify_waiters();
            Some(OwnedSlicePermitYield {
                entry,
                parent_run_id: parent_run_id.to_string(),
                cap: cap.max(1),
                resumed: false,
            })
        } else {
            None
        }
    }

    pub async fn acquire(
        &self,
        conversation_id: &str,
        run_id: &str,
        cap: usize,
        mut cancel_rx: Option<watch::Receiver<bool>>,
    ) -> Option<SlicePermitGuard> {
        let effective_cap = cap.max(1);
        let entry = self.entry(conversation_id);
        let mut my_ticket: Option<u64> = None;

        struct FreshCleanup {
            entry: Arc<SlicePermitEntry>,
            ticket: Option<u64>,
        }
        impl Drop for FreshCleanup {
            fn drop(&mut self) {
                if let Some(t) = self.ticket.take() {
                    let mut st = self.entry.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(pos) = st.fresh_waiters.iter().position(|x| *x == t) {
                        st.fresh_waiters.remove(pos);
                        drop(st);
                        self.entry.notify.notify_waiters();
                    }
                }
            }
        }
        let mut cleanup = FreshCleanup {
            entry: Arc::clone(&entry),
            ticket: None,
        };

        loop {
            if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                return None;
            }
            let notified = entry.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = entry.inner.lock().unwrap_or_else(|e| e.into_inner());
                if my_ticket.is_none() {
                    st.next_ticket += 1;
                    let t = st.next_ticket;
                    st.fresh_waiters.push_back(t);
                    my_ticket = Some(t);
                    cleanup.ticket = Some(t);
                }
                let is_front = st.fresh_waiters.front().copied() == my_ticket;
                if is_front && st.resume_waiters == 0 && st.holders.len() < effective_cap {
                    st.fresh_waiters.pop_front();
                    cleanup.ticket = None;
                    st.holders.insert(run_id.to_string());
                    return Some(SlicePermitGuard {
                        entry: Arc::clone(&entry),
                        run_id: run_id.to_string(),
                    });
                }
            }
            let cancel_fut = async {
                match cancel_rx.as_mut() {
                    Some(rx) => {
                        while !*rx.borrow_and_update() {
                            if rx.changed().await.is_err() {
                                std::future::pending::<()>().await;
                            }
                        }
                    }
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                _ = cancel_fut => return None,
                _ = notified => {}
            }
        }
    }
}

#[derive(Clone)]
pub struct HubServices {
    pub project_root: PathBuf,
    pub data_dir: PathBuf,
    pub config: Arc<RwLock<ProjectConfig>>,
    pub store: Store,
    pub blobs: BlobStore,
    pub attachment_blobs: BlobStore,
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
    pub slice_permits: Arc<SlicePermitPool>,
    pub active_runs: Arc<Mutex<HashMap<String, ActiveRunState>>>,
    /// Project-wide Away mode, persisted in the local store (`project_settings.away_mode`).
    pub away_mode: Arc<AtomicBool>,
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
            attachment_blobs: self.attachment_blobs.clone(),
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
            slice_permits: Arc::clone(&self.slice_permits),
            active_runs: Arc::clone(&self.active_runs),
            away_mode: Arc::clone(&self.away_mode),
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
    pub attachment_blobs: BlobStore,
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
    pub slice_permits: Arc<SlicePermitPool>,
    pub active_runs: Arc<Mutex<HashMap<String, ActiveRunState>>>,
    /// Project-wide Away mode, persisted in the local store (`project_settings.away_mode`).
    pub away_mode: Arc<AtomicBool>,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigReloadReport {
    pub project: String,
    pub config_path: String,
    pub changed_sections: Vec<String>,
    pub sessions_reset: bool,
}

fn json_diff<T: Serialize>(a: &T, b: &T) -> bool {
    serde_json::to_value(a).ok() != serde_json::to_value(b).ok()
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
        let slice_permits = Arc::new(SlicePermitPool::default());
        let api_token = Arc::new(api_token);
        let allowed_origins = Arc::new(allowed_origins);
        let services = Arc::new(ServiceManager::new(project_id(&project_root)));
        let repo_analysis = Arc::new(RepoAnalysisManager::new(&project_root, &data_dir, &config));
        let attachment_blobs = BlobStore::open(data_dir.join("attachments"))
            .unwrap_or_else(|_| blobs.clone());
        let away_mode = store
            .get_setting(AWAY_MODE_SETTING)
            .ok()
            .flatten()
            .is_some_and(|v| v == "true");
        let state = Self {
            project_root,
            data_dir,
            config: register_open_config(config, &sessions),
            store,
            blobs,
            attachment_blobs,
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
            slice_permits,
            active_runs: Arc::new(Mutex::new(HashMap::new())),
            away_mode: Arc::new(AtomicBool::new(away_mode)),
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
            attachment_blobs: state.attachment_blobs.clone(),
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
            slice_permits: Arc::clone(&state.slice_permits),
            active_runs: Arc::clone(&state.active_runs),
            away_mode: Arc::clone(&state.away_mode),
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

    pub fn away_mode(&self) -> bool {
        self.away_mode.load(Ordering::SeqCst)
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

    pub fn active_local_worktree_slugs(&self) -> std::collections::HashSet<String> {
        let runs = self.active_runs.lock().unwrap();
        runs.values()
            .filter(|r| r.view.runner_node == "local")
            .map(|r| r.view.worktree.clone())
            .collect()
    }

    /// Sweeps staged attachments across local worktrees using the configured TTL and byte cap,
    /// skipping any worktree with an active local run.
    pub fn sweep_staged_attachments(&self) -> anyhow::Result<args0_acp::worktree::StagedSweepReport> {
        let cfg = self.config_snapshot();
        let ttl = std::time::Duration::from_secs(cfg.attachments.staged_ttl_hours.saturating_mul(3600));
        let max_bytes = cfg.attachments.staged_max_bytes;
        let active = self.active_local_worktree_slugs();
        self.worktrees.sweep_staged_attachments(ttl, max_bytes, &active)
    }

    /// Runs mark-and-sweep GC on canonical attachment blobs, preserving all hashes referenced
    /// by live SQLite messages, queued turns, and `extra_live_hashes`, and respecting
    /// `orphan_grace_secs`.
    pub fn run_attachment_gc(
        &self,
        extra_live_hashes: &std::collections::HashSet<String>,
    ) -> anyhow::Result<args0_store::blobs::BlobGcReport> {
        let cfg = self.config_snapshot();
        let mut live = self.store.list_referenced_attachment_blobs()?;
        live.extend(self.thread_queue.referenced_attachment_blobs());
        live.extend(extra_live_hashes.iter().cloned());
        let grace = std::time::Duration::from_secs(cfg.attachments.orphan_grace_secs);
        self.attachment_blobs.gc(&live, grace)
    }

    /// Ensures all attachments referenced by `conversation_id` are materialized in
    /// `<worktree_path>/.args0/attachments/<conversation_id>/`. Missing staged files are
    /// transparently restored from `self.attachment_blobs`. Returns the number of files restored.
    #[allow(dead_code)]
    pub fn rematerialize_conversation_attachments(
        &self,
        worktree_path: &Path,
        conversation_id: &str,
    ) -> usize {
        let Ok(refs) = self.store.list_conversation_attachment_refs(conversation_id) else {
            return 0;
        };
        let mut restored = 0usize;
        for att in refs {
            let staged_name = att.staged_filename();
            let Ok(conv_dir) = self
                .worktrees
                .staged_attachments_for_conversation(worktree_path, conversation_id)
            else {
                continue;
            };
            let dest = conv_dir.join(&staged_name);
            if dest.is_file() {
                continue;
            }
            match self.attachment_blobs.get(&att.blob_hash) {
                Ok(bytes) => {
                    match self.worktrees.stage_attachment_bytes(
                        worktree_path,
                        conversation_id,
                        &staged_name,
                        &bytes,
                    ) {
                        Ok(_) => restored += 1,
                        Err(err) => tracing::warn!(
                            %conversation_id,
                            blob = %att.blob_hash,
                            error = %err,
                            "failed to re-materialize staged attachment"
                        ),
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        %conversation_id,
                        blob = %att.blob_hash,
                        error = %err,
                        "canonical attachment blob missing during re-materialization"
                    );
                }
            }
        }
        restored
    }

    /// True when any writer lease (`ScopedWrite` / `ExclusiveWrite`), `Finalizing` cleanup,
    /// remote fence, or exclusive scratch/admin lock is active on `slug`. Pure `ReadOnly`
    /// runs (e.g. `/plan @Planner`) do not block promoting/committing already-finished edits.
    pub fn has_active_writer_in_worktree(&self, slug: &str) -> bool {
        if self.worktree_locks.has_active_writers(slug) {
            return true;
        }
        let runs = self.active_runs.lock().unwrap();
        runs.values().any(|r| {
            r.view.worktree == slug
                && r.view.lease_mode.as_deref() != Some("read-only")
        })
    }

    /// Re-reads and validates `.args0/config.toml` and the user-level `config.toml` layer,
    /// swaps the in-memory `ProjectConfig` atomically, reconciles stateful subsystems, and
    /// broadcasts WebSocket update events.
    pub async fn reload_config(&self) -> anyhow::Result<ConfigReloadReport> {
        let user_config_path = self
            .config
            .read()
            .unwrap()
            .acp
            .layers
            .as_ref()
            .map(|l| l.user_config_path.clone())
            .unwrap_or_else(args0_user_config_path);
        let agents_dir = self.agents_dir.clone();
        self.reload_config_with(&user_config_path, &agents_dir)
            .await
    }

    pub(crate) async fn reload_config_with(
        &self,
        user_config_path: &Path,
        agents_dir: &Path,
    ) -> anyhow::Result<ConfigReloadReport> {
        let new_cfg =
            ProjectConfig::load_layered_with(&self.project_root, user_config_path, agents_dir)?;

        let old_cfg = {
            let mut guard = self.config.write().unwrap();
            let old = guard.clone();
            *guard = new_cfg.clone();
            old
        };

        let mut changed_sections = Vec::new();
        let project_changed = old_cfg.project_name != new_cfg.project_name
            || old_cfg.profile != new_cfg.profile
            || old_cfg.git_policy != new_cfg.git_policy
            || old_cfg.context_files != new_cfg.context_files
            || old_cfg.allowed_paths != new_cfg.allowed_paths
            || old_cfg.ignore_paths != new_cfg.ignore_paths
            || json_diff(&old_cfg.worktree, &new_cfg.worktree);
        if project_changed {
            changed_sections.push("project".to_string());
        }

        let roles_changed = json_diff(&old_cfg.roles, &new_cfg.roles)
            || old_cfg.default_role != new_cfg.default_role
            || old_cfg.verify_role != new_cfg.verify_role
            || old_cfg.worktree_scope != new_cfg.worktree_scope;
        if roles_changed {
            changed_sections.push("roles".to_string());
        }

        let old_provider_specs = provider_specs(&old_cfg.acp);
        let new_provider_specs = provider_specs(&new_cfg.acp);
        let acp_specs_changed = old_provider_specs != new_provider_specs;
        let acp_changed = acp_specs_changed
            || old_cfg.acp.auto_approve_permissions != new_cfg.acp.auto_approve_permissions;
        if acp_changed {
            changed_sections.push("acp".to_string());
        }

        let mcp_changed = json_diff(&old_cfg.mcp, &new_cfg.mcp);
        if mcp_changed {
            changed_sections.push("mcp".to_string());
        }

        if json_diff(&old_cfg.delegation, &new_cfg.delegation) {
            changed_sections.push("delegation".to_string());
        }

        let optimizer_changed = json_diff(&old_cfg.optimizer, &new_cfg.optimizer);
        if optimizer_changed {
            changed_sections.push("optimizer".to_string());
        }

        if json_diff(&old_cfg.kernel, &new_cfg.kernel) {
            changed_sections.push("kernel".to_string());
        }
        if json_diff(&old_cfg.artifacts, &new_cfg.artifacts) {
            changed_sections.push("artifacts".to_string());
        }
        if json_diff(&old_cfg.attachments, &new_cfg.attachments) {
            changed_sections.push("attachments".to_string());
        }

        let backup_changed = json_diff(&old_cfg.backup, &new_cfg.backup);
        if backup_changed {
            changed_sections.push("backup".to_string());
        }

        let runners_changed = json_diff(&old_cfg.runners, &new_cfg.runners);
        if runners_changed {
            changed_sections.push("runners".to_string());
        }

        let checks_changed = json_diff(&old_cfg.checks, &new_cfg.checks);
        if checks_changed {
            changed_sections.push("checks".to_string());
        }

        let services_changed = json_diff(&old_cfg.services, &new_cfg.services);
        if services_changed {
            changed_sections.push("services".to_string());
        }

        if json_diff(&old_cfg.workflow, &new_cfg.workflow) {
            changed_sections.push("workflow".to_string());
        }

        // Collect modified or removed roles for targeted warm-session invalidation.
        let mut changed_or_removed_roles = Vec::new();
        if roles_changed {
            let new_roles_by_name: HashMap<String, &Role> = new_cfg
                .roles
                .iter()
                .map(|r| (r.name.to_ascii_lowercase(), r))
                .collect();
            for old_role in &old_cfg.roles {
                let key = old_role.name.to_ascii_lowercase();
                match new_roles_by_name.get(&key) {
                    None => changed_or_removed_roles.push(old_role.name.clone()),
                    Some(new_role) if json_diff(old_role, new_role) => {
                        changed_or_removed_roles.push(old_role.name.clone());
                    }
                    _ => {}
                }
            }
        }

        // Reconcile stateful subsystems.
        if runners_changed {
            self.runners.sync_from_config(&new_cfg.runners);
        }
        if backup_changed {
            self.backups.notify_config_changed();
        }
        let repo_analysis_changed = old_cfg.ignore_paths != new_cfg.ignore_paths
            || json_diff(
                &old_cfg.optimizer.entry_points,
                &new_cfg.optimizer.entry_points,
            );
        if repo_analysis_changed {
            self.repo_analysis.wake();
        }

        // Reconcile ACP catalogs and quotas for added, removed, or command-changed providers.
        if acp_specs_changed {
            let old_map: HashMap<String, args0_core::config::AcpCommandSpec> =
                old_provider_specs.into_iter().collect();
            let new_map: HashMap<String, args0_core::config::AcpCommandSpec> =
                new_provider_specs.into_iter().collect();

            for old_name in old_map.keys() {
                if !new_map.contains_key(old_name)
                    && !matches!(old_name.as_str(), "agy" | "claude-code" | "codex")
                {
                    self.remove_catalog(old_name);
                    self.remove_quota(old_name);
                }
            }

            let availability = probe_availability(&new_cfg.acp);
            let mut to_probe: Vec<(String, args0_core::config::AcpCommandSpec)> = Vec::new();
            for (name, new_spec) in &new_map {
                let changed = old_map.get(name) != Some(new_spec);
                if !changed {
                    continue;
                }
                let effective = match name.as_str() {
                    "claude-code" => {
                        resolve_effective_command(&new_cfg.acp, &AcpProvider::ClaudeCode)
                            .unwrap_or_else(|| new_spec.clone())
                    }
                    _ => new_spec.clone(),
                };
                let available = match name.as_str() {
                    "agy" => availability.agy,
                    "claude-code" => availability.claude_code,
                    "codex" => availability.codex,
                    _ => binary_exists(&effective.program),
                };
                let mut cat = ProviderCatalog::unprobed(name, &effective.program, available);
                cat.probing = available;
                self.set_catalog(cat);
                self.set_quota(ProviderQuota::initial(name, available));
                if available {
                    to_probe.push((name.clone(), effective));
                }
            }

            for (name, spec) in to_probe {
                let st = self.clone();
                tokio::spawn(async move {
                    let cat = probe_provider_catalog(
                        &name,
                        &spec,
                        &st.project_root,
                        &HashMap::new(),
                        std::time::Duration::from_secs(20),
                    )
                    .await;
                    st.set_catalog(cat.clone());
                    st.broadcast_json(&serde_json::json!({
                        "type": "provider_catalog",
                        "catalog": cat,
                    }));
                    crate::api::sync_quota_after_catalog_probe(&st, &name, &spec, &cat).await;
                });
            }
        }

        // Reset warm ACP sessions asynchronously so in-flight turns never stall reload.
        let sessions_reset =
            acp_specs_changed || mcp_changed || !changed_or_removed_roles.is_empty();
        if acp_specs_changed || mcp_changed {
            let sessions = Arc::clone(&self.sessions);
            tokio::spawn(async move {
                sessions.reset_all_sessions().await;
            });
        } else if !changed_or_removed_roles.is_empty() {
            let sessions = Arc::clone(&self.sessions);
            let store = self.store.clone();
            tokio::spawn(async move {
                for role in changed_or_removed_roles {
                    sessions.reset_all_sessions_for_role(&role).await;
                    let _ = store.delete_agent_sessions_for_role(&role);
                }
            });
        }

        // Broadcast WebSocket events to connected clients.
        let cfg_path = self.project_root.join(".args0").join("config.toml");
        let config_exists = cfg_path.is_file();
        let runners = self.runners.snapshot_views(self).await;
        let backup_status = self.backups.status(self);
        self.broadcast_json(&serde_json::json!({
            "type": "config_reloaded",
            "project": new_cfg.project_name,
            "profile": new_cfg.profile,
            "config_exists": config_exists,
            "git_policy": new_cfg.git_policy,
            "worktree_scope": new_cfg.worktree_scope,
            "default_role": new_cfg.default_role,
            "verify_role": new_cfg.effective_verify_role(),
            "config_path": cfg_path.to_string_lossy(),
            "kernel_enabled": new_cfg.kernel.enabled,
            "artifacts_enabled": new_cfg.artifacts.enabled,
            "worktree_config": new_cfg.worktree,
            "roles": new_cfg.roles,
            "acp": self.acp_availability(),
            "provider_catalogs": self.snapshot_catalogs(),
            "provider_quotas": self.snapshot_quotas(),
            "delegation_config": new_cfg.delegation,
            "mcp_config": new_cfg.mcp,
            "runners": runners,
            "optimizer_summary": {
                "daily_token_budget": new_cfg.optimizer.daily_token_budget,
                "external_plugin_configured": new_cfg
                    .optimizer
                    .external_plugin_cmd
                    .as_ref()
                    .is_some_and(|c| !c.is_empty()),
            },
            "backup_status": backup_status,
            "changed_sections": changed_sections,
        }));

        // Protected events: filtered by `is_protected_event` for unauthenticated WS clients.
        if checks_changed {
            self.broadcast_json(&serde_json::json!({
                "type": "checks_config_updated",
                "checks": new_cfg.checks,
            }));
        }
        if services_changed {
            self.broadcast_json(&serde_json::json!({
                "type": "services_config_updated",
                "services": new_cfg.services,
            }));
        }

        Ok(ConfigReloadReport {
            project: new_cfg.project_name,
            config_path: cfg_path.to_string_lossy().into_owned(),
            changed_sections,
            sessions_reset,
        })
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

    #[tokio::test]
    async fn worktree_lease_pool_enforces_disjoint_scopes_paused_lineage_carving_fifo_and_drop_recovery() {
        let pool = Arc::new(WorktreeLockPool::default());

        // 1. ExclusiveWrite parent + concurrent ReadOnly Planner run simultaneously.
        let mut parent = pool
            .acquire_lease(
                "thread-t1",
                "run-parent",
                None,
                "Planner",
                false,
                0,
                WorktreeLeaseKind::ExclusiveWrite {
                    carved_to_children: Vec::new(),
                },
                None,
                None,
                |_| {},
            )
            .await
            .unwrap();
        let ro = pool
            .acquire_lease(
                "thread-t1",
                "run-readonly",
                None,
                "Planner",
                false,
                0,
                WorktreeLeaseKind::ReadOnly,
                None,
                None,
                |_| {},
            )
            .await
            .unwrap();
        assert!(pool.has_active_writers("thread-t1"));
        drop(ro);

        // 2. Dynamic background carving lets two disjoint ScopedWrite children start immediately,
        //    while rejecting an overlapping 3rd sibling carve from the same parent.
        pool.carve_for_background_child(
            "thread-t1",
            "run-parent",
            &["crates/args0-core/**".to_string()],
        )
        .unwrap();
        pool.carve_for_background_child("thread-t1", "run-parent", &["web/**".to_string()])
            .unwrap();
        assert!(pool
            .carve_for_background_child(
                "thread-t1",
                "run-parent",
                &["WEB/src/**".to_string()]
            )
            .is_err());

        let mut slice_a = pool
            .acquire_lease(
                "thread-t1",
                "run-slice-a",
                Some("run-parent"),
                "Coder",
                false,
                0,
                WorktreeLeaseKind::ScopedWrite {
                    globs: vec!["crates/args0-core/**".to_string()],
                },
                None,
                None,
                |_| {},
            )
            .await
            .unwrap();
        let mut slice_b = pool
            .acquire_lease(
                "thread-t1",
                "run-slice-b",
                Some("run-parent"),
                "Coder",
                false,
                0,
                WorktreeLeaseKind::ScopedWrite {
                    globs: vec!["web/**".to_string()],
                },
                None,
                None,
                |_| {},
            )
            .await
            .unwrap();

        // 3. Paused parent yielding to awaited child blocks an outsider writer while admitting child + grandchild.
        parent.mark_finalized();
        drop(parent);
        slice_b.mark_finalized();
        drop(slice_b);

        let outsider_entered = Arc::new(AtomicBool::new(false));
        let outsider_flag = Arc::clone(&outsider_entered);
        let pool_out = Arc::clone(&pool);
        let outsider_task = tokio::spawn(async move {
            let mut g = pool_out
                .acquire_lease(
                    "thread-t1",
                    "run-outsider",
                    None,
                    "Coder",
                    false,
                    0,
                    WorktreeLeaseKind::ScopedWrite {
                        globs: vec!["crates/args0-core/src/lib.rs".to_string()],
                    },
                    None,
                    None,
                    |_| {},
                )
                .await
                .unwrap();
            outsider_flag.store(true, Ordering::SeqCst);
            g.mark_finalized();
        });
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        assert!(!outsider_entered.load(Ordering::SeqCst));

        // Slice A pauses for awaited child -> outsider STILL blocked, child & grandchild admitted!
        let yield_a = pool
            .yield_for_child_target("thread-t1", "run-slice-a", "run-child")
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        assert!(!outsider_entered.load(Ordering::SeqCst));

        let mut child_g = pool
            .acquire_lease(
                "thread-t1",
                "run-child",
                Some("run-slice-a"),
                "Coder",
                false,
                0,
                WorktreeLeaseKind::ScopedWrite {
                    globs: vec!["crates/args0-core/src/lib.rs".to_string()],
                },
                None,
                None,
                |_| {},
            )
            .await
            .unwrap();
        child_g.mark_finalized();
        drop(child_g);
        yield_a.resume().await;
        assert!(!outsider_entered.load(Ordering::SeqCst));

        // 4. Unpolled FinalizingCleanupGuard dropped immediately (simulating runtime shutdown / cancelled spawn)
        //    sets `needs_resync = true`, removes the lease, and wakes FIFO outsider without hanging!
        slice_a.set_unfinalized_reconciler(|cleanup_guard| {
            // Drop `cleanup_guard` without polling or calling `mark_reconciled()`!
            drop(cleanup_guard);
        });
        drop(slice_a);

        outsider_task.await.unwrap();
        assert!(outsider_entered.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn review_906_uncarve_fifo_non_carved_deferred_resync_and_remote_fence_clear() {
        let pool = Arc::new(WorktreeLockPool::default());

        // 1. Minor #6: background carve is automatically released when child completes,
        //    allowing parent to re-delegate the same `write_paths` slice.
        let mut parent = pool
            .acquire_lease(
                "thread-906",
                "parent-1",
                None,
                "Planner",
                false,
                0,
                WorktreeLeaseKind::ExclusiveWrite {
                    carved_to_children: Vec::new(),
                },
                None,
                None,
                |_| {},
            )
            .await
            .unwrap();
        pool.carve_for_background_child_run(
            "thread-906",
            "parent-1",
            Some("child-1"),
            &["web/**".to_string()],
        )
        .unwrap();
        let mut child1 = pool
            .acquire_lease(
                "thread-906",
                "child-1",
                Some("parent-1"),
                "Coder",
                false,
                0,
                WorktreeLeaseKind::ScopedWrite {
                    globs: vec!["web/**".to_string()],
                },
                None,
                None,
                |_| {},
            )
            .await
            .unwrap();
        child1.mark_finalized();
        drop(child1);

        // Re-carving `web/**` now succeeds because `child-1` completion released the carve!
        pool.carve_for_background_child_run(
            "thread-906",
            "parent-1",
            Some("child-2"),
            &["web/**".to_string()],
        )
        .unwrap();
        let guard = ChildCarveGuard {
            pool: Arc::clone(&pool),
            slug: "thread-906".into(),
            child_run_id: "child-2".into(),
        };
        // Cancellation before the child even polls its lease acquisition.
        drop(async move { drop(guard) });
        assert_eq!(
            pool.lease_for_run("thread-906", "parent-1"),
            Some(WorktreeLeaseKind::ExclusiveWrite {
                carved_to_children: Vec::new()
            })
        );
        parent.mark_finalized();
        drop(parent);

        // 2. Minor #8: a writer child of a ReadOnly parent does NOT bypass queued FIFO writers
        //    or active wave checks.
        let ro_parent = pool
            .acquire_lease(
                "thread-906",
                "ro-parent",
                None,
                "Planner",
                false,
                0,
                WorktreeLeaseKind::ReadOnly,
                None,
                None,
                |_| {},
            )
            .await
            .unwrap();
        let (_c_tx, c_rx) = watch::channel(false);
        let wave_hold = pool
            .wait_for_writers_idle_and_hold_wave("thread-906", "chk-wave-1", c_rx)
            .await
            .unwrap();
        let child_entered = Arc::new(AtomicBool::new(false));
        let child_flag = Arc::clone(&child_entered);
        let pool_c = Arc::clone(&pool);
        let child_task = tokio::spawn(async move {
            let mut g = pool_c
                .acquire_lease(
                    "thread-906",
                    "ro-writer-child",
                    Some("ro-parent"),
                    "Coder",
                    false,
                    0,
                    WorktreeLeaseKind::ScopedWrite {
                        globs: vec!["src/**".to_string()],
                    },
                    None,
                    None,
                    |_| {},
                )
                .await
                .unwrap();
            child_flag.store(true, Ordering::SeqCst);
            g.mark_finalized();
        });
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        assert!(
            !child_entered.load(Ordering::SeqCst),
            "writer child of ReadOnly parent must wait for active wave checks"
        );
        drop(wave_hold);
        child_task.await.unwrap();
        assert!(child_entered.load(Ordering::SeqCst));
        drop(ro_parent);

        // 3. Major #3 & #4: `bump_checkout_generation` advances epoch even while `finalize_lock`
        //    is held, and an un-reconciled `FinalizingCleanupGuard` defers `baseline_epoch` bump
        //    until sibling writers drain.
        let (_, epoch0) = pool.baseline_epoch_status("thread-906");
        {
            let _held_finalize = pool.finalize_lock("thread-906").await;
            let new_gen = pool.bump_checkout_generation("thread-906");
            let (g_after, epoch1) = pool.baseline_epoch_status("thread-906");
            assert_eq!(g_after, new_gen);
            assert!(epoch1 > epoch0, "bump_checkout_generation must not lose reset when finalize_lock is busy");
        }
        let mut sib1 = pool
            .acquire_lease(
                "thread-906",
                "sib-1",
                None,
                "Coder",
                false,
                0,
                WorktreeLeaseKind::ScopedWrite {
                    globs: vec!["a/**".to_string()],
                },
                None,
                None,
                |_| {},
            )
            .await
            .unwrap();
        let mut sib2 = pool
            .acquire_lease(
                "thread-906",
                "sib-2",
                None,
                "Coder",
                false,
                0,
                WorktreeLeaseKind::ScopedWrite {
                    globs: vec!["b/**".to_string()],
                },
                None,
                None,
                |_| {},
            )
            .await
            .unwrap();
        let (_, epoch_active) = pool.baseline_epoch_status("thread-906");
        sib2.set_unfinalized_reconciler(|cleanup_guard| drop(cleanup_guard));
        drop(sib2);
        let (_, epoch_while_sib1_alive) = pool.baseline_epoch_status("thread-906");
        assert_eq!(
            epoch_while_sib1_alive, epoch_active,
            "baseline_epoch must NOT advance while sibling writer sib-1 is still active"
        );
        sib1.mark_finalized();
        drop(sib1);
        let (_, epoch_after_drain) = pool.baseline_epoch_status("thread-906");
        assert!(
            epoch_after_drain > epoch_while_sib1_alive,
            "baseline_epoch must advance once active writers drain"
        );

        // 4. Minor #9: `clear_confirmed_remote_fences` releases `RemoteFencing` early.
        let remote_w = pool
            .acquire_lease(
                "thread-906",
                "remote-run-1",
                None,
                "Coder",
                true,
                60_000,
                WorktreeLeaseKind::ExclusiveWrite {
                    carved_to_children: Vec::new(),
                },
                None,
                None,
                |_| {},
            )
            .await
            .unwrap();
        remote_w.set_remote_runner_node("gpu-box");
        drop(remote_w); // unfinalized -> enters RemoteFencing for 60s
        assert!(pool.has_active_writers("thread-906"));
        pool.clear_confirmed_remote_fences("gpu-box", &[]);
        assert!(!pool.has_active_writers("thread-906"));
    }

    #[tokio::test]
    async fn slice_permit_pool_releases_and_resumes_across_four_nested_awaited_parents() {
        let permits = Arc::new(SlicePermitPool::default());
        let cap = 4;
        let mut parent_guards = Vec::new();
        for i in 0..cap {
            let pid = format!("parent-{i}");
            parent_guards.push((pid.clone(), permits.acquire("conv-1", &pid, cap, None).await.unwrap()));
        }

        // All 4 parents yield for awaited children simultaneously -> all 4 children acquire permits without deadlock!
        let mut tasks = Vec::new();
        for (i, (pid, pg)) in parent_guards.into_iter().enumerate() {
            let p_pool = Arc::clone(&permits);
            tasks.push(tokio::spawn(async move {
                let y = p_pool.yield_for_awaited_child("conv-1", &pid, cap).unwrap();
                let cid = format!("child-{i}");
                let child = p_pool.acquire("conv-1", &cid, cap, None).await.unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                drop(child);
                y.resume().await;
                drop(pg);
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
    }

    #[test]
    fn attachment_lifecycle_gc_and_rematerialize() {
        let root = std::env::temp_dir().join(format!(
            "args0-server-att-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&data).unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.attachments.orphan_grace_secs = 0;
        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);

        let conv = state.store.create_conversation(None, "att-test").unwrap();
        let live_bytes = b"live document content";
        let queued_bytes = b"queued document content";
        let orphan_bytes = b"orphan document content";

        let live_hash = state.attachment_blobs.put(live_bytes).unwrap();
        let queued_hash = state.attachment_blobs.put(queued_bytes).unwrap();
        let orphan_hash = state.attachment_blobs.put(orphan_bytes).unwrap();

        let mut meta = HashMap::new();
        meta.insert(
            "attachments".to_string(),
            serde_json::json!([{
                "id": "a1",
                "name": "spec.txt",
                "sha256": live_hash
            }]),
        );
        state
            .store
            .insert_message_with_incarnation(
                &conv.id,
                args0_core::models::MessageKind::Invocation,
                None,
                "check spec",
                &[],
                None,
                None,
                None,
                &meta,
            )
            .unwrap();

        let mut extra_live = std::collections::HashSet::new();
        extra_live.insert(queued_hash.clone());
        let report = state.run_attachment_gc(&extra_live).unwrap();
        assert_eq!(report.deleted_blobs, 1);
        assert!(state.attachment_blobs.exists(&live_hash));
        assert!(state.attachment_blobs.exists(&queued_hash));
        assert!(!state.attachment_blobs.exists(&orphan_hash));

        // Transparent re-materialization after staged file eviction.
        let staged_path = state
            .worktrees
            .staged_attachments_for_conversation(&repo, &conv.id)
            .unwrap()
            .join("a1-spec.txt");
        assert!(!staged_path.exists());
        let restored = state.rematerialize_conversation_attachments(&repo, &conv.id);
        assert_eq!(restored, 1);
        assert_eq!(std::fs::read(&staged_path).unwrap(), live_bytes);

        // Cleanup on conversation deletion.
        let removed = state.worktrees.cleanup_staged_attachments_all_worktrees(&conv.id);
        assert_eq!(removed, 1);
        assert!(!staged_path.exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
