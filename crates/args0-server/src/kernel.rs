use crate::state::AppState;
use anyhow::{bail, Context, Result};
use args0_acp::worktree::WorktreeManager;
use args0_core::config::KernelConfig;
use args0_core::models::{Message, MessageKind};
use args0_kernel::{
    resolve_python_bin, BindingDetail, BindingInfo, ExecResult, ForkInfo, KernelDriver,
    PromoteBindingsResult, StdioKernel,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

const MAX_CELL_HISTORY: usize = 200;
const INLINE_STDOUT_LIMIT: usize = 8192;

fn default_conv_id() -> String {
    "main".to_string()
}

fn default_local_node() -> String {
    "local".to_string()
}

pub struct KernelHostCtx<'a> {
    pub project_root: &'a Path,
    pub data_dir: &'a Path,
    pub config: &'a KernelConfig,
    pub worktrees: &'a WorktreeManager,
    pub node_id: &'a str,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct KernelStartRequest {
    #[serde(default)]
    pub python_bin: Option<String>,
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(default)]
    pub node: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct KernelExecRequest {
    #[serde(default)]
    pub fork_id: Option<String>,
    pub code: String,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub record_message: bool,
    #[serde(default = "default_conv_id")]
    pub conversation_id: String,
    #[serde(default)]
    pub node: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct CreateForkRequest {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub node: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PromoteBindingsRequest {
    pub names: Vec<String>,
    #[serde(default)]
    pub record_message: bool,
    #[serde(default = "default_conv_id")]
    pub conversation_id: String,
    #[serde(default)]
    pub node: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RecordCellRequest {
    #[serde(default = "default_conv_id")]
    pub conversation_id: String,
    #[serde(default)]
    pub node: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KernelCellEntry {
    pub id: String,
    pub target: String,
    pub fork_id: Option<String>,
    pub code: String,
    pub stdout: String,
    pub stderr: String,
    pub value: Option<String>,
    pub error: Option<String>,
    pub duration_ms: u64,
    pub fork_terminated: bool,
    pub created_at: i64,
    pub message_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KernelStatusResponse {
    pub enabled: bool,
    pub status: String,
    pub pid: Option<u32>,
    pub python_bin: String,
    pub python_version: Option<String>,
    pub cwd: String,
    pub cwd_label: String,
    pub timeout_secs: u64,
    pub started_at: Option<i64>,
    pub last_error: Option<String>,
    #[serde(default = "default_local_node")]
    pub runner_node: String,
    pub main_bindings: Vec<BindingInfo>,
    pub forks: Vec<ForkInfo>,
    pub cells: Vec<KernelCellEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KernelExecResponse {
    pub cell: KernelCellEntry,
    pub result: ExecResult,
    pub status: KernelStatusResponse,
}

struct KernelInner {
    driver: Option<StdioKernel>,
    status: String,
    pid: Option<u32>,
    python_bin: Option<String>,
    python_version: Option<String>,
    cwd: Option<String>,
    cwd_label: String,
    started_at: Option<i64>,
    last_error: Option<String>,
    main_bindings: Vec<BindingInfo>,
    forks: Vec<ForkInfo>,
    cells: Vec<KernelCellEntry>,
}

impl Default for KernelInner {
    fn default() -> Self {
        Self {
            driver: None,
            status: "stopped".to_string(),
            pid: None,
            python_bin: None,
            python_version: None,
            cwd: None,
            cwd_label: "repo".to_string(),
            started_at: None,
            last_error: None,
            main_bindings: Vec::new(),
            forks: Vec::new(),
            cells: Vec::new(),
        }
    }
}

pub struct KernelManager {
    inner: AsyncMutex<KernelInner>,
    summary_sync: std::sync::Mutex<(bool, usize)>,
}

impl Default for KernelManager {
    fn default() -> Self {
        Self::new()
    }
}

impl KernelManager {
    pub fn new() -> Self {
        Self {
            inner: AsyncMutex::new(KernelInner::default()),
            summary_sync: std::sync::Mutex::new((false, 0)),
        }
    }

    pub fn summary_snapshot(&self) -> (bool, usize) {
        *self.summary_sync.lock().unwrap()
    }

    fn update_summary(&self, inner: &KernelInner) {
        let running = inner.driver.is_some() && inner.status == "running";
        *self.summary_sync.lock().unwrap() = (running, inner.forks.len());
    }

    fn build_status_view(&self, ctx: &KernelHostCtx<'_>, inner: &KernelInner) -> KernelStatusResponse {
        let default_py = resolve_python_bin(ctx.project_root, ctx.config.python_bin.as_deref());
        KernelStatusResponse {
            enabled: ctx.config.enabled,
            status: inner.status.clone(),
            pid: inner.pid,
            python_bin: inner.python_bin.clone().unwrap_or(default_py),
            python_version: inner.python_version.clone(),
            cwd: inner
                .cwd
                .clone()
                .unwrap_or_else(|| ctx.project_root.to_string_lossy().into_owned()),
            cwd_label: inner.cwd_label.clone(),
            timeout_secs: ctx.config.timeout_secs,
            started_at: inner.started_at,
            last_error: inner.last_error.clone(),
            runner_node: ctx.node_id.to_string(),
            main_bindings: inner.main_bindings.clone(),
            forks: inner.forks.clone(),
            cells: inner.cells.clone(),
        }
    }

    pub async fn status_with_ctx(&self, ctx: &KernelHostCtx<'_>) -> KernelStatusResponse {
        let mut inner = self.inner.lock().await;
        if let Some(driver) = inner.driver.as_mut() {
            if driver.is_alive() {
                if let Ok(info) = driver.status().await {
                    inner.pid = Some(info.pid);
                    inner.python_version = Some(info.python_version);
                    inner.cwd = Some(info.cwd);
                    inner.main_bindings = info.bindings;
                    inner.forks = info.forks;
                }
            } else {
                inner.driver = None;
                inner.status = "stopped".to_string();
                inner.pid = None;
                inner.forks.clear();
            }
        }
        self.update_summary(&inner);
        self.build_status_view(ctx, &inner)
    }

    async fn start_locked(
        &self,
        ctx: &KernelHostCtx<'_>,
        inner: &mut KernelInner,
        python_bin_override: Option<String>,
        worktree_override: Option<String>,
    ) -> Result<()> {
        if !ctx.config.enabled {
            bail!("Python kernel is disabled in `.args0/config.toml`");
        }

        let clean_wt = worktree_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "repo");
        let (cwd_path, cwd_label) = match clean_wt {
            Some(slug) => {
                let wt_path = ctx.worktrees.resolve_worktree_path(slug)?;
                (wt_path, slug.to_string())
            }
            None => (ctx.project_root.to_path_buf(), "repo".to_string()),
        };

        let requested_py = python_bin_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| ctx.config.python_bin.clone());
        let resolved_bin = resolve_python_bin(&cwd_path, requested_py.as_deref());
        let runtime_dir = ctx.data_dir.join("runtime");

        let mut driver = match StdioKernel::spawn_embedded_python(
            &resolved_bin,
            &runtime_dir,
            &cwd_path,
            ctx.config.timeout_secs,
        )
        .await
        {
            Ok(d) => d,
            Err(err) => {
                inner.driver = None;
                inner.status = "error".to_string();
                inner.pid = None;
                inner.last_error = Some(err.to_string());
                self.update_summary(inner);
                return Err(err);
            }
        };

        let info = match driver.status().await {
            Ok(i) => i,
            Err(err) => {
                let _ = driver.shutdown().await;
                inner.driver = None;
                inner.status = "error".to_string();
                inner.pid = None;
                inner.last_error = Some(err.to_string());
                self.update_summary(inner);
                return Err(err);
            }
        };

        inner.driver = Some(driver);
        inner.status = "running".to_string();
        inner.pid = Some(info.pid);
        inner.python_bin = Some(resolved_bin);
        inner.python_version = Some(info.python_version);
        inner.cwd = Some(info.cwd);
        inner.cwd_label = cwd_label;
        inner.started_at = Some(Utc::now().timestamp());
        inner.last_error = None;
        inner.main_bindings = info.bindings;
        inner.forks = info.forks;
        self.update_summary(inner);
        Ok(())
    }

    pub async fn start_with_ctx(
        &self,
        ctx: &KernelHostCtx<'_>,
        python_bin: Option<String>,
        worktree: Option<String>,
    ) -> Result<KernelStatusResponse> {
        let mut inner = self.inner.lock().await;

        let wants_reconfigure = python_bin
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || worktree.as_deref().is_some_and(|s| !s.trim().is_empty());

        if let Some(driver) = inner.driver.as_mut() {
            if driver.is_alive() && !wants_reconfigure {
                return Ok(self.build_status_view(ctx, &inner));
            }
            if let Some(old) = inner.driver.take() {
                let _ = old.shutdown().await;
            }
        }

        self.start_locked(ctx, &mut inner, python_bin, worktree)
            .await?;
        Ok(self.build_status_view(ctx, &inner))
    }

    pub async fn restart_with_ctx(
        &self,
        ctx: &KernelHostCtx<'_>,
        python_bin: Option<String>,
        worktree: Option<String>,
    ) -> Result<KernelStatusResponse> {
        let mut inner = self.inner.lock().await;
        if let Some(old) = inner.driver.take() {
            let _ = old.shutdown().await;
        }
        inner.forks.clear();
        inner.main_bindings.clear();
        let next_py = python_bin.or_else(|| inner.python_bin.clone());
        let next_wt = worktree.or_else(|| {
            if inner.cwd_label == "repo" {
                None
            } else {
                Some(inner.cwd_label.clone())
            }
        });
        self.start_locked(ctx, &mut inner, next_py, next_wt).await?;
        Ok(self.build_status_view(ctx, &inner))
    }

    pub async fn stop_with_ctx(&self, ctx: &KernelHostCtx<'_>) -> KernelStatusResponse {
        let mut inner = self.inner.lock().await;
        if let Some(old) = inner.driver.take() {
            let _ = old.shutdown().await;
        }
        inner.status = "stopped".to_string();
        inner.pid = None;
        inner.started_at = None;
        inner.main_bindings.clear();
        inner.forks.clear();
        self.update_summary(&inner);
        self.build_status_view(ctx, &inner)
    }

    async fn ensure_running_locked(
        &self,
        ctx: &KernelHostCtx<'_>,
        inner: &mut KernelInner,
    ) -> Result<()> {
        let alive = inner.driver.as_mut().is_some_and(|d| d.is_alive());
        if !alive {
            if let Some(old) = inner.driver.take() {
                let _ = old.shutdown().await;
            }
            let py = inner.python_bin.clone();
            let wt = if inner.cwd_label == "repo" {
                None
            } else {
                Some(inner.cwd_label.clone())
            };
            self.start_locked(ctx, inner, py, wt).await?;
        }
        Ok(())
    }

    pub async fn exec_with_ctx(
        &self,
        ctx: &KernelHostCtx<'_>,
        fork_id: Option<String>,
        code: String,
        timeout_secs: Option<u64>,
    ) -> Result<KernelExecResponse> {
        if code.trim().is_empty() {
            bail!("cell code cannot be empty");
        }
        let mut inner = self.inner.lock().await;
        self.ensure_running_locked(ctx, &mut inner).await?;

        let fork_id = fork_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let exec_res = {
            let driver = inner.driver.as_mut().context("kernel not running")?;
            match fork_id.as_deref() {
                Some(fid) => driver.exec_fork_with_timeout(fid, &code, timeout_secs).await,
                None => driver.exec_main_with_timeout(&code, timeout_secs).await,
            }
        };

        let result = match exec_res {
            Ok(r) => r,
            Err(err) => {
                if let Some(old) = inner.driver.take() {
                    let _ = old.shutdown().await;
                }
                inner.status = "error".to_string();
                inner.pid = None;
                inner.forks.clear();
                inner.last_error = Some(err.to_string());
                self.update_summary(&inner);
                return Err(err);
            }
        };

        if let Some(ref fid) = fork_id {
            if result.fork_terminated {
                inner.forks.retain(|f| &f.fork_id != fid);
            } else if let Some(fork) = inner.forks.iter_mut().find(|f| &f.fork_id == fid) {
                fork.exec_count += 1;
                fork.bindings = result.bindings.clone();
            }
        } else {
            inner.main_bindings = result.bindings.clone();
        }
        self.update_summary(&inner);

        let target = match &fork_id {
            Some(fid) => format!("fork:{fid}"),
            None => "main".to_string(),
        };
        let cell = KernelCellEntry {
            id: format!("cell-{}", &Uuid::new_v4().simple().to_string()[..8]),
            target,
            fork_id,
            code,
            stdout: result.stdout.clone(),
            stderr: result.stderr.clone(),
            value: result.value.clone(),
            error: result.error.clone(),
            duration_ms: result.duration_ms,
            fork_terminated: result.fork_terminated,
            created_at: Utc::now().timestamp(),
            message_id: None,
        };

        inner.cells.push(cell.clone());
        if inner.cells.len() > MAX_CELL_HISTORY {
            let excess = inner.cells.len() - MAX_CELL_HISTORY;
            inner.cells.drain(0..excess);
        }

        let status = self.build_status_view(ctx, &inner);
        Ok(KernelExecResponse {
            cell,
            result,
            status,
        })
    }

    pub async fn create_fork_with_ctx(
        &self,
        ctx: &KernelHostCtx<'_>,
        label: Option<String>,
    ) -> Result<(ForkInfo, KernelStatusResponse)> {
        let mut inner = self.inner.lock().await;
        self.ensure_running_locked(ctx, &mut inner).await?;
        let clean_label = label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let fork = {
            let driver = inner.driver.as_mut().context("kernel not running")?;
            driver.create_fork_labeled(clean_label.as_deref()).await?
        };
        inner.forks.push(fork.clone());
        self.update_summary(&inner);
        let view = self.build_status_view(ctx, &inner);
        Ok((fork, view))
    }

    pub async fn close_fork_with_ctx(
        &self,
        ctx: &KernelHostCtx<'_>,
        fork_id: &str,
    ) -> Result<KernelStatusResponse> {
        let mut inner = self.inner.lock().await;
        if let Some(driver) = inner.driver.as_mut() {
            if driver.is_alive() {
                driver.close_fork(fork_id).await?;
            }
        }
        inner.forks.retain(|f| f.fork_id != fork_id);
        self.update_summary(&inner);
        Ok(self.build_status_view(ctx, &inner))
    }

    pub async fn promote_bindings_with_ctx(
        &self,
        ctx: &KernelHostCtx<'_>,
        fork_id: &str,
        names: Vec<String>,
    ) -> Result<(PromoteBindingsResult, KernelStatusResponse)> {
        let clean_names: Vec<String> = names
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if clean_names.is_empty() {
            bail!("select at least one binding name to promote");
        }
        let mut inner = self.inner.lock().await;
        let driver = inner.driver.as_mut().context("kernel is not running")?;
        if !driver.is_alive() {
            bail!("kernel process is not alive");
        }
        let res = driver.promote_bindings(fork_id, &clean_names).await?;
        inner.main_bindings = res.main_bindings.clone();
        if let Some(fork) = inner.forks.iter_mut().find(|f| f.fork_id == fork_id) {
            fork.bindings = res.fork_bindings.clone();
        }
        self.update_summary(&inner);
        let view = self.build_status_view(ctx, &inner);
        Ok((res, view))
    }

    pub async fn inspect_binding_with_ctx(
        &self,
        fork_id: Option<&str>,
        name: &str,
    ) -> Result<BindingDetail> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            bail!("binding name cannot be empty");
        }
        let mut inner = self.inner.lock().await;
        let driver = inner.driver.as_mut().context("kernel is not running")?;
        if !driver.is_alive() {
            bail!("kernel process is not alive");
        }
        let clean_fork = fork_id.map(str::trim).filter(|s| !s.is_empty());
        driver.inspect_binding(clean_fork, trimmed).await
    }

    pub async fn set_cell_message_id(&self, cell_id: &str, message_id: i64) {
        let mut inner = self.inner.lock().await;
        if let Some(c) = inner.cells.iter_mut().find(|c| c.id == cell_id) {
            c.message_id = Some(message_id);
        }
    }

    // ---- Hub AppState convenience wrappers (local node) ----

    pub async fn status(&self, state: &AppState) -> KernelStatusResponse {
        let cfg = state.config_snapshot();
        let ctx = KernelHostCtx {
            project_root: &state.project_root,
            data_dir: &state.data_dir,
            config: &cfg.kernel,
            worktrees: &state.worktrees,
            node_id: "local",
        };
        self.status_with_ctx(&ctx).await
    }

    pub async fn start(
        &self,
        state: &AppState,
        python_bin: Option<String>,
        worktree: Option<String>,
    ) -> Result<KernelStatusResponse> {
        let cfg = state.config_snapshot();
        let ctx = KernelHostCtx {
            project_root: &state.project_root,
            data_dir: &state.data_dir,
            config: &cfg.kernel,
            worktrees: &state.worktrees,
            node_id: "local",
        };
        let view = self.start_with_ctx(&ctx, python_bin, worktree).await?;
        state.broadcast_json(&serde_json::json!({
            "type": "kernel_status",
            "status": view,
        }));
        Ok(view)
    }

    pub async fn restart(
        &self,
        state: &AppState,
        python_bin: Option<String>,
        worktree: Option<String>,
    ) -> Result<KernelStatusResponse> {
        let cfg = state.config_snapshot();
        let ctx = KernelHostCtx {
            project_root: &state.project_root,
            data_dir: &state.data_dir,
            config: &cfg.kernel,
            worktrees: &state.worktrees,
            node_id: "local",
        };
        let view = self.restart_with_ctx(&ctx, python_bin, worktree).await?;
        state.broadcast_json(&serde_json::json!({
            "type": "kernel_status",
            "status": view,
        }));
        Ok(view)
    }

    pub async fn stop(&self, state: &AppState) -> KernelStatusResponse {
        let cfg = state.config_snapshot();
        let ctx = KernelHostCtx {
            project_root: &state.project_root,
            data_dir: &state.data_dir,
            config: &cfg.kernel,
            worktrees: &state.worktrees,
            node_id: "local",
        };
        let view = self.stop_with_ctx(&ctx).await;
        state.broadcast_json(&serde_json::json!({
            "type": "kernel_status",
            "status": view,
        }));
        view
    }

    pub async fn exec(
        &self,
        state: &AppState,
        req: KernelExecRequest,
    ) -> Result<KernelExecResponse> {
        let cfg = state.config_snapshot();
        let ctx = KernelHostCtx {
            project_root: &state.project_root,
            data_dir: &state.data_dir,
            config: &cfg.kernel,
            worktrees: &state.worktrees,
            node_id: "local",
        };
        let mut resp = match self
            .exec_with_ctx(&ctx, req.fork_id, req.code, req.timeout_secs)
            .await
        {
            Ok(r) => r,
            Err(err) => {
                let view = self.status_with_ctx(&ctx).await;
                state.broadcast_json(&serde_json::json!({
                    "type": "kernel_status",
                    "status": view,
                }));
                return Err(err);
            }
        };

        if req.record_message {
            if let Ok(msg) =
                record_cell_to_store(state, &req.conversation_id, &resp.cell, "local")
            {
                resp.cell.message_id = Some(msg.id);
                self.set_cell_message_id(&resp.cell.id, msg.id).await;
                if let Some(c) = resp
                    .status
                    .cells
                    .iter_mut()
                    .find(|c| c.id == resp.cell.id)
                {
                    c.message_id = Some(msg.id);
                }
            }
        }

        state.broadcast_json(&serde_json::json!({
            "type": "kernel_cell",
            "cell": resp.cell,
        }));
        state.broadcast_json(&serde_json::json!({
            "type": "kernel_status",
            "status": resp.status,
        }));

        Ok(resp)
    }

    pub async fn create_fork(
        &self,
        state: &AppState,
        label: Option<String>,
    ) -> Result<ForkInfo> {
        let cfg = state.config_snapshot();
        let ctx = KernelHostCtx {
            project_root: &state.project_root,
            data_dir: &state.data_dir,
            config: &cfg.kernel,
            worktrees: &state.worktrees,
            node_id: "local",
        };
        let (fork, view) = self.create_fork_with_ctx(&ctx, label).await?;
        state.broadcast_json(&serde_json::json!({
            "type": "kernel_status",
            "status": view,
        }));
        Ok(fork)
    }

    pub async fn close_fork(&self, state: &AppState, fork_id: &str) -> Result<()> {
        let cfg = state.config_snapshot();
        let ctx = KernelHostCtx {
            project_root: &state.project_root,
            data_dir: &state.data_dir,
            config: &cfg.kernel,
            worktrees: &state.worktrees,
            node_id: "local",
        };
        let view = self.close_fork_with_ctx(&ctx, fork_id).await?;
        state.broadcast_json(&serde_json::json!({
            "type": "kernel_status",
            "status": view,
        }));
        Ok(())
    }

    pub async fn promote_bindings(
        &self,
        state: &AppState,
        fork_id: &str,
        names: Vec<String>,
        record_message: bool,
        conversation_id: String,
    ) -> Result<PromoteBindingsResult> {
        let cfg = state.config_snapshot();
        let ctx = KernelHostCtx {
            project_root: &state.project_root,
            data_dir: &state.data_dir,
            config: &cfg.kernel,
            worktrees: &state.worktrees,
            node_id: "local",
        };
        let (res, view) = self
            .promote_bindings_with_ctx(&ctx, fork_id, names)
            .await?;
        if record_message && !res.promoted.is_empty() {
            let _ = record_promote_to_store(state, &conversation_id, fork_id, &res.promoted, "local");
        }
        state.broadcast_json(&serde_json::json!({
            "type": "kernel_status",
            "status": view,
        }));
        Ok(res)
    }

    pub async fn inspect_binding(
        &self,
        fork_id: Option<&str>,
        name: &str,
    ) -> Result<BindingDetail> {
        self.inspect_binding_with_ctx(fork_id, name).await
    }

    pub async fn record_history_cell(
        &self,
        state: &AppState,
        cell_id: &str,
        conversation_id: &str,
    ) -> Result<Message> {
        let cell = {
            let inner = self.inner.lock().await;
            let found = inner
                .cells
                .iter()
                .find(|c| c.id == cell_id)
                .with_context(|| format!("kernel cell `{cell_id}` not found"))?
                .clone();
            if let Some(existing_id) = found.message_id {
                if let Ok(Some(msg)) = state.store.get_message(existing_id) {
                    return Ok(msg);
                }
            }
            found
        };

        let msg = record_cell_to_store(state, conversation_id, &cell, "local")?;
        self.set_cell_message_id(cell_id, msg.id).await;
        let view = self.status(state).await;
        state.broadcast_json(&serde_json::json!({
            "type": "kernel_status",
            "status": view,
        }));
        Ok(msg)
    }
}

pub fn record_cell_to_store(
    state: &AppState,
    conversation_id: &str,
    cell: &KernelCellEntry,
    runner_node: &str,
) -> Result<Message> {
    let conv = conversation_id.trim();
    let conv_id = if conv.is_empty() { "main" } else { conv };
    let mut parts = vec![format!("```python\n{}\n```", cell.code.trim_end())];

    if !cell.stdout.is_empty() {
        let shown = if cell.stdout.len() > INLINE_STDOUT_LIMIT {
            let mut end = INLINE_STDOUT_LIMIT;
            while end > 0 && !cell.stdout.is_char_boundary(end) {
                end -= 1;
            }
            format!(
                "{}\n... [truncated; {} bytes total]",
                &cell.stdout[..end],
                cell.stdout.len()
            )
        } else {
            cell.stdout.clone()
        };
        parts.push(format!("stdout:\n```\n{}\n```", shown.trim_end()));
    }
    if let Some(ref val) = cell.value {
        parts.push(format!("value:\n```\n{val}\n```"));
    }
    if !cell.stderr.is_empty() {
        parts.push(format!("stderr:\n```\n{}\n```", cell.stderr.trim_end()));
    }
    if let Some(ref err) = cell.error {
        parts.push(format!("error:\n```\n{}\n```", err.trim_end()));
    }

    let mut meta = HashMap::new();
    meta.insert("kernel_target".into(), Value::String(cell.target.clone()));
    if let Some(ref fid) = cell.fork_id {
        meta.insert("fork_id".into(), Value::String(fid.clone()));
    }
    meta.insert("duration_ms".into(), Value::from(cell.duration_ms));
    meta.insert("cell_id".into(), Value::String(cell.id.clone()));
    if !runner_node.trim().is_empty() && runner_node != "local" {
        meta.insert("runner_node".into(), Value::String(runner_node.to_string()));
    }
    if cell.stdout.len() > INLINE_STDOUT_LIMIT {
        if let Ok(blob) = state.blobs.put(cell.stdout.as_bytes()) {
            meta.insert("stdout_blob".into(), Value::String(blob));
        }
    }
    if let Some(ref err) = cell.error {
        meta.insert("error".into(), Value::String(err.clone()));
    }

    let content = parts.join("\n\n");
    let msg = state.store.insert_message(
        conv_id,
        MessageKind::Cell,
        None,
        &content,
        &[],
        None,
        None,
        None,
        &meta,
    )?;
    state.broadcast_json(&serde_json::json!({
        "type": "message",
        "message": msg,
    }));
    Ok(msg)
}

pub fn record_promote_to_store(
    state: &AppState,
    conversation_id: &str,
    fork_id: &str,
    promoted: &[String],
    runner_node: &str,
) -> Result<Message> {
    let conv = conversation_id.trim();
    let conv_id = if conv.is_empty() { "main" } else { conv };
    let mut meta = HashMap::new();
    meta.insert("kernel_target".into(), Value::String("main".into()));
    meta.insert(
        "promoted_from_fork".into(),
        Value::String(fork_id.to_string()),
    );
    meta.insert(
        "promoted_bindings".into(),
        serde_json::json!(promoted),
    );
    meta.insert(
        "title".into(),
        Value::String(format!("Promoted bindings from fork {fork_id}")),
    );
    if !runner_node.trim().is_empty() && runner_node != "local" {
        meta.insert("runner_node".into(), Value::String(runner_node.to_string()));
    }
    let content = format!(
        "Promoted Python bindings from fork `{fork_id}` to `main`: {}",
        promoted.join(", ")
    );
    let msg = state.store.insert_message(
        conv_id,
        MessageKind::Cell,
        None,
        &content,
        &[],
        None,
        None,
        None,
        &meta,
    )?;
    state.broadcast_json(&serde_json::json!({
        "type": "message",
        "message": msg,
    }));
    Ok(msg)
}
