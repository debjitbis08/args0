use crate::state::AppState;
use anyhow::{bail, Result};
use args0_core::config::BackupConfig;
use args0_store::backup::{list_backups, run_backup, BackupRunResult, BackupSnapshot};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupStatusView {
    pub enabled: bool,
    pub target_dir: String,
    pub interval_hours: u64,
    pub keep_snapshots: usize,
    pub remote: Option<String>,
    pub running: bool,
    pub last_run_at: Option<i64>,
    pub next_run_at: Option<i64>,
    pub last_error: Option<String>,
    pub last_result: Option<BackupRunResult>,
}

#[derive(Default)]
struct BackupRuntime {
    running: bool,
    last_run_at: Option<i64>,
    next_run_at: Option<i64>,
    last_error: Option<String>,
    last_result: Option<BackupRunResult>,
}

pub struct BackupManager {
    runtime: Mutex<BackupRuntime>,
    notify: Notify,
}

impl Default for BackupManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BackupManager {
    pub fn new() -> Self {
        Self {
            runtime: Mutex::new(BackupRuntime::default()),
            notify: Notify::new(),
        }
    }

    pub fn status(&self, state: &AppState) -> BackupStatusView {
        let cfg = state.config_snapshot().backup;
        let target_dir = state.backup_target_dir();
        let rt = self.runtime.lock().unwrap();
        build_status_view(&cfg, &target_dir, &rt)
    }

    pub fn notify_config_changed(&self) {
        self.notify.notify_waiters();
    }

    pub async fn trigger_now(
        &self,
        state: &AppState,
        push_remote: bool,
    ) -> Result<BackupRunResult> {
        {
            let mut rt = self.runtime.lock().unwrap();
            if rt.running {
                bail!("a backup run is already in progress");
            }
            rt.running = true;
        }

        let cfg = state.config_snapshot().backup;
        let target_dir = state.backup_target_dir();
        let store = state.store.clone();
        let remote = if push_remote { cfg.remote.clone() } else { None };
        let keep = cfg.keep_snapshots;

        let res = tokio::task::spawn_blocking(move || {
            run_backup(&store, &target_dir, keep, remote.as_deref())
        })
        .await;

        let finished_at = Utc::now().timestamp();
        let out: Result<BackupRunResult> = match res {
            Ok(Ok(run_res)) => {
                let mut rt = self.runtime.lock().unwrap();
                rt.running = false;
                rt.last_run_at = Some(finished_at);
                rt.last_error = run_res.remote_error.clone();
                rt.last_result = Some(run_res.clone());
                Ok(run_res)
            }
            Ok(Err(err)) => {
                let mut rt = self.runtime.lock().unwrap();
                rt.running = false;
                rt.last_run_at = Some(finished_at);
                rt.last_error = Some(err.to_string());
                Err(err)
            }
            Err(join_err) => {
                let mut rt = self.runtime.lock().unwrap();
                rt.running = false;
                rt.last_run_at = Some(finished_at);
                rt.last_error = Some(join_err.to_string());
                Err(join_err.into())
            }
        };

        let status = self.status(state);
        match &out {
            Ok(run_res) => {
                state.broadcast_json(&serde_json::json!({
                    "type": "backup_completed",
                    "result": run_res,
                    "status": status,
                }));
            }
            Err(err) => {
                state.broadcast_json(&serde_json::json!({
                    "type": "backup_completed",
                    "error": err.to_string(),
                    "status": status,
                }));
            }
        }

        out
    }

    pub fn spawn_scheduler(
        &self,
        state: AppState,
        interval_override: Option<Duration>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let cfg = state.config_snapshot().backup;
                if interval_override.is_none() && cfg.interval_hours == 0 {
                    {
                        let mut rt = state.backups.runtime.lock().unwrap();
                        rt.next_run_at = None;
                    }
                    state.backups.notify.notified().await;
                    continue;
                }

                let delay = if let Some(ov) = interval_override {
                    ov
                } else {
                    let interval_secs = cfg.interval_hours.saturating_mul(3600);
                    let target_dir = state.backup_target_dir();
                    let latest: Option<BackupSnapshot> =
                        list_backups(&target_dir).ok().and_then(|v| v.into_iter().next());
                    match latest {
                        Some(snap) => {
                            let age = (Utc::now().timestamp() - snap.created_at).max(0) as u64;
                            let remaining = interval_secs.saturating_sub(age).max(60);
                            Duration::from_secs(remaining)
                        }
                        None => Duration::from_secs(60),
                    }
                };

                {
                    let mut rt = state.backups.runtime.lock().unwrap();
                    rt.next_run_at = Some(Utc::now().timestamp() + delay.as_secs() as i64);
                }

                tokio::select! {
                    _ = tokio::time::sleep(delay) => {
                        let _ = state.backups.trigger_now(&state, true).await;
                    }
                    _ = state.backups.notify.notified() => {
                        continue;
                    }
                }
            }
        })
    }
}

fn build_status_view(
    cfg: &BackupConfig,
    target_dir: &PathBuf,
    rt: &BackupRuntime,
) -> BackupStatusView {
    BackupStatusView {
        enabled: cfg.interval_hours > 0,
        target_dir: target_dir.to_string_lossy().into_owned(),
        interval_hours: cfg.interval_hours,
        keep_snapshots: cfg.keep_snapshots,
        remote: cfg.remote.clone(),
        running: rt.running,
        last_run_at: rt.last_run_at,
        next_run_at: rt.next_run_at,
        last_error: rt.last_error.clone(),
        last_result: rt.last_result.clone(),
    }
}
