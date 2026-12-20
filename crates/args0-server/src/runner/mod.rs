pub mod daemon;
pub mod protocol;
pub mod remote;

use crate::runner::protocol::{
    detect_hardware_info, RunnerDispatchOutcome, RunnerDispatchRequest, RunnerKernelOp,
    RunnerKernelReply, RunnerNodeStatus, RunnerStreamEvent,
};
use crate::runner::remote::RemoteRunnerNode;
use crate::state::AppState;
use anyhow::Result;
use args0_acp::client::{PermissionDecision, PermissionRequest};
use args0_acp::worktree::{WorktreeInfo, WorktreeStatusDetail};
use args0_core::config::{RunnerNodeConfig, RunnerTransport};
use args0_core::interaction::{QuestionPrompt, QuestionResponse};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub type PermissionCallback = Arc<
    dyn Fn(PermissionRequest) -> Pin<Box<dyn Future<Output = PermissionDecision> + Send>>
        + Send
        + Sync,
>;

pub type QuestionCallback = Arc<
    dyn Fn(QuestionPrompt) -> Pin<Box<dyn Future<Output = QuestionResponse> + Send>>
        + Send
        + Sync,
>;

/// Mid-turn user messages carried in a remote MCP tool result.
pub trait PendingDelivery: Send {
    /// Called right before the result frame is written (with the writer held). `true` if
    /// still deliverable, and from then on the transport owns it until `settle` (the run
    /// ending won't requeue it); `false` if it was released or cleared: send the fallback.
    fn begin_transmit(&self) -> bool;
    /// Called after the write: confirms on success, requeues the messages on failure.
    fn settle(self: Box<Self>, sent: bool);
}

/// A hub MCP tool result for a remote runner. If it carries a mid-turn delivery, `value`
/// includes the messages and `fallback` is the plain tool result to send instead when the
/// delivery is no longer live at write time.
pub struct McpToolReply {
    pub value: Value,
    pub fallback: Option<Value>,
    pub delivery: Option<Box<dyn PendingDelivery>>,
}

impl McpToolReply {
    pub fn plain(value: Value) -> Self {
        Self {
            value,
            fallback: None,
            delivery: None,
        }
    }

    /// Picks what to write *now* (call with the writer already held): the value with its
    /// delivery if that is still live, otherwise the plain fallback. Returns the delivery
    /// to settle after the write.
    pub fn into_sendable(self) -> (Value, Option<Box<dyn PendingDelivery>>) {
        match self.delivery {
            Some(d) if d.begin_transmit() => (self.value, Some(d)),
            Some(_) => (self.fallback.unwrap_or(self.value), None),
            None => (self.value, None),
        }
    }
}

pub type McpToolCallback = Arc<
    dyn Fn(String, Value, String) -> Pin<Box<dyn Future<Output = McpToolReply> + Send>>
        + Send
        + Sync,
>;

/// Pluggable execution target (`local` hub or remote machine daemon over TCP/SSH/stdio).
#[allow(dead_code)]
pub trait RunnerNode: Send + Sync {
    fn id(&self) -> &str;
    fn label(&self) -> &str;
    fn is_local(&self) -> bool;

    fn probe(&self) -> BoxFuture<'_, Result<RunnerNodeStatus>>;

    fn execute_dispatch(
        &self,
        req: RunnerDispatchRequest,
        cancel_rx: watch::Receiver<bool>,
        event_tx: mpsc::UnboundedSender<RunnerStreamEvent>,
        perm_handler: PermissionCallback,
        question_handler: QuestionCallback,
        mcp_handler: McpToolCallback,
    ) -> BoxFuture<'_, Result<RunnerDispatchOutcome>>;

    fn delete_conversation<'a>(
        &'a self,
        conversation_id: &'a str,
        conversation_incarnation: Option<&'a str>,
    ) -> BoxFuture<'a, Result<()>>;
    fn reset_session<'a>(
        &'a self,
        conversation_id: &'a str,
        role: &'a str,
        binding_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<()>>;
    fn list_worktrees(&self) -> BoxFuture<'_, Result<Vec<WorktreeInfo>>>;
    fn worktree_status<'a>(
        &'a self,
        slug: &'a str,
        allowed_paths: &'a [String],
        ignore_paths: &'a [String],
    ) -> BoxFuture<'a, Result<WorktreeStatusDetail>>;
    fn kernel_op(&self, op: RunnerKernelOp) -> BoxFuture<'_, Result<RunnerKernelReply>>;
}

