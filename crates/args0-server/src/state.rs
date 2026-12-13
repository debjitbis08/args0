use crate::backup::BackupManager;
use crate::kernel::KernelManager;
use crate::runner::RunnerManager;
use args0_acp::client::{
    binary_exists, probe_availability, resolve_effective_command, AcpAvailability, AcpSession,
    PermissionDecision, PermissionOption, ProviderCatalog,
};
use args0_acp::registry::{RegistryIndex, DEFAULT_REGISTRY_URL};
use args0_acp::worktree::WorktreeManager;
use args0_core::config::{expand_tilde, external_data_dir, global_agents_dir, ProjectConfig};
use args0_core::models::{AcpProvider, SessionMode, TokenUsage};
use args0_store::artifacts::ArtifactCas;
use args0_store::blobs::BlobStore;
use args0_store::db::Store;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::{broadcast, oneshot, watch, Mutex as AsyncMutex};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallState {
    pub tool_call_id: String,
    pub title: String,
    pub kind: Option<String>,
    pub status: String,
    pub input: Value,
    pub output: Value,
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
    pub started_at: i64,
}

pub struct ActiveRunState {
    pub view: ActiveRunView,
    pub cancel_tx: watch::Sender<bool>,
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

pub struct LiveSessionEntry {
    pub session: AcpSession,
    pub worktree_path: PathBuf,
    pub sent_ref_hashes: HashMap<i64, String>,
    pub last_cache_prefix_hash: Option<String>,
}

#[derive(Default)]
pub struct SessionPool {
    slots: Mutex<HashMap<(String, String), Arc<AsyncMutex<Option<LiveSessionEntry>>>>>,
}

impl SessionPool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn slot(&self, conversation_id: &str, role: &str) -> Arc<AsyncMutex<Option<LiveSessionEntry>>> {
        let key = (conversation_id.to_string(), role.to_ascii_lowercase());
        let mut map = self.slots.lock().unwrap();
        map.entry(key)
            .or_insert_with(|| Arc::new(AsyncMutex::new(None)))
            .clone()
    }

    pub async fn reset_session(&self, conversation_id: &str, role: &str) {
        let slot = self.slot(conversation_id, role);
        let entry = {
            let mut guard = slot.lock().await;
            guard.take()
        };
        if let Some(mut live) = entry {
            live.session.close_session().await;
            let _ = live.session.shutdown().await;
        }
    }

    pub async fn reset_all_sessions_for_role(&self, role: &str) {
        let role_key = role.to_ascii_lowercase();
        let matching_slots: Vec<Arc<AsyncMutex<Option<LiveSessionEntry>>>> = {
            let map = self.slots.lock().unwrap();
            map.iter()
                .filter(|((_, r), _)| r == &role_key)
                .map(|(_, slot)| Arc::clone(slot))
                .collect()
        };
        for slot in matching_slots {
            let entry = {
                let mut guard = slot.lock().await;
                guard.take()
            };
            if let Some(mut live) = entry {
                live.session.close_session().await;
                let _ = live.session.shutdown().await;
            }
        }
    }

    pub async fn reset_all_sessions(&self) {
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
                live.session.close_session().await;
                let _ = live.session.shutdown().await;
            }
        }
    }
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
    pub agents_dir: PathBuf,
    pub registry_url: String,
    pub registry_cache: Arc<Mutex<Option<(RegistryIndex, bool, Option<String>)>>>,
    pub tx: broadcast::Sender<String>,
    pub sessions: Arc<SessionPool>,
    pub active_runs: Arc<Mutex<HashMap<String, ActiveRunState>>>,
    pub pending_permissions: Arc<Mutex<HashMap<String, PendingPermissionEntry>>>,
    pub kernel: Arc<KernelManager>,
    pub backups: Arc<BackupManager>,
    pub runners: Arc<RunnerManager>,
}

impl AppState {
    pub fn new(
        project_root: PathBuf,
        config: ProjectConfig,
        store: Store,
        blobs: BlobStore,
        worktrees: WorktreeManager,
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

        let runners = Arc::new(RunnerManager::new(
            config.project_name.clone(),
            &config.runners,
        ));
        let (tx, _) = broadcast::channel::<String>(1024);
        Self {
            project_root,
            data_dir,
            config: Arc::new(RwLock::new(config)),
            store,
            blobs,
            worktrees,
            provider_catalogs: Arc::new(Mutex::new(catalogs)),
            agents_dir: global_agents_dir(),
            registry_url: DEFAULT_REGISTRY_URL.to_string(),
            registry_cache: Arc::new(Mutex::new(None)),
            tx,
            sessions: Arc::new(SessionPool::new()),
            active_runs: Arc::new(Mutex::new(HashMap::new())),
            pending_permissions: Arc::new(Mutex::new(HashMap::new())),
            kernel: Arc::new(KernelManager::new()),
            backups: Arc::new(BackupManager::new()),
            runners,
        }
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

    pub fn broadcast_json(&self, val: &Value) {
        let _ = self.tx.send(val.to_string());
    }

    pub fn snapshot_active_runs(&self) -> Vec<ActiveRunView> {
        let runs = self.active_runs.lock().unwrap();
        let mut out: Vec<ActiveRunView> = runs.values().map(|r| r.view.clone()).collect();
        out.sort_by(|a, b| a.started_at.cmp(&b.started_at));
        out
    }

    pub fn snapshot_pending_permissions(&self) -> Vec<PendingPermissionView> {
        let perms = self.pending_permissions.lock().unwrap();
        perms.values().map(|p| p.view.clone()).collect()
    }
}
