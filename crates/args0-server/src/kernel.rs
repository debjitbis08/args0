use crate::state::AppState;
use anyhow::{bail, Context, Result};
use args0_core::models::{Message, MessageKind};
use args0_kernel::{
    resolve_python_bin, BindingDetail, BindingInfo, ExecResult, ForkInfo, KernelDriver,
    PromoteBindingsResult, StdioKernel,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

const MAX_CELL_HISTORY: usize = 200;
const INLINE_STDOUT_LIMIT: usize = 8192;

fn default_conv_id() -> String {
    "main".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct KernelStartRequest {
    #[serde(default)]
    pub python_bin: Option<String>,
    #[serde(default)]
    pub worktree: Option<String>,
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
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct CreateForkRequest {
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PromoteBindingsRequest {
    pub names: Vec<String>,
    #[serde(default)]
    pub record_message: bool,
    #[serde(default = "default_conv_id")]
    pub conversation_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RecordCellRequest {
    #[serde(default = "default_conv_id")]
    pub conversation_id: String,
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

    fn build_status_view(&self, state: &AppState, inner: &KernelInner) -> KernelStatusResponse {
        let cfg = state.config_snapshot();
        let default_py = resolve_python_bin(&state.project_root, cfg.kernel.python_bin.as_deref());
        KernelStatusResponse {
            enabled: cfg.kernel.enabled,
            status: inner.status.clone(),
            pid: inner.pid,
            python_bin: inner.python_bin.clone().unwrap_or(default_py),
            python_version: inner.python_version.clone(),
            cwd: inner
                .cwd
                .clone()
                .unwrap_or_else(|| state.project_root.to_string_lossy().into_owned()),
            cwd_label: inner.cwd_label.clone(),
            timeout_secs: cfg.kernel.timeout_secs,
            started_at: inner.started_at,
            last_error: inner.last_error.clone(),
            main_bindings: inner.main_bindings.clone(),
            forks: inner.forks.clone(),
            cells: inner.cells.clone(),
        }
    }

    pub async fn status(&self, state: &AppState) -> KernelStatusResponse {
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
        self.build_status_view(state, &inner)
    }

    async fn start_locked(
        &self,
        state: &AppState,
        inner: &mut KernelInner,
        python_bin_override: Option<String>,
        worktree_override: Option<String>,
    ) -> Result<()> {
        let cfg = state.config_snapshot();
        if !cfg.kernel.enabled {
            bail!("Python kernel is disabled in `.args0/config.toml`");
        }

        let clean_wt = worktree_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "repo");
        let (cwd_path, cwd_label) = match clean_wt {
            Some(slug) => {
                let wt_path = state.worktrees.resolve_worktree_path(slug)?;
                (wt_path, slug.to_string())
            }
            None => (state.project_root.clone(), "repo".to_string()),
        };

        let requested_py = python_bin_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| cfg.kernel.python_bin.clone());
        let resolved_bin = resolve_python_bin(&cwd_path, requested_py.as_deref());
        let runtime_dir = state.data_dir.join("runtime");

        let mut driver = match StdioKernel::spawn_embedded_python(
            &resolved_bin,
            &runtime_dir,
            &cwd_path,
            cfg.kernel.timeout_secs,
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

    pub async fn start(
        &self,
        state: &AppState,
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
                let view = self.build_status_view(state, &inner);
                return Ok(view);
            }
            if let Some(old) = inner.driver.take() {
                let _ = old.shutdown().await;
            }
        }

        self.start_locked(state, &mut inner, python_bin, worktree)
            .await?;
        let view = self.build_status_view(state, &inner);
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
        self.start_locked(state, &mut inner, next_py, next_wt)
            .await?;
        let view = self.build_status_view(state, &inner);
        state.broadcast_json(&serde_json::json!({
            "type": "kernel_status",
            "status": view,
        }));
        Ok(view)
    }

    pub async fn stop(&self, state: &AppState) -> KernelStatusResponse {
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
        let view = self.build_status_view(state, &inner);
        state.broadcast_json(&serde_json::json!({
            "type": "kernel_status",
            "status": view,
        }));
        view
    }

    async fn ensure_running_locked(
        &self,
        state: &AppState,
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
            self.start_locked(state, inner, py, wt).await?;
        }
        Ok(())
    }

    pub async fn exec(
        &self,
        state: &AppState,
        req: KernelExecRequest,
    ) -> Result<KernelExecResponse> {
        if req.code.trim().is_empty() {
            bail!("cell code cannot be empty");
        }
        let mut inner = self.inner.lock().await;
        self.ensure_running_locked(state, &mut inner).await?;

        let fork_id = req
            .fork_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let exec_res = {
            let driver = inner.driver.as_mut().context("kernel not running")?;
            match fork_id.as_deref() {
                Some(fid) => {
                    driver
                        .exec_fork_with_timeout(fid, &req.code, req.timeout_secs)
                        .await
                }
                None => {
                    driver
                        .exec_main_with_timeout(&req.code, req.timeout_secs)
                        .await
                }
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
                let view = self.build_status_view(state, &inner);
                state.broadcast_json(&serde_json::json!({
                    "type": "kernel_status",
                    "status": view,
                }));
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
        let mut cell = KernelCellEntry {
            id: format!("cell-{}", &Uuid::new_v4().simple().to_string()[..8]),
            target,
            fork_id,
            code: req.code,
            stdout: result.stdout.clone(),
            stderr: result.stderr.clone(),
            value: result.value.clone(),
            error: result.error.clone(),
            duration_ms: result.duration_ms,
            fork_terminated: result.fork_terminated,
            created_at: Utc::now().timestamp(),
            message_id: None,
        };

        if req.record_message {
            let conv = req.conversation_id.trim();
            let conv_id = if conv.is_empty() { "main" } else { conv };
            if let Ok(msg) = persist_cell_message(state, &cell, conv_id) {
                cell.message_id = Some(msg.id);
                state.broadcast_json(&serde_json::json!({
                    "type": "message",
                    "message": msg,
                }));
            }
        }

        inner.cells.push(cell.clone());
        if inner.cells.len() > MAX_CELL_HISTORY {
            let excess = inner.cells.len() - MAX_CELL_HISTORY;
            inner.cells.drain(0..excess);
        }

        let status = self.build_status_view(state, &inner);
        state.broadcast_json(&serde_json::json!({
            "type": "kernel_cell",
            "cell": cell,
        }));
        state.broadcast_json(&serde_json::json!({
            "type": "kernel_status",
            "status": status,
        }));

        Ok(KernelExecResponse {
            cell,
            result,
            status,
        })
    }

    pub async fn create_fork(
        &self,
        state: &AppState,
        label: Option<String>,
    ) -> Result<ForkInfo> {
        let mut inner = self.inner.lock().await;
        self.ensure_running_locked(state, &mut inner).await?;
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
        let view = self.build_status_view(state, &inner);
        state.broadcast_json(&serde_json::json!({
            "type": "kernel_status",
            "status": view,
        }));
        Ok(fork)
    }

    pub async fn close_fork(&self, state: &AppState, fork_id: &str) -> Result<()> {
        let mut inner = self.inner.lock().await;
        if let Some(driver) = inner.driver.as_mut() {
            if driver.is_alive() {
                driver.close_fork(fork_id).await?;
            }
        }
        inner.forks.retain(|f| f.fork_id != fork_id);
        self.update_summary(&inner);
        let view = self.build_status_view(state, &inner);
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

        if record_message && !res.promoted.is_empty() {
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
                serde_json::json!(res.promoted),
            );
            meta.insert(
                "title".into(),
                Value::String(format!("Promoted bindings from fork {fork_id}")),
            );
            let content = format!(
                "Promoted Python bindings from fork `{fork_id}` to `main`: {}",
                res.promoted.join(", ")
            );
            if let Ok(msg) = state.store.insert_message(
                conv_id,
                MessageKind::Cell,
                None,
                &content,
                &[],
                None,
                None,
                None,
                &meta,
            ) {
                state.broadcast_json(&serde_json::json!({
                    "type": "message",
                    "message": msg,
                }));
            }
        }

        let view = self.build_status_view(state, &inner);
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

    pub async fn record_history_cell(
        &self,
        state: &AppState,
        cell_id: &str,
        conversation_id: &str,
    ) -> Result<Message> {
        let mut inner = self.inner.lock().await;
        let idx = inner
            .cells
            .iter()
            .position(|c| c.id == cell_id)
            .with_context(|| format!("kernel cell `{cell_id}` not found"))?;

        if let Some(existing_id) = inner.cells[idx].message_id {
            if let Ok(Some(msg)) = state.store.get_message(existing_id) {
                return Ok(msg);
            }
        }

        let conv = conversation_id.trim();
        let conv_id = if conv.is_empty() { "main" } else { conv };
        let msg = persist_cell_message(state, &inner.cells[idx], conv_id)?;
        inner.cells[idx].message_id = Some(msg.id);

        state.broadcast_json(&serde_json::json!({
            "type": "message",
            "message": msg,
        }));
        let view = self.build_status_view(state, &inner);
        state.broadcast_json(&serde_json::json!({
            "type": "kernel_status",
            "status": view,
        }));
        Ok(msg)
    }
}

fn persist_cell_message(
    state: &AppState,
    cell: &KernelCellEntry,
    conversation_id: &str,
) -> Result<Message> {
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
    if cell.stdout.len() > INLINE_STDOUT_LIMIT {
        if let Ok(blob) = state.blobs.put(cell.stdout.as_bytes()) {
            meta.insert("stdout_blob".into(), Value::String(blob));
        }
    }
    if let Some(ref err) = cell.error {
        meta.insert("error".into(), Value::String(err.clone()));
    }

    let content = parts.join("\n\n");
    state.store.insert_message(
        conversation_id,
        MessageKind::Cell,
        None,
        &content,
        &[],
        None,
        None,
        None,
        &meta,
    )
}