/// Safe UI/API view of a configured runner node (secret `auth_token` is never serialized).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerNodeView {
    pub id: String,
    pub name: String,
    pub is_local: bool,
    pub enabled: bool,
    pub transport: Option<RunnerTransport>,
    pub auth_token_env: Option<String>,
    pub has_auth_token: bool,
    pub tags: Vec<String>,
    pub timeout_secs: u64,
    pub status: Option<RunnerNodeStatus>,
}

pub struct RunnerManager {
    hub_project: String,
    remotes: Mutex<HashMap<String, Arc<RemoteRunnerNode>>>,
    configs: Mutex<Vec<RunnerNodeConfig>>,
    statuses: Mutex<HashMap<String, RunnerNodeStatus>>,
}

impl RunnerManager {
    pub fn new(hub_project: impl Into<String>, configs: &[RunnerNodeConfig]) -> Self {
        let mgr = Self {
            hub_project: hub_project.into(),
            remotes: Mutex::new(HashMap::new()),
            configs: Mutex::new(Vec::new()),
            statuses: Mutex::new(HashMap::new()),
        };
        mgr.sync_from_config(configs);
        mgr
    }

    pub fn sync_from_config(&self, configs: &[RunnerNodeConfig]) {
        let mut remote_map = self.remotes.lock().unwrap();
        let mut cfg_list = self.configs.lock().unwrap();
        let mut status_map = self.statuses.lock().unwrap();

        remote_map.clear();
        *cfg_list = configs.to_vec();

        let mut keep_keys = Vec::with_capacity(configs.len());
        for c in configs {
            let key = c.id.to_ascii_lowercase();
            keep_keys.push(key.clone());
            remote_map.insert(
                key,
                Arc::new(RemoteRunnerNode::new(c.clone(), self.hub_project.clone())),
            );
        }
        status_map.retain(|k, _| keep_keys.contains(k));
    }

    pub fn get_remote(&self, id: &str) -> Option<Arc<RemoteRunnerNode>> {
        let key = id.trim().to_ascii_lowercase();
        self.remotes.lock().unwrap().get(&key).cloned()
    }

    pub fn record_status(&self, id: &str, status: RunnerNodeStatus) {
        let key = id.trim().to_ascii_lowercase();
        self.statuses.lock().unwrap().insert(key, status);
    }

    pub async fn local_status(state: &AppState) -> RunnerNodeStatus {
        let wt_count = state
            .worktrees
            .list_worktrees()
            .await
            .map(|w| w.len())
            .unwrap_or(0);
        let (kernel_running, kernel_forks) = state.kernel.summary_snapshot();
        let active_run_ids: Vec<String> = state.active_runs.lock().unwrap().keys().cloned().collect();
        let active_runs = active_run_ids.len();
        let hardware = detect_hardware_info().await;
        RunnerNodeStatus {
            id: "local".into(),
            name: "Local Hub".into(),
            online: true,
            is_local: true,
            latency_ms: Some(0),
            project_root: Some(state.project_root.to_string_lossy().into_owned()),
            hardware: Some(hardware),
            acp: Some(state.acp_availability()),
            worktree_count: wt_count,
            kernel_running,
            kernel_forks,
            active_runs,
            active_run_ids: Some(active_run_ids),
            error: None,
            checked_at: Utc::now().timestamp(),
        }
    }

    pub async fn snapshot_views(&self, state: &AppState) -> Vec<RunnerNodeView> {
        let local_stat = Self::local_status(state).await;
        let configs = self.configs.lock().unwrap().clone();
        let statuses = self.statuses.lock().unwrap().clone();

        let mut out = Vec::with_capacity(configs.len() + 1);
        out.push(RunnerNodeView {
            id: "local".into(),
            name: "Local Hub".into(),
            is_local: true,
            enabled: true,
            transport: None,
            auth_token_env: None,
            has_auth_token: false,
            tags: vec!["hub".into()],
            timeout_secs: 0,
            status: Some(local_stat),
        });

        for c in configs {
            let key = c.id.to_ascii_lowercase();
            let has_tok = c
                .auth_token
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
                || c.auth_token_env
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
            out.push(RunnerNodeView {
                id: c.id.clone(),
                name: c.name.clone(),
                is_local: false,
                enabled: c.enabled,
                transport: Some(c.transport),
                auth_token_env: c.auth_token_env,
                has_auth_token: has_tok,
                tags: c.tags,
                timeout_secs: c.timeout_secs,
                status: statuses.get(&key).cloned(),
            });
        }
        out
    }

    pub async fn probe_one(&self, state: &AppState, id: &str) -> Result<RunnerNodeStatus> {
        let clean = id.trim();
        if clean.is_empty() || clean.eq_ignore_ascii_case("local") {
            return Ok(Self::local_status(state).await);
        }
        let remote = self
            .get_remote(clean)
            .ok_or_else(|| anyhow::anyhow!("unknown runner node `{clean}`"))?;
        let status = match remote.probe().await {
            Ok(mut st) => {
                st.id = remote.config().id.clone();
                st.name = remote.config().name.clone();
                st.is_local = false;
                if st.online {
                    if let Some(ref live_ids) = st.active_run_ids {
                        state
                            .worktree_locks
                            .clear_confirmed_remote_fences(&st.id, live_ids);
                    } else if st.active_runs == 0 {
                        state
                            .worktree_locks
                            .clear_confirmed_remote_fences(&st.id, &[]);
                    }
                }
                st
            }
            Err(err) => RunnerNodeStatus {
                id: remote.config().id.clone(),
                name: remote.config().name.clone(),
                online: false,
                is_local: false,
                latency_ms: None,
                project_root: None,
                hardware: None,
                acp: None,
                worktree_count: 0,
                kernel_running: false,
                kernel_forks: 0,
                active_runs: 0,
                active_run_ids: None,
                error: Some(err.to_string()),
                checked_at: Utc::now().timestamp(),
            },
        };
        self.record_status(&remote.config().id, status.clone());
        Ok(status)
    }

    pub async fn probe_all(&self, state: &AppState) -> Vec<RunnerNodeStatus> {
        let local = Self::local_status(state).await;
        let remotes: Vec<Arc<RemoteRunnerNode>> = {
            let map = self.remotes.lock().unwrap();
            map.values().cloned().collect()
        };

        let mut handles = Vec::with_capacity(remotes.len());
        for r in remotes {
            handles.push(tokio::spawn(async move {
                let id = r.config().id.clone();
                let name = r.config().name.clone();
                let res = if r.config().enabled {
                    r.probe().await
                } else {
                    Err(anyhow::anyhow!("runner node is disabled"))
                };
                match res {
                    Ok(mut st) => {
                        st.id = id;
                        st.name = name;
                        st.is_local = false;
                        st
                    }
                    Err(err) => RunnerNodeStatus {
                        id,
                        name,
                        online: false,
                        is_local: false,
                        latency_ms: None,
                        project_root: None,
                        hardware: None,
                        acp: None,
                        worktree_count: 0,
                        kernel_running: false,
                        kernel_forks: 0,
                        active_runs: 0,
                        active_run_ids: None,
                        error: Some(err.to_string()),
                        checked_at: Utc::now().timestamp(),
                    },
                }
            }));
        }

        let mut results = vec![local];
        for h in handles {
            if let Ok(st) = h.await {
                if st.online && !st.is_local {
                    if let Some(ref live_ids) = st.active_run_ids {
                        state
                            .worktree_locks
                            .clear_confirmed_remote_fences(&st.id, live_ids);
                    } else if st.active_runs == 0 {
                        state
                            .worktree_locks
                            .clear_confirmed_remote_fences(&st.id, &[]);
                    }
                }
                self.record_status(&st.id, st.clone());
                results.push(st);
            }
        }
        results
    }
}
