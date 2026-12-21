//! Deterministic verification checks (`[[checks]]`) executed per worktree.
//!
//! Runs are queued per worktree and executed sequentially (so e.g. `cargo test` and
//! `pnpm build` never fight over the same build directory), stream combined stdout/stderr
//! over WebSocket as batched `check_log` events, and persist a bounded head+tail log plus
//! the worktree snapshot `tree_sha` so results can be classified as fresh or stale.

use crate::state::AppState;
use anyhow::{bail, Result};
use args0_core::checks::{
    check_fingerprint, summarize_checks, BoundedLog, CheckRun, CheckSpec, CheckStatus, CheckView,
    ChecksSummary, LineAssembler, ALL_CHECKS_SELECTOR,
};
use args0_core::config::expand_worktree_env;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{watch, Notify};
use uuid::Uuid;

/// Interval between batched `check_log` WebSocket broadcasts.
const LOG_FLUSH_INTERVAL: Duration = Duration::from_millis(200);
/// Maximum lines broadcast per flush (excess lines are still kept in the bounded log).
const MAX_LINES_PER_FLUSH: usize = 400;
/// Lines buffered for streaming between flushes; older lines are dropped beyond this.
const MAX_PENDING_LINES: usize = 2_000;
/// Read chunk size for check output pipes.
const READ_CHUNK_BYTES: usize = 8 * 1024;
/// Grace period for output readers to drain after the process exits or is killed.
const READER_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
/// Upper bound on how long worktree cleanup waits for cancelled checks to stop.
const FORGET_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);

/// Directory (under the project data dir) holding full logs of runs whose output is too big
/// to inline in results; one subdirectory per worktree.
const RUN_LOG_DIR: &str = "run-logs";
/// Hard cap on a single full-log file so a runaway job can't fill the disk.
const RUN_LOG_FILE_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Output up to this size is inlined whole in results; bigger output is kept on disk and
/// results carry an excerpt plus the file path.
pub const RUN_LOG_INLINE_MAX_BYTES: u64 = 4 * 1024;
/// Full-log files kept per worktree; older ones are pruned when a new one is kept.
const RUN_LOGS_KEEP_PER_WORKTREE: usize = 30;

/// Directory holding a worktree's full run logs.
fn run_log_dir(state: &AppState, worktree: &str) -> PathBuf {
    let safe: String = worktree
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' })
        .collect();
    let safe = safe.trim_start_matches('.');
    state
        .data_dir
        .join(RUN_LOG_DIR)
        .join(if safe.is_empty() { "_" } else { safe })
}

/// Path of a run's full log file (it exists only for finished runs whose output exceeded
/// `RUN_LOG_INLINE_MAX_BYTES`; active runs write to a `.log.part` staging file instead).
pub fn run_log_path(state: &AppState, worktree: &str, run_id: &str) -> PathBuf {
    let id: String = run_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    run_log_dir(state, worktree).join(format!("{id}.log"))
}

/// Staging path an active run writes its full log to; renamed to `final_path` on completion.
fn staging_log_path(final_path: &Path) -> PathBuf {
    let mut name = final_path.as_os_str().to_owned();
    name.push(".part");
    PathBuf::from(name)
}

/// The full, untruncated log of `run`, if one was kept. Only finished runs have one (the
/// file is published by an atomic rename at completion, and only when the output exceeded
/// `RUN_LOG_INLINE_MAX_BYTES`), so an in-progress staging file is never advertised.
pub fn full_log_path(state: &AppState, run: &CheckRun) -> Option<PathBuf> {
    if !run.status.is_terminal() {
        return None;
    }
    let path = run_log_path(state, &run.worktree, &run.id);
    path.is_file().then_some(path)
}

/// Chunks buffered between output readers and the blocking disk writer.
const RUN_LOG_CHANNEL_CHUNKS: usize = 64;

/// What the blocking writer task ended with.
#[derive(Debug, Default, Clone, Copy)]
struct RunLogWriteOutcome {
    bytes: u64,
    capped: bool,
    io_failed: bool,
}

/// Marker appended when the full-log file reaches its cap. Empty when even the marker
/// would not fit, so the file never exceeds `cap`.
fn run_log_cap_marker(cap: u64) -> String {
    let marker = if cap >= 1 << 20 && cap % (1 << 20) == 0 {
        format!("\n… [log file capped at {} MiB; further output dropped] …\n", cap >> 20)
    } else {
        format!("\n… [log file capped at {cap} bytes; further output dropped] …\n")
    };
    if marker.len() as u64 <= cap {
        marker
    } else {
        String::new()
    }
}

/// Body of the blocking writer: appends raw chunks to `part` until the channel closes,
/// the cap is reached, or an I/O error occurs. Returning drops `rx`, so readers' sends fail
/// fast and they keep draining the pipes into the in-memory log only. On any I/O error the
/// staging file is removed so a partial log is never published.
fn write_run_log(part: &Path, cap: u64, mut rx: tokio::sync::mpsc::Receiver<Vec<u8>>) -> RunLogWriteOutcome {
    use std::io::Write;
    let mut outcome = RunLogWriteOutcome::default();
    let fail = |err: std::io::Error, outcome: &mut RunLogWriteOutcome| {
        tracing::warn!(error = %err, path = %part.display(), "run log write failed; discarding full log");
        let _ = std::fs::remove_file(part);
        outcome.io_failed = true;
    };
    let file = part
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|_| std::fs::File::create(part));
    let mut w = match file {
        Ok(f) => std::io::BufWriter::with_capacity(64 * 1024, f),
        Err(err) => {
            fail(err, &mut outcome);
            return outcome;
        }
    };
    let marker = run_log_cap_marker(cap);
    let limit = cap - marker.len() as u64;
    while let Some(chunk) = rx.blocking_recv() {
        let room = limit - outcome.bytes;
        let res = if chunk.len() as u64 > room {
            let prefix = &chunk[..room as usize];
            outcome.capped = true;
            w.write_all(prefix)
                .and_then(|_| w.write_all(marker.as_bytes()))
                .map(|_| outcome.bytes += prefix.len() as u64 + marker.len() as u64)
        } else {
            w.write_all(&chunk).map(|_| outcome.bytes += chunk.len() as u64)
        };
        if let Err(err) = res {
            drop(w);
            fail(err, &mut outcome);
            return outcome;
        }
        if outcome.capped {
            break;
        }
    }
    drop(rx);
    if let Err(err) = w.flush() {
        drop(w);
        fail(err, &mut outcome);
    }
    outcome
}

/// Full combined output of a run, streamed raw to a `.log.part` staging file by a single
/// blocking task (so disk I/O never stalls Tokio workers) and published as `.log` at
/// completion only when it is worth keeping.
struct RunLogWriter {
    tx: Option<tokio::sync::mpsc::Sender<Vec<u8>>>,
    task: tokio::task::JoinHandle<RunLogWriteOutcome>,
    final_path: PathBuf,
    part_path: PathBuf,
}

impl RunLogWriter {
    fn start(final_path: PathBuf) -> Self {
        Self::start_with_cap(final_path, RUN_LOG_FILE_MAX_BYTES)
    }

    fn start_with_cap(final_path: PathBuf, cap: u64) -> Self {
        let part_path = staging_log_path(&final_path);
        let (tx, rx) = tokio::sync::mpsc::channel(RUN_LOG_CHANNEL_CHUNKS);
        let part = part_path.clone();
        let task = tokio::task::spawn_blocking(move || write_run_log(&part, cap, rx));
        Self { tx: Some(tx), task, final_path, part_path }
    }

    /// A sender for output readers. Sends fail (and should be ignored) once the writer has
    /// stopped on its cap or an I/O error.
    fn sender(&self) -> tokio::sync::mpsc::Sender<Vec<u8>> {
        self.tx.clone().expect("run log writer already finished")
    }

    async fn write(&self, bytes: &[u8]) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(bytes.to_vec()).await;
        }
    }

    /// Closes the stream, waits for the writer to flush, then publishes the log as
    /// `final_path` when `keep` and the output is too big to inline (or was capped);
    /// otherwise deletes the staging file. All reader senders must already be dropped.
    async fn finish(mut self, keep: bool) -> Option<PathBuf> {
        drop(self.tx.take());
        let outcome = match self.task.await {
            Ok(o) => o,
            Err(_) => RunLogWriteOutcome { io_failed: true, ..Default::default() },
        };
        let (final_path, part_path) = (self.final_path, self.part_path);
        tokio::task::spawn_blocking(move || {
            let publish = keep
                && !outcome.io_failed
                && (outcome.bytes > RUN_LOG_INLINE_MAX_BYTES || outcome.capped);
            if !publish {
                let _ = std::fs::remove_file(&part_path);
                return None;
            }
            if let Err(err) = std::fs::rename(&part_path, &final_path) {
                tracing::warn!(error = %err, path = %final_path.display(), "cannot publish run log");
                let _ = std::fs::remove_file(&part_path);
                return None;
            }
            if let Some(dir) = final_path.parent() {
                prune_run_logs(dir, RUN_LOGS_KEEP_PER_WORKTREE, Some(&final_path));
            }
            Some(final_path)
        })
        .await
        .ok()
        .flatten()
    }
}

/// Keeps the newest `keep` finished `.log` files in `dir`. Active runs' `.log.part` staging
/// files are never considered, and `exclude` (the log just published) is always kept so
/// coarse mtime granularity can't prune it.
fn prune_run_logs(dir: &Path, keep: usize, exclude: Option<&Path>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "log"))
        .filter(|p| exclude != Some(p.as_path()))
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    let keep = keep.saturating_sub(usize::from(exclude.is_some()));
    if files.len() <= keep {
        return;
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, p) in files.into_iter().skip(keep) {
        let _ = std::fs::remove_file(p);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckPhase {
    /// Queued and still eligible for cross-slice coalescing before start-tree capture.
    QueuedOpen,
    /// Worker has reserved execution and is capturing `start_tree`; coalescing is closed.
    CapturingStartTree,
    /// Process is actively running.
    Running,
}

struct ActiveCheck {
    run: CheckRun,
    log: Arc<Mutex<BoundedLog>>,
    cancel_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<Option<CheckRun>>,
    phase: CheckPhase,
    requires_writer_quiescence: bool,
    subscriber_count: usize,
}

struct QueuedCheckJob {
    worktree_path: PathBuf,
    spec: CheckSpec,
    worktree_env: HashMap<String, String>,
    run_id: String,
    /// Signaled once registration has persisted and broadcast the initial `Queued` state,
    /// preventing a running worker from overtaking `persist(Queued)`/`broadcast_run(Queued)`.
    ready_rx: watch::Receiver<bool>,
}

#[derive(Default)]
struct WorktreeQueue {
    pending: VecDeque<QueuedCheckJob>,
    worker_running: bool,
}

/// In-memory registry of queued/running checks plus per-worktree execution queues.
#[derive(Default)]
pub struct CheckManager {
    active: Mutex<HashMap<String, ActiveCheck>>,
    /// Completion senders keyed by run id; owned here (not in `ActiveCheck`) so `finalize`
    /// can remove the active entry and then publish the terminal run to waiters.
    done_senders: Mutex<HashMap<String, watch::Sender<Option<CheckRun>>>>,
    queues: Mutex<HashMap<String, WorktreeQueue>>,
    /// Notified whenever a queued check on any worktree starts requiring writer quiescence,
    /// waking any writer currently awaiting an earlier/coalesced check so it detaches cleanly.
    quiescence_notify: Notify,
    /// Worktrees currently being removed (refcounted for overlapping cleanups); new runs
    /// are refused while any `WorktreeClosingGuard` for the slug is alive.
    closing: Mutex<HashMap<String, usize>>,
    /// Run ids whose history was deleted; their executors must never write rows again.
    /// Persisting holds this lock across the check + upsert so deletion can't interleave.
    discarded: Mutex<HashSet<String>>,
    /// Monotonic millisecond clock for `created_at` so replacement runs always sort newer
    /// than superseded active runs queued within the same millisecond.
    last_created_at: AtomicI64,
    /// Test-only hook invoked with the run id at the last point the registry still reports
    /// `Queued` (after the start snapshot, immediately before the Running transition).
    #[cfg(test)]
    pub(crate) before_start_hook: Mutex<Option<Box<dyn Fn(&str) + Send + Sync>>>,
    /// Pending result follow-ups for detached / `wait: false` MCP `check_run` calls, keyed
    /// by watch id. Entries are removed when their watcher finishes, so this stays small.
    followups: Mutex<HashMap<u64, FollowupWatch>>,
    next_followup_id: AtomicU64,
    /// Generation per scratch snapshot slug, bumped on every Fresh rotation. Follow-ups
    /// capture it when registered and are dropped if it changed before they're queued.
    scratch_generations: Mutex<HashMap<String, u64>>,
    /// `job_run` jobs waiting for user approval, keyed by job id (they have no run yet).
    pub(crate) pending_approvals: Mutex<HashMap<String, PendingJobApproval>>,
    /// Test-only sink that receives follow-ups instead of dispatching them to the thread.
    #[cfg(test)]
    pub(crate) followup_hook: Mutex<Option<Box<dyn Fn(&CheckFollowup) + Send + Sync>>>,
}

/// Run ids a follow-up watcher still has to report to `(conversation_id, role)`. A waiting
/// `check_run` from the same role that returns terminal results removes them from `pending`.
struct FollowupWatch {
    conversation_id: String,
    role: String,
    worktree_slug: Option<String>,
    pending: HashSet<String>,
}

/// A `job_run` job whose approval prompt is still open. The calling turn has already
/// returned; approval starts the job, rejection reports back via a follow-up.
pub struct PendingJobApproval {
    pub job_id: String,
    pub worktree: String,
    pub name: String,
    pub cmd: String,
    pub triggered_by: String,
    pub source_run_id: Option<String>,
    pub conversation_id: String,
    pub requested_at: i64,
    /// `job_cancel` withdraws the approval prompt through this.
    pub withdraw_tx: watch::Sender<bool>,
}

impl PendingJobApproval {
    pub fn view(&self) -> serde_json::Value {
        json!({
            "run_id": self.job_id,
            "name": self.name,
            "cmd": self.cmd,
            "status": "awaiting_approval",
            "created_at": self.requested_at,
            "triggered_by": self.triggered_by,
            "source_run_id": self.source_run_id,
            "conversation_id": self.conversation_id,
        })
    }
}

/// Where a check-result follow-up is delivered once its runs finish.
#[derive(Clone)]
pub struct FollowupTarget {
    pub conversation_id: String,
    pub conversation_incarnation: Option<String>,
    pub role: String,
    pub binding_id: Option<String>,
    pub worktree_path: PathBuf,
    /// The originating turn's cancel signal; a cancelled turn gets no follow-up.
    pub cancel_rx: watch::Receiver<bool>,
    pub distill_failures: bool,
}

/// A follow-up message carrying finished check results back to the role that started them.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckFollowup {
    pub conversation_id: String,
    pub conversation_incarnation: Option<String>,
    pub role: String,
    pub binding_id: Option<String>,
    pub content: String,
    /// `(scratch slug, generation)` when the work ran in a scratch snapshot.
    pub scratch: Option<(String, u64)>,
}

fn current_scratch_generation_locked(
    gens: &mut HashMap<String, u64>,
    store: &args0_store::db::Store,
    slug: &str,
) -> u64 {
    if let Some(&generation) = gens.get(slug) {
        return generation;
    }
    let generation = store.get_scratch_generation(slug).unwrap_or(0);
    gens.insert(slug.to_owned(), generation);
    generation
}

pub fn is_scratch_generation_current(state: &AppState, slug: &str, generation: u64) -> bool {
    current_scratch_generation(state, slug) == generation
}

/// Starts a new generation for scratch snapshot `slug` and drops queued follow-ups for
/// the previous one, atomically with respect to [`deliver_followup`].
///
/// Always advances the durable counter strictly past both the stored value and the
/// in-memory high-water mark so a transient database write failure can never cause a
/// later allocation to repeat a generation. Returns `Err` if durable persistence fails
/// so callers (such as `Fresh` scratch dispatch) can fail closed.
pub fn rotate_scratch_generation(
    state: &AppState,
    conversation_id: &str,
    slug: &str,
) -> anyhow::Result<u64> {
    let (result, removed, dispatch_now) = {
        let mut gens = state.checks.scratch_generations.lock().unwrap();
        let prev = current_scratch_generation_locked(&mut gens, &state.store, slug);
        let min_next = prev.saturating_add(1);
        match state.store.advance_scratch_generation(slug, min_next) {
            Ok(generation) => {
                gens.insert(slug.to_owned(), generation);
                let (removed, dispatch_now) = state
                    .thread_queue
                    .invalidate_scratch_generation_and_drain(conversation_id, slug, generation);
                (Ok(generation), removed, dispatch_now)
            }
            Err(error) => {
                tracing::warn!(worktree = slug, %error, "could not persist scratch generation");
                gens.insert(slug.to_owned(), min_next);
                let (removed, dispatch_now) = state
                    .thread_queue
                    .invalidate_scratch_generation_and_drain(conversation_id, slug, min_next);
                (Err(error), removed, dispatch_now)
            }
        }
    };
    if removed > 0 {
        tracing::info!(worktree = %slug, removed, "dropped stale scratch follow-ups on rotation");
        crate::dispatch::finish_queue_mutation(state.clone(), conversation_id, dispatch_now);
    }
    result
}

pub fn current_scratch_generation(state: &AppState, slug: &str) -> u64 {
    let mut gens = state.checks.scratch_generations.lock().unwrap();
    current_scratch_generation_locked(&mut gens, &state.store, slug)
}

pub(crate) fn scratch_generation_of(state: &AppState, worktree_path: &Path) -> Option<(String, u64)> {
    let slug = worktree_path.file_name()?.to_str()?;
    if !args0_acp::worktree::is_scratch_slug(slug) {
        return None;
    }
    Some((slug.to_string(), current_scratch_generation(state, slug)))
}

/// Header line identifying a check-result follow-up message.
pub const CHECK_FOLLOWUP_HEADER: &str = "[args0 check result]";
/// Header line identifying a job-result follow-up message.
pub const JOB_FOLLOWUP_HEADER: &str = "[args0 job result]";

/// A run returned from `enqueue_checks`; `created` is false when an already
/// queued/running run for the same worktree, check name, and definition fingerprint
/// (not yet cancelled) was reused (owned by another caller).
#[derive(Debug, Clone)]
pub struct EnqueuedCheck {
    pub run: CheckRun,
    pub created: bool,
    /// True when the caller is an active writer and must detach immediately to avoid a
    /// writer-quiescence wait cycle (`#895 B2`).
    pub force_detach: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeChecksView {
    pub worktree: String,
    pub tree_sha: Option<String>,
    pub checks: Vec<CheckView>,
    pub summary: ChecksSummary,
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

impl CheckManager {
    pub fn new() -> Self {
        Self::default()
    }

    fn next_created_at(&self) -> i64 {
        let now = now_ms();
        let mut prev = self.last_created_at.load(Ordering::Relaxed);
        loop {
            let next = now.max(prev.saturating_add(1));
            match self.last_created_at.compare_exchange_weak(
                prev,
                next,
                Ordering::SeqCst,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => prev = actual,
            }
        }
    }

    pub fn active_runs(&self, worktree: Option<&str>) -> Vec<CheckRun> {
        let map = self.active.lock().unwrap();
        let mut out: Vec<CheckRun> = map
            .values()
            .filter(|a| worktree.is_none_or(|w| a.run.worktree == w))
            .map(|a| a.run.clone())
            .collect();
        out.sort_by_key(|r| r.created_at);
        out
    }

    /// Returns an active run including its live (bounded) output so far.
    pub fn live_run(&self, run_id: &str) -> Option<CheckRun> {
        let map = self.active.lock().unwrap();
        map.get(run_id).map(|a| {
            let log = a.log.lock().unwrap();
            let mut run = a.run.clone();
            run.output = log.render();
            run.output_truncated = log.is_truncated();
            run
        })
    }

    pub fn cancel(&self, run_id: &str) -> bool {
        let map = self.active.lock().unwrap();
        match map.get(run_id) {
            Some(a) => {
                // `send_replace` stores the flag even when no receiver exists yet (queued runs
                // subscribe only when their executor starts); `send` would silently drop it.
                a.cancel_tx.send_replace(true);
                true
            }
            None => false,
        }
    }

    /// Waits until the run reaches a terminal state. Returns `None` if the run is unknown
    /// to the in-memory registry (e.g. it already finished; callers should consult the store).
    pub async fn wait_for(&self, run_id: &str) -> Option<CheckRun> {
        let mut rx = {
            let map = self.active.lock().unwrap();
            map.get(run_id)?.done_rx.clone()
        };
        loop {
            if let Some(done) = rx.borrow().clone() {
                return Some(done);
            }
            if rx.changed().await.is_err() {
                return rx.borrow().clone();
            }
        }
    }

    /// Publishes `run` (status `Running`) unless the run was cancelled. The cancel flag is
    /// read under the same registry lock `cancel()` takes, so a cancel either lands before
    /// this transition (and the command never spawns) or observes `Running`.
    fn try_mark_running(&self, run: &CheckRun) -> bool {
        let mut map = self.active.lock().unwrap();
        let Some(a) = map.get_mut(&run.id) else {
            return false;
        };
        if *a.cancel_tx.borrow() {
            return false;
        }
        a.phase = CheckPhase::Running;
        a.run = run.without_output();
        true
    }

    fn try_begin_start_tree_capture(&self, run_id: &str) -> bool {
        let mut map = self.active.lock().unwrap();
        let Some(a) = map.get_mut(run_id) else {
            return false;
        };
        if *a.cancel_tx.borrow() {
            return false;
        }
        a.phase = CheckPhase::CapturingStartTree;
        true
    }

    pub fn cancel_if_sole_subscriber(&self, run_id: &str) -> bool {
        let mut map = self.active.lock().unwrap();
        let Some(a) = map.get_mut(run_id) else {
            return false;
        };
        if a.subscriber_count > 1 {
            a.subscriber_count -= 1;
            return false;
        }
        a.cancel_tx.send_replace(true);
        true
    }
}

/// Tells UIs a worktree's set of approval-pending jobs changed (runs announce themselves
/// through `check_updated`).
pub fn broadcast_jobs_changed(state: &AppState, worktree: &str) {
    state.broadcast_json(&json!({ "type": "jobs_changed", "worktree": worktree }));
}

/// Background work of a worktree for the UI: jobs awaiting approval, every queued/running
/// check or job, and the most recent finished jobs.
#[derive(Debug, Clone, Serialize)]
pub struct BackgroundView {
    pub worktree: String,
    pub pending: Vec<serde_json::Value>,
    pub active: Vec<CheckRun>,
    pub recent_jobs: Vec<CheckRun>,
}

/// Finished jobs listed in `BackgroundView::recent_jobs`.
const RECENT_JOBS_LIMIT: usize = 5;

pub fn background_view(state: &AppState, worktree: &str) -> BackgroundView {
    let mut pending: Vec<(i64, serde_json::Value)> = state
        .checks
        .pending_approvals
        .lock()
        .unwrap()
        .values()
        .filter(|p| p.worktree == worktree)
        .map(|p| (p.requested_at, p.view()))
        .collect();
    pending.sort_by_key(|(t, _)| *t);
    let active = state
        .checks
        .active_runs(Some(worktree))
        .into_iter()
        .map(|r| r.without_output())
        .collect();
    let recent_jobs = state
        .store
        .list_check_runs(worktree, None, 100)
        .unwrap_or_default()
        .into_iter()
        .filter(|r| args0_core::checks::is_job_run_name(&r.name) && r.status.is_terminal())
        .take(RECENT_JOBS_LIMIT)
        .collect();
    BackgroundView {
        worktree: worktree.to_string(),
        pending: pending.into_iter().map(|(_, v)| v).collect(),
        active,
        recent_jobs,
    }
}

fn broadcast_run(state: &AppState, run: &CheckRun) {
    state.broadcast_json(&json!({
        "type": "check_updated",
        "run": run.without_output(),
    }));
}

fn persist(state: &AppState, run: &CheckRun) {
    let discarded = state.checks.discarded.lock().unwrap();
    if discarded.contains(&run.id) {
        return;
    }
    if let Err(err) = state.store.upsert_check_run(run) {
        tracing::warn!(error = %err, run_id = %run.id, "failed persisting check run");
    }
}

/// Resolves the requested check specs (`names` empty => all configured checks).
pub fn resolve_specs(state: &AppState, names: &[String]) -> Result<Vec<CheckSpec>> {
    let cfg = state.config_snapshot();
    if cfg.checks.is_empty() {
        bail!("no [[checks]] are configured in .args0/config.toml");
    }
    // `all` is reserved by `validate_check_name`, so it can never shadow a real check.
    let wanted: Vec<&str> = names
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(ALL_CHECKS_SELECTOR))
        .collect();
    if wanted.is_empty() {
        return Ok(cfg.checks.clone());
    }
    let mut out: Vec<CheckSpec> = Vec::new();
    for name in wanted {
        let Some(spec) = cfg.find_check(name) else {
            let known: Vec<&str> = cfg.checks.iter().map(|c| c.name.as_str()).collect();
            bail!("unknown check `{name}` (configured: {})", known.join(", "));
        };
        if !out.iter().any(|s| s.name == spec.name) {
            out.push(spec.clone());
        }
    }
    Ok(out)
}

/// True when `path` is still a git checkout (a worktree's `.git` file or a repo's `.git` dir).
fn worktree_checkout_exists(path: &Path) -> bool {
    path.is_dir() && path.join(".git").exists()
}

/// Queues the given checks for a worktree and starts a sequential executor task.
/// Checks already queued/running for the same worktree, name, and definition fingerprint
/// (and not yet cancelled) are reused rather than duplicated (returned with `created = false`);
/// redefined checks queue separately behind any obsolete active run. Fails while the worktree
/// is being removed.
pub fn enqueue_checks(
    state: &AppState,
    worktree: &str,
    worktree_path: PathBuf,
    specs: Vec<CheckSpec>,
    triggered_by: &str,
) -> Result<Vec<EnqueuedCheck>> {
    enqueue_checks_with_source(state, worktree, worktree_path, specs, triggered_by, None)
}

pub fn enqueue_checks_with_source(
    state: &AppState,
    worktree: &str,
    worktree_path: PathBuf,
    specs: Vec<CheckSpec>,
    triggered_by: &str,
    source_run_id: Option<String>,
) -> Result<Vec<EnqueuedCheck>> {
    let worktree = worktree.trim();
    if worktree.is_empty() {
        bail!("worktree cannot be empty");
    }
    let worktree_env = state.config_snapshot().worktree.env;
    let mut result = Vec::with_capacity(specs.len());
    let (ready_tx, ready_rx) = watch::channel(false);
    let mut new_jobs: Vec<QueuedCheckJob> = Vec::new();
    let mut created: Vec<CheckRun> = Vec::new();
    let mut spawn_worker = false;
    let mut notify_quiescence = false;
    {
        // Hold the registry lock across lookup + insert + FIFO queue append so concurrent
        // requests for the same worktree/check/definition reuse one active run and any new
        // runs execute in exact registration order.
        let mut active = state.checks.active.lock().unwrap();
        if state.checks.closing.lock().unwrap().contains_key(worktree) {
            bail!("worktree `{worktree}` is being removed; checks cannot be started");
        }
        // The caller resolved `worktree_path` earlier, possibly before a cleanup that has
        // since removed the directory and dropped its closing guard. Re-validate inside the
        // registration boundary: `forget_worktree` marks the worktree closing before it
        // collects active runs, so a run registered here is either seen (and discarded) by
        // an in-flight cleanup, or registered against a directory that still exists.
        if !worktree_checkout_exists(&worktree_path) {
            bail!("worktree `{worktree}` no longer exists; checks cannot be started");
        }
        let sibling_writers = state
            .worktree_locks
            .active_non_paused_writers_other_than(worktree, source_run_id.as_deref());
        let caller_is_writer = source_run_id.as_deref().is_some_and(|rid| {
            state
                .worktree_locks
                .lease_for_run(worktree, rid)
                .is_some_and(|k| k.is_writer())
        });
        let needs_quiescence = sibling_writers > 0;
        let has_any_writers = state.worktree_locks.has_active_writers(worktree);

        let mut done_senders = state.checks.done_senders.lock().unwrap();
        for spec in specs {
            let fingerprint = check_fingerprint(&spec, &worktree_env);
            let same_caller_or_idle_ui = |a: &ActiveCheck| -> bool {
                match (&source_run_id, &a.run.source_run_id) {
                    (Some(me), Some(orig)) => me == orig,
                    (None, None) => !has_any_writers,
                    _ => false,
                }
            };
            let existing_id = active
                .iter()
                .filter(|(_, a)| {
                    a.run.worktree == worktree
                        && a.run.name == spec.name
                        && a.run.spec_fingerprint.as_deref() == Some(fingerprint.as_str())
                        && !*a.cancel_tx.borrow()
                        && (a.phase == CheckPhase::QueuedOpen || same_caller_or_idle_ui(a))
                })
                .max_by_key(|(_, a)| a.run.created_at)
                .map(|(id, _)| id.clone());
            if let Some(eid) = existing_id {
                let target_created_at = active.get(&eid).expect("just found").run.created_at;
                let any_quiescence_ahead = active.values().any(|a| {
                    a.run.worktree == worktree
                        && !*a.cancel_tx.borrow()
                        && a.requires_writer_quiescence
                        && a.run.created_at <= target_created_at
                });
                let existing = active.get_mut(&eid).expect("just found");
                if needs_quiescence
                    && existing.phase == CheckPhase::QueuedOpen
                    && !existing.requires_writer_quiescence
                {
                    existing.requires_writer_quiescence = true;
                    notify_quiescence = true;
                }
                existing.subscriber_count = existing.subscriber_count.saturating_add(1);
                let force_detach = caller_is_writer
                    && (needs_quiescence
                        || existing.requires_writer_quiescence
                        || any_quiescence_ahead);
                result.push(EnqueuedCheck {
                    run: existing.run.clone(),
                    created: false,
                    force_detach,
                });
                continue;
            }
            let created_at = state.checks.next_created_at();
            let any_quiescence_ahead = active.values().any(|a| {
                a.run.worktree == worktree
                    && !*a.cancel_tx.borrow()
                    && a.requires_writer_quiescence
                    && a.run.created_at <= created_at
            });
            let run = CheckRun {
                id: Uuid::new_v4().simple().to_string(),
                worktree: worktree.to_string(),
                name: spec.name.clone(),
                cmd: spec.cmd.clone(),
                required: spec.required,
                tree_sha: None,
                status: CheckStatus::Queued,
                exit_code: None,
                created_at,
                started_at: None,
                finished_at: None,
                duration_ms: None,
                output: String::new(),
                output_truncated: false,
                triggered_by: triggered_by.to_string(),
                spec_fingerprint: Some(fingerprint),
                error: None,
                source_run_id: source_run_id.clone(),
            };
            if needs_quiescence {
                notify_quiescence = true;
            }
            let (cancel_tx, _) = watch::channel(false);
            let (done_tx, done_rx) = watch::channel(None);
            done_senders.insert(run.id.clone(), done_tx);
            active.insert(
                run.id.clone(),
                ActiveCheck {
                    run: run.clone(),
                    log: Arc::new(Mutex::new(BoundedLog::default())),
                    cancel_tx,
                    done_rx,
                    phase: CheckPhase::QueuedOpen,
                    requires_writer_quiescence: needs_quiescence,
                    subscriber_count: 1,
                },
            );
            new_jobs.push(QueuedCheckJob {
                worktree_path: worktree_path.clone(),
                spec,
                worktree_env: worktree_env.clone(),
                run_id: run.id.clone(),
                ready_rx: ready_rx.clone(),
            });
            result.push(EnqueuedCheck {
                run: run.clone(),
                created: true,
                force_detach: caller_is_writer && (needs_quiescence || any_quiescence_ahead),
            });
            created.push(run);
        }
        if !new_jobs.is_empty() {
            let mut queues = state.checks.queues.lock().unwrap();
            let queue = queues.entry(worktree.to_string()).or_default();
            queue.pending.extend(new_jobs);
            if !queue.worker_running {
                queue.worker_running = true;
                spawn_worker = true;
            }
        }
    }
    if notify_quiescence {
        state.checks.quiescence_notify.notify_waiters();
    }
    for run in &created {
        persist(state, run);
        broadcast_run(state, run);
    }
    let _ = ready_tx.send(true);

    if spawn_worker {
        let st = state.clone();
        let wt = worktree.to_string();
        tokio::spawn(run_worktree_queue(st, wt));
    }

    Ok(result)
}

/// Registers and immediately starts an ad-hoc `job_run` job. Unlike configured checks,
/// jobs never reuse an existing run and never wait in the worktree's FIFO check queue: a
/// multi-hour job must not block (or be blocked by) the worktree's checks.
pub fn enqueue_job(
    state: &AppState,
    worktree: &str,
    worktree_path: PathBuf,
    spec: CheckSpec,
    triggered_by: &str,
    job_id: Option<String>,
    source_run_id: Option<String>,
) -> Result<CheckRun> {
    debug_assert!(spec.job, "enqueue_job requires a job spec");
    let worktree = worktree.trim();
    if worktree.is_empty() {
        bail!("worktree cannot be empty");
    }
    // Validates the cwd shape up front so a bad request fails the tool call, not the run.
    spec.safe_cwd()?;
    let worktree_env = state.config_snapshot().worktree.env;
    let run = {
        let mut active = state.checks.active.lock().unwrap();
        if state.checks.closing.lock().unwrap().contains_key(worktree) {
            bail!("worktree `{worktree}` is being removed; jobs cannot be started");
        }
        if !worktree_checkout_exists(&worktree_path) {
            bail!("worktree `{worktree}` no longer exists; jobs cannot be started");
        }
        let run = CheckRun {
            id: job_id.unwrap_or_else(|| Uuid::new_v4().simple().to_string()),
            worktree: worktree.to_string(),
            name: spec.name.clone(),
            cmd: spec.cmd.clone(),
            required: false,
            tree_sha: None,
            status: CheckStatus::Queued,
            exit_code: None,
            created_at: state.checks.next_created_at(),
            started_at: None,
            finished_at: None,
            duration_ms: None,
            output: String::new(),
            output_truncated: false,
            triggered_by: triggered_by.to_string(),
            spec_fingerprint: Some(check_fingerprint(&spec, &worktree_env)),
            error: None,
            source_run_id,
        };
        let (cancel_tx, _) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(None);
        state
            .checks
            .done_senders
            .lock()
            .unwrap()
            .insert(run.id.clone(), done_tx);
        active.insert(
            run.id.clone(),
            ActiveCheck {
                run: run.clone(),
                log: Arc::new(Mutex::new(BoundedLog::default())),
                cancel_tx,
                done_rx,
                phase: CheckPhase::Running,
                requires_writer_quiescence: false,
                subscriber_count: 1,
            },
        );
        run
    };
    // Persist + broadcast `Queued` before the executor can move the run to `Running`.
    persist(state, &run);
    broadcast_run(state, &run);
    let st = state.clone();
    let wt = worktree.to_string();
    let run_id = run.id.clone();
    tokio::spawn(async move {
        execute_check(&st, &wt, &worktree_path, &spec, &worktree_env, &run_id).await;
    });
    Ok(run)
}

struct WorktreeWorkerGuard {
    manager: Arc<CheckManager>,
    worktree: String,
    armed: bool,
}

impl Drop for WorktreeWorkerGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut map) = self.manager.queues.lock() {
            if let Some(q) = map.get_mut(&self.worktree) {
                q.worker_running = false;
                if q.pending.is_empty() {
                    map.remove(&self.worktree);
                }
            }
        }
    }
}

/// True when any still-active check in `run_ids` (or any non-cancelled check queued ahead of
/// them on `worktree`) requires writer quiescence, meaning an active writer awaiting `run_ids`
/// synchronously would otherwise wait on itself.
pub fn worktree_has_quiescence_barrier_for_runs(
    state: &AppState,
    worktree: &str,
    run_ids: &[String],
) -> bool {
    let active = state.checks.active.lock().unwrap();
    let Some(max_target_created_at) = run_ids
        .iter()
        .filter_map(|id| active.get(id))
        .filter(|a| !*a.cancel_tx.borrow())
        .map(|a| a.run.created_at)
        .max()
    else {
        return false;
    };
    active.values().any(|a| {
        a.run.worktree == worktree
            && !*a.cancel_tx.borrow()
            && a.requires_writer_quiescence
            && a.run.created_at <= max_target_created_at
    })
}

/// Resolves as soon as any still-active check in `run_ids` (or any check ahead of them on
/// `worktree`) becomes gated on writer quiescence (e.g. when a sibling writer or UI action
/// coalesces onto a `QueuedOpen` check while the originating writer is already awaiting).
pub async fn wait_for_writer_quiescence_detach(
    state: &AppState,
    worktree: &str,
    run_ids: &[String],
) {
    loop {
        let notified = state.checks.quiescence_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if worktree_has_quiescence_barrier_for_runs(state, worktree, run_ids) {
            return;
        }
        notified.await;
    }
}

async fn run_worktree_queue(state: AppState, worktree: String) {
    let mut guard = WorktreeWorkerGuard {
        manager: Arc::clone(&state.checks),
        worktree: worktree.clone(),
        armed: true,
    };
    let mut wave_budget: HashSet<String> = HashSet::new();
    let mut wave_hold: Option<crate::state::WaveCheckHoldGuard> = None;
    loop {
        let mut job = {
            let mut queues = state.checks.queues.lock().unwrap();
            match queues.get_mut(&worktree).and_then(|q| q.pending.pop_front()) {
                Some(job) => job,
                None => {
                    queues.remove(&worktree);
                    guard.armed = false;
                    break;
                }
            }
        };
        while !*job.ready_rx.borrow() {
            if job.ready_rx.changed().await.is_err() {
                break;
            }
        }
        let in_current_wave = wave_budget.remove(&job.run_id);
        if !in_current_wave && wave_hold.is_some() {
            // Arrived after the bounded wave snapshot: release the wave hold and yield so
            // waiting FIFO writer tickets can enter before post-wave checks run.
            wave_hold = None;
            wave_budget.clear();
            tokio::task::yield_now().await;
        }
        let quiescence_info = {
            let mut map = state.checks.active.lock().unwrap();
            if let Some(a) = map.get_mut(&job.run_id) {
                let live_other_writers = state
                    .worktree_locks
                    .active_non_paused_writers_other_than(&worktree, a.run.source_run_id.as_deref());
                let newly_upgraded = !a.requires_writer_quiescence && live_other_writers > 0;
                if newly_upgraded {
                    a.requires_writer_quiescence = true;
                }
                Some((
                    a.requires_writer_quiescence,
                    newly_upgraded,
                    a.cancel_tx.subscribe(),
                ))
            } else {
                None
            }
        };
        if quiescence_info.as_ref().is_some_and(|(_, upgraded, _)| *upgraded) {
            state.checks.quiescence_notify.notify_waiters();
        }
        if let Some((true, _, cancel_rx)) = quiescence_info {
            if wave_hold.is_none() {
                wave_hold = state
                    .worktree_locks
                    .wait_for_writers_idle_and_hold_wave(&worktree, &job.run_id, cancel_rx)
                    .await;
                if wave_hold.is_some() {
                    // Bounded check wave (`#895 B2`): snapshot the set of jobs ALREADY queued
                    // when writers reached quiescence so continuously arriving checks cannot
                    // starve waiting FIFO writer tickets indefinitely.
                    wave_budget.clear();
                    let queues = state.checks.queues.lock().unwrap();
                    if let Some(q) = queues.get(&worktree) {
                        for pending_job in &q.pending {
                            wave_budget.insert(pending_job.run_id.clone());
                        }
                    }
                }
            }
        } else if !in_current_wave {
            wave_hold = None;
            wave_budget.clear();
        }
        execute_check(
            &state,
            &worktree,
            &job.worktree_path,
            &job.spec,
            &job.worktree_env,
            &job.run_id,
        )
        .await;
        if wave_budget.is_empty() && wave_hold.is_some() {
            wave_hold = None;
            tokio::task::yield_now().await;
        }
    }
}

fn finalize(state: &AppState, mut run: CheckRun, log: &Arc<Mutex<BoundedLog>>) -> CheckRun {
    {
        let l = log.lock().unwrap();
        run.output = l.render();
        run.output_truncated = l.is_truncated();
    }
    if run.finished_at.is_none() {
        run.finished_at = Some(now_ms());
    }
    persist(state, &run);
    broadcast_run(state, &run);
    state.checks.active.lock().unwrap().remove(&run.id);
    state.checks.discarded.lock().unwrap().remove(&run.id);
    let tx = state.checks.done_senders.lock().unwrap().remove(&run.id);
    if let Some(tx) = tx {
        let _ = tx.send(Some(run.clone()));
    }
    run
}

/// Lines waiting to be streamed, bounded at ingestion (oldest dropped first).
#[derive(Default)]
struct PendingLines {
    lines: VecDeque<String>,
    skipped: usize,
}

impl PendingLines {
    fn push(&mut self, line: String) {
        if self.lines.len() >= MAX_PENDING_LINES {
            self.lines.pop_front();
            self.skipped += 1;
        }
        self.lines.push_back(line);
    }

    /// Drains up to `max` most recent lines, prefixed by a marker for anything skipped.
    fn take(&mut self, max: usize) -> Vec<String> {
        if self.lines.is_empty() && self.skipped == 0 {
            return Vec::new();
        }
        let mut skipped = std::mem::take(&mut self.skipped);
        let mut lines: Vec<String> = std::mem::take(&mut self.lines).into();
        if lines.len() > max {
            let extra = lines.len() - max;
            lines.drain(..extra);
            skipped += extra;
        }
        if skipped > 0 {
            lines.insert(0, format!("… [{skipped} lines not streamed; see full log] …"));
        }
        lines
    }
}

fn spawn_reader<R>(
    mut reader: R,
    log: Arc<Mutex<BoundedLog>>,
    pending: Arc<Mutex<PendingLines>>,
    file: tokio::sync::mpsc::Sender<Vec<u8>>,
) -> tokio::task::JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        // Fixed-size chunks + a line assembler that caps each line, so newline-free output
        // never grows memory beyond CHECK_LOG_MAX_LINE_BYTES per stream. The disk log gets
        // the raw bytes before clipping, so it holds the complete output.
        let mut buf = vec![0u8; READ_CHUNK_BYTES];
        let mut asm = LineAssembler::default();
        let emit = |line: String| {
            let stored = log.lock().unwrap().push_line(&line);
            pending.lock().unwrap().push(stored);
        };
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if !file.is_closed() {
                        let _ = file.send(buf[..n].to_vec()).await;
                    }
                    for line in asm.push(&buf[..n]) {
                        emit(line);
                    }
                }
            }
        }
        if let Some(line) = asm.finish() {
            emit(line);
        }
    })
}

fn flush_pending(state: &AppState, run: &CheckRun, pending: &Arc<Mutex<PendingLines>>) {
    let lines = pending.lock().unwrap().take(MAX_LINES_PER_FLUSH);
    if lines.is_empty() {
        return;
    }
    state.broadcast_json(&json!({
        "type": "check_log",
        "run_id": run.id,
        "worktree": run.worktree,
        "name": run.name,
        "lines": lines,
    }));
}

#[cfg(unix)]
async fn kill_process_group(pgid: u32) {
    // The child was spawned as its own process-group leader; signal the whole group so
    // grandchildren (cargo -> rustc, pnpm -> node, stray `&` jobs) don't keep running or
    // hold the output pipes open.
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{pgid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
}

#[cfg(unix)]
async fn kill_process_tree(child: &mut tokio::process::Child, pgid: Option<u32>) {
    if let Some(pid) = pgid {
        kill_process_group(pid).await;
    }
    let _ = child.kill().await;
}

#[cfg(not(unix))]
async fn kill_process_tree(child: &mut tokio::process::Child, _pgid: Option<u32>) {
    let _ = child.kill().await;
}

fn check_env(
    state: &AppState,
    spec: &CheckSpec,
    worktree: &str,
    worktree_path: &Path,
    worktree_env: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut env = expand_worktree_env(
        worktree_env,
        &state.project_root,
        &state.data_dir,
        worktree_path,
        worktree,
    );
    env.extend(expand_worktree_env(
        &spec.env,
        &state.project_root,
        &state.data_dir,
        worktree_path,
        worktree,
    ));
    env.insert("ARGS0_CHECK".into(), spec.name.clone());
    env.insert("ARGS0_WORKTREE".into(), worktree.to_string());
    env.insert(
        "ARGS0_WORKTREE_PATH".into(),
        worktree_path.to_string_lossy().into_owned(),
    );
    env
}

/// Resolves the check's working directory and verifies — after following symlinks — that
/// it is a directory inside the worktree.
fn resolve_check_cwd(worktree_path: &Path, spec: &CheckSpec) -> Result<PathBuf> {
    let root = worktree_path
        .canonicalize()
        .map_err(|e| anyhow::anyhow!("failed resolving worktree {}: {e}", worktree_path.display()))?;
    let Some(rel) = spec.safe_cwd()? else {
        return Ok(root);
    };
    let joined = root.join(&rel);
    let canon = joined.canonicalize().map_err(|_| {
        anyhow::anyhow!("check working directory `{rel}` does not exist in the worktree")
    })?;
    if !canon.starts_with(&root) {
        bail!(
            "check working directory `{rel}` resolves outside the worktree ({})",
            canon.display()
        );
    }
    if !canon.is_dir() {
        bail!("check working directory `{rel}` is not a directory");
    }
    Ok(canon)
}

async fn execute_check(
    state: &AppState,
    worktree: &str,
    worktree_path: &Path,
    spec: &CheckSpec,
    worktree_env: &HashMap<String, String>,
    run_id: &str,
) -> CheckRun {
    let (mut run, log, mut cancel_rx) = {
        let map = state.checks.active.lock().unwrap();
        let Some(a) = map.get(run_id) else {
            return CheckRun {
                id: run_id.to_string(),
                worktree: worktree.to_string(),
                name: spec.name.clone(),
                cmd: spec.cmd.clone(),
                required: spec.required,
                tree_sha: None,
                status: CheckStatus::Error,
                exit_code: None,
                created_at: now_ms(),
                started_at: None,
                finished_at: Some(now_ms()),
                duration_ms: None,
                output: String::new(),
                output_truncated: false,
                triggered_by: String::new(),
                spec_fingerprint: None,
                error: Some("check run vanished before execution".into()),
                source_run_id: None,
            };
        };
        (a.run.clone(), Arc::clone(&a.log), a.cancel_tx.subscribe())
    };

    if *cancel_rx.borrow() {
        run.status = CheckStatus::Cancelled;
        run.error = Some("cancelled before start".into());
        return finalize(state, run, &log);
    }

    let cwd = match resolve_check_cwd(worktree_path, spec) {
        Ok(p) => p,
        Err(err) => {
            run.status = CheckStatus::Error;
            run.error = Some(err.to_string());
            return finalize(state, run, &log);
        }
    };

    let env = check_env(state, spec, worktree, worktree_path, worktree_env);
    if let Some(target_dir) = env.get("CARGO_TARGET_DIR") {
        let p = Path::new(target_dir);
        if p.starts_with(&state.data_dir) {
            let _ = std::fs::create_dir_all(p);
        }
    }

    // Atomically close cross-slice coalescing BEFORE capturing `start_tree` (`#895 B2`) so
    // any concurrent request arriving during the snapshot starts a fresh queued run.
    if !spec.job && !state.checks.try_begin_start_tree_capture(run_id) {
        run.status = CheckStatus::Cancelled;
        run.started_at = None;
        run.error = Some("cancelled before start".into());
        return finalize(state, run, &log);
    }

    // Jobs don't attest to a tree (they routinely write outputs), so skip both snapshots.
    let start_tree = if spec.job {
        None
    } else {
        state.worktrees.snapshot_tree(worktree_path).await.ok()
    };
    #[cfg(test)]
    if let Some(hook) = state.checks.before_start_hook.lock().unwrap().as_ref() {
        hook(run_id);
    }
    run.tree_sha = start_tree.clone();
    run.status = CheckStatus::Running;
    run.started_at = Some(now_ms());
    // Atomic Queued -> Running transition: a cancel accepted while the registry still says
    // `Queued` (e.g. during the awaited snapshot) prevents the command from ever spawning;
    // a cancel after this point sees `Running` and kills the process group as usual.
    if !state.checks.try_mark_running(&run) {
        run.status = CheckStatus::Cancelled;
        run.started_at = None;
        run.error = Some("cancelled before start".into());
        return finalize(state, run, &log);
    }
    persist(state, &run);
    broadcast_run(state, &run);

    let header = format!("$ {}", spec.cmd);
    log.lock().unwrap().push_line(&header);
    // Tee the raw output to disk; published at completion only if too big to inline.
    let log_writer = RunLogWriter::start(run_log_path(state, worktree, run_id));
    log_writer.write(format!("{header}\n").as_bytes()).await;

    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(&spec.cmd)
        .current_dir(&cwd)
        .envs(&env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Checks must not inherit workbench credentials either (SEC-3).
    crate::services::scrub_inherited_credentials(&mut cmd, state, &env);
    #[cfg(unix)]
    cmd.process_group(0);

    let started = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            log_writer.finish(false).await;
            run.status = CheckStatus::Error;
            run.error = Some(format!("failed to spawn command: {err}"));
            return finalize(state, run, &log);
        }
    };
    // Captured now: `Child::id()` returns None once the child has been reaped.
    let pgid = child.id();

    let pending: Arc<Mutex<PendingLines>> = Arc::new(Mutex::new(PendingLines::default()));
    let mut readers = Vec::new();
    if let Some(out) = child.stdout.take() {
        readers.push(spawn_reader(out, Arc::clone(&log), Arc::clone(&pending), log_writer.sender()));
    }
    if let Some(err) = child.stderr.take() {
        readers.push(spawn_reader(err, Arc::clone(&log), Arc::clone(&pending), log_writer.sender()));
    }

    let timeout = Duration::from_secs(spec.effective_timeout_secs());
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut ticker = tokio::time::interval(LOG_FLUSH_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    enum Outcome {
        Exited(std::io::Result<std::process::ExitStatus>),
        TimedOut,
        Cancelled,
    }

    let outcome = loop {
        tokio::select! {
            status = child.wait() => break Outcome::Exited(status),
            _ = &mut deadline => break Outcome::TimedOut,
            // Only an explicit cancel stops the check. The sender lives in the manager's
            // `active` entry until `finalize`, so a closed channel is not a cancel request.
            _ = wait_for_cancel(&mut cancel_rx) => break Outcome::Cancelled,
            _ = ticker.tick() => flush_pending(state, &run, &pending),
        }
    };

    match &outcome {
        Outcome::TimedOut | Outcome::Cancelled => kill_process_tree(&mut child, pgid).await,
        Outcome::Exited(_) => {
            // Reap any lingering background processes started by the check script.
            #[cfg(unix)]
            if let Some(pid) = pgid {
                kill_process_group(pid).await;
            }
        }
    }

    for mut r in readers {
        if tokio::time::timeout(READER_DRAIN_TIMEOUT, &mut r).await.is_err() {
            // A descendant escaped the process group and still holds the pipe open.
            r.abort();
            // Ensure the aborted reader's log sender is dropped before closing the writer.
            let _ = r.await;
        }
    }
    flush_pending(state, &run, &pending);
    log_writer.finish(true).await;

    run.duration_ms = Some(started.elapsed().as_millis().min(u64::MAX as u128) as u64);
    run.finished_at = Some(now_ms());
    match outcome {
        Outcome::Exited(Ok(status)) => {
            run.exit_code = status.code();
            run.status = if status.success() {
                CheckStatus::Passed
            } else {
                CheckStatus::Failed
            };
            if status.code().is_none() {
                run.error = Some("check terminated by signal".into());
            }
        }
        Outcome::Exited(Err(err)) => {
            run.status = CheckStatus::Error;
            run.error = Some(format!("failed waiting for check: {err}"));
        }
        Outcome::TimedOut => {
            run.status = CheckStatus::TimedOut;
            run.error = Some(format!("timed out after {}s", timeout.as_secs()));
        }
        Outcome::Cancelled => {
            run.status = CheckStatus::Cancelled;
            run.error = Some("cancelled".into());
        }
    }

    // A result only attests to a single tree: if the worktree changed while the check ran
    // (agent edits, or the check itself writing non-ignored files) it is immediately stale.
    if start_tree.is_some() {
        let end_tree = state.worktrees.snapshot_tree(worktree_path).await.ok();
        if end_tree != start_tree {
            run.tree_sha = None;
            let note = "worktree changed while the check was running; result is stale";
            run.error = Some(match run.error.take() {
                Some(e) => format!("{e}; {note}"),
                None => note.to_string(),
            });
        }
    }

    finalize(state, run, &log)
}

/// Builds the freshness-aware check view for a worktree at its current snapshot tree.
pub async fn worktree_checks_view(
    state: &AppState,
    worktree: &str,
    worktree_path: &Path,
) -> WorktreeChecksView {
    let cfg = state.config_snapshot();
    let tree_sha = if cfg.checks.is_empty() {
        None
    } else {
        state.worktrees.snapshot_tree(worktree_path).await.ok()
    };
    let latest = state.store.latest_check_runs(worktree).unwrap_or_default();
    let (checks, summary) = summarize_checks(
        &cfg.checks,
        &latest,
        tree_sha.as_deref(),
        &cfg.worktree.env,
    );
    WorktreeChecksView {
        worktree: worktree.to_string(),
        tree_sha,
        checks,
        summary,
    }
}

/// Looks up a run by id, preferring live in-memory output for active runs.
pub fn get_run(state: &AppState, run_id: &str) -> Option<CheckRun> {
    state
        .checks
        .live_run(run_id)
        .or_else(|| state.store.get_check_run(run_id).ok().flatten())
}

/// Awaits a terminal result for a run (live registry first, then the store).
pub async fn await_run(state: &AppState, run_id: &str) -> Option<CheckRun> {
    if let Some(done) = state.checks.wait_for(run_id).await {
        return Some(done);
    }
    state.store.get_check_run(run_id).ok().flatten()
}

/// Resolves once `rx` observes `true`; never resolves if the sender is dropped without
/// cancelling (a turn that simply ended is not a cancellation).
pub async fn wait_for_cancel(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Cancels `owned` runs if the turn is cancelled before they finish. Runs reused from other
/// callers are never passed here, so one caller's cancellation can't kill another's checks.
pub fn cancel_owned_on_turn_cancel(
    state: &AppState,
    owned: Vec<String>,
    mut cancel_rx: watch::Receiver<bool>,
) {
    if owned.is_empty() {
        return;
    }
    let st = state.clone();
    tokio::spawn(async move {
        let all_done = async {
            for id in &owned {
                st.checks.wait_for(id).await;
            }
        };
        tokio::select! {
            _ = all_done => {}
            _ = wait_for_cancel(&mut cancel_rx) => {
                for id in &owned {
                    st.checks.cancel_if_sole_subscriber(id);
                }
            }
        }
    });
}

/// Records that `role` in `conversation_id` gets the results for `run_ids` from a waiting
/// `check_run` (which either returns them or registers its own watcher on detach), so
/// earlier pending follow-ups don't deliver them a second time.
pub fn mark_results_delivered(state: &AppState, conversation_id: &str, role: &str, run_ids: &[String]) {
    let mut followups = state.checks.followups.lock().unwrap();
    for watch in followups.values_mut() {
        if watch.conversation_id == conversation_id && watch.role.eq_ignore_ascii_case(role) {
            for id in run_ids {
                watch.pending.remove(id);
            }
        }
    }
}

/// Inline excerpt budget for a passing run whose full log was kept on disk.
const FOLLOWUP_TAIL_PASSED_BYTES: usize = 1_200;
/// Inline excerpt budget for a non-passing run whose full log was kept on disk.
const FOLLOWUP_TAIL_FAILED_BYTES: usize = 6_000;

fn human_duration(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let secs = ms / 1_000;
    match secs {
        0..=59 => format!("{:.1}s", ms as f64 / 1_000.0),
        60..=3_599 => format!("{}m {}s", secs / 60, secs % 60),
        _ => format!("{}h {}m", secs / 3_600, (secs % 3_600) / 60),
    }
}

fn human_bytes(n: u64) -> String {
    match n {
        0..=1_023 => format!("{n} B"),
        1_024..=1_048_575 => format!("{:.1} KiB", n as f64 / 1_024.0),
        _ => format!("{:.1} MiB", n as f64 / 1_048_576.0),
    }
}

fn longest_backtick_run(text: &str) -> usize {
    let mut longest = 0;
    let mut cur = 0;
    for c in text.chars() {
        if c == '`' {
            cur += 1;
            longest = longest.max(cur);
        } else {
            cur = 0;
        }
    }
    longest
}

/// A Markdown code fence longer than any backtick run inside `text`.
fn fence_for(text: &str) -> String {
    "`".repeat((longest_backtick_run(text) + 1).max(3))
}

/// `text` as a Markdown inline code span that renders it verbatim (CommonMark rules: the
/// delimiter is longer than any backtick run inside, padded with a space when the content
/// starts/ends with a backtick or is space-wrapped, since one such space is stripped).
fn inline_code(text: &str) -> String {
    let delim = "`".repeat(longest_backtick_run(text) + 1);
    let space_wrapped =
        text.len() >= 2 && text.starts_with(' ') && text.ends_with(' ') && !text.trim().is_empty();
    let pad = if text.starts_with('`') || text.ends_with('`') || space_wrapped { " " } else { "" };
    format!("{delim}{pad}{text}{pad}{delim}")
}

/// One finished run as a readable Markdown section: a status line, metadata, the output
/// (whole when small, otherwise an excerpt plus the path of the full log on disk).
fn format_run_section(state: &AppState, run: &CheckRun, distill_failures: bool) -> String {
    let passed = run.status == CheckStatus::Passed;
    let mut status = run.status.as_str().to_string();
    if let Some(code) = run.exit_code.filter(|_| run.status == CheckStatus::Failed) {
        status = format!("failed (exit {code})");
    }
    let mut meta: Vec<String> = Vec::new();
    if let Some(ms) = run.duration_ms {
        meta.push(human_duration(ms));
    }
    if passed {
        if let Some(code) = run.exit_code {
            meta.push(format!("exit {code}"));
        }
    }
    meta.push(format!("id `{}`", run.id));
    if let Some(sha) = run.tree_sha.as_deref() {
        meta.push(format!("tree `{}`", &sha[..sha.len().min(10)]));
    }
    let mut out = format!("### `{}` — {status}\n", run.name);
    out.push_str(&format!("- {}\n", meta.join(" · ")));
    if run.cmd.contains('\n') {
        let cmd = run.cmd.trim_end_matches('\n');
        let fence = fence_for(cmd);
        out.push_str(&format!("- cmd:\n\n{fence}sh\n{cmd}\n{fence}\n\n"));
    } else {
        out.push_str(&format!("- cmd: {}\n", inline_code(&run.cmd)));
    }
    if let Some(err) = run.error.as_deref() {
        out.push_str(&format!("- error: {err}\n"));
    }
    let full_log = full_log_path(state, run);
    let output = run.output.trim_end_matches('\n');
    if output.is_empty() {
        out.push_str("- output: (none)\n");
        return out;
    }
    let inline_whole = full_log.is_none()
        && (output.len() as u64) <= RUN_LOG_INLINE_MAX_BYTES
        && !run.output_truncated;
    let (label, body) = if inline_whole {
        ("Output", output.to_string())
    } else {
        match &full_log {
            Some(path) => {
                let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                out.push_str(&format!(
                    "- full log ({}): `{}` — read it with your file tools (e.g. search/grep or read a line range) instead of asking for it again\n",
                    human_bytes(size),
                    path.display()
                ));
            }
            // Pruned, I/O-failed, or never written: still keep the message within budget.
            None => out.push_str("- full log: unavailable (output excerpted)\n"),
        }
        if passed {
            ("Output (tail)", args0_core::checks::tail_text(output, FOLLOWUP_TAIL_PASSED_BYTES))
        } else if distill_failures {
            (
                "Output (distilled: error lines + tail)",
                args0_core::checks::distill_check_output(output, FOLLOWUP_TAIL_FAILED_BYTES),
            )
        } else {
            ("Output (tail)", args0_core::checks::tail_text(output, FOLLOWUP_TAIL_FAILED_BYTES))
        }
    };
    let body = body.trim_end_matches('\n');
    let fence = fence_for(body);
    out.push_str(&format!("\n{label}:\n{fence}text\n{body}\n{fence}\n"));
    out
}

/// Formats finished runs as a readable follow-up message body (Markdown).
pub fn format_check_followup(state: &AppState, results: &[CheckRun], distill_failures: bool) -> String {
    let jobs = results.iter().all(|r| args0_core::checks::is_job_run_name(&r.name));
    let header = if jobs { JOB_FOLLOWUP_HEADER } else { CHECK_FOLLOWUP_HEADER };
    let noun = match (jobs, results.len()) {
        (true, 1) => "job",
        (true, _) => "jobs",
        (false, 1) => "check",
        (false, _) => "checks",
    };
    let mut counts: Vec<(CheckStatus, usize)> = Vec::new();
    for r in results {
        match counts.iter_mut().find(|(s, _)| *s == r.status) {
            Some((_, n)) => *n += 1,
            None => counts.push((r.status, 1)),
        }
    }
    let breakdown = counts
        .iter()
        .map(|(s, n)| format!("{n} {}", s.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    let all_passed = results.iter().all(|r| r.status == CheckStatus::Passed);
    let verdict = if all_passed { "all passed" } else { "NOT all passed" };
    let mut out = format!(
        "{header}\n{} {noun} finished — {verdict} ({breakdown}).\n",
        results.len()
    );
    for run in results {
        out.push('\n');
        out.push_str(&format_run_section(state, run, distill_failures));
    }
    out
}

/// Watches `run_ids` (which keep running after the MCP call returned) and, once all are
/// terminal, queues their results as a new message to the originating role and binding.
/// Nothing is delivered if the originating turn was cancelled, the worktree is gone, or the
/// role already received every result from a later waiting `check_run`. Registration is
/// synchronous so a `mark_results_delivered` issued right after this call is never missed.
pub fn watch_for_followup(state: &AppState, target: FollowupTarget, run_ids: Vec<String>) {
    if run_ids.is_empty() {
        return;
    }
    let watch_id = state.checks.next_followup_id.fetch_add(1, Ordering::Relaxed);
    let scratch = scratch_generation_of(state, &target.worktree_path);
    let conversation_incarnation = target.conversation_incarnation.clone().or_else(|| {
        state
            .store
            .get_conversation(&target.conversation_id)
            .ok()
            .flatten()
            .map(|c| c.incarnation)
    });
    state.checks.followups.lock().unwrap().insert(
        watch_id,
        FollowupWatch {
            conversation_id: target.conversation_id.clone(),
            role: target.role.clone(),
            worktree_slug: target
                .worktree_path
                .file_name()
                .and_then(|s| s.to_str())
                .map(ToString::to_string),
            pending: run_ids.iter().cloned().collect(),
        },
    );
    let st = state.clone();
    tokio::spawn(async move {
        let mut cancel_rx = target.cancel_rx.clone();
        let all_done = async {
            let mut results = Vec::with_capacity(run_ids.len());
            for id in &run_ids {
                if let Some(run) = await_run(&st, id).await {
                    results.push(run);
                }
            }
            results
        };
        let results = tokio::select! {
            results = all_done => Some(results),
            _ = wait_for_cancel(&mut cancel_rx) => None,
        };
        let watch = st.checks.followups.lock().unwrap().remove(&watch_id);
        // Persisted restart targets exist only for jobs; this is a no-op for checks.
        let _ = st.store.delete_job_followups(&run_ids);
        let Some(results) = results else { return };
        let undelivered = watch.is_some_and(|w| !w.pending.is_empty());
        if !undelivered
            || *cancel_rx.borrow()
            || results.is_empty()
            || !worktree_checkout_exists(&target.worktree_path)
        {
            return;
        }
        deliver_followup(
            &st,
            CheckFollowup {
                content: format_check_followup(&st, &results, target.distill_failures),
                conversation_id: target.conversation_id,
                conversation_incarnation,
                role: target.role,
                binding_id: target.binding_id,
                scratch,
            },
        );
    });
}

/// Hub startup: reports jobs that were still running when the previous process died.
/// Must run after `fail_interrupted_check_runs`, so each run row already reads `error`.
pub fn deliver_lost_job_followups(state: &AppState) {
    let rows = match state.store.take_job_followups() {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(error = %err, "failed loading interrupted job follow-ups");
            return;
        }
    };
    let distill = state.config_snapshot().optimizer.session.distill_check_failures;
    for row in rows {
        if row.conversation_incarnation.is_empty()
            || !state
                .store
                .conversation_matches_incarnation(
                    &row.conversation_id,
                    &row.conversation_incarnation,
                )
                .unwrap_or(false)
        {
            tracing::info!(
                run_id = %row.run_id,
                conversation_id = %row.conversation_id,
                "dropping interrupted job follow-up for deleted or recreated conversation"
            );
            continue;
        }
        let scratch = row.scratch_slug.zip(row.scratch_generation);
        let Ok(Some(run)) = state.store.get_check_run(&row.run_id) else {
            // No run row: the job was still waiting for approval when args0 stopped.
            deliver_followup(
                state,
                CheckFollowup {
                    conversation_id: row.conversation_id,
                    conversation_incarnation: Some(row.conversation_incarnation),
                    role: row.role,
                    binding_id: row.binding_id,
                    scratch,
                    content: format!(
                        "{JOB_FOLLOWUP_HEADER}\nJob `{}` was never started: its approval request was lost when the args0 server restarted. Call `job_run` again if still needed.\n",
                        row.run_id
                    ),
                },
            );
            continue;
        };
        let mut content = format_check_followup(state, std::slice::from_ref(&run), distill);
        content.push_str(
            "\nNote: this job was lost because the args0 server restarted while it ran; re-run it if still needed.\n",
        );
        deliver_followup(
            state,
            CheckFollowup {
                conversation_id: row.conversation_id,
                conversation_incarnation: Some(row.conversation_incarnation),
                role: row.role,
                binding_id: row.binding_id,
                scratch,
                content,
            },
        );
    }
}

pub(crate) fn deliver_followup(state: &AppState, followup: CheckFollowup) {
    // Hold the generation lock across the staleness check and `admit` so a concurrent
    // Fresh rotation either sees the queued message (and drops it) or voids it here.
    let mut gens = state.checks.scratch_generations.lock().unwrap();
    if let Some(ref inc) = followup.conversation_incarnation {
        if !state
            .store
            .conversation_matches_incarnation(&followup.conversation_id, inc)
            .unwrap_or(false)
        {
            tracing::info!(
                conversation_id = %followup.conversation_id,
                "dropping follow-up for deleted or recreated conversation"
            );
            return;
        }
    }
    if let Some((slug, gen)) = &followup.scratch {
        if current_scratch_generation_locked(&mut gens, &state.store, slug) != *gen {
            tracing::info!(worktree = %slug, "dropping follow-up for a rotated scratch snapshot");
            return;
        }
    }
    #[cfg(test)]
    if let Some(hook) = state.checks.followup_hook.lock().unwrap().as_ref() {
        hook(&followup);
        return;
    }
    let conversation_id = followup.conversation_id.clone();
    let run_now = state.thread_queue.admit(crate::thread_queue::QueuedMessage {
        id: uuid::Uuid::new_v4().to_string(),
        conversation_id: followup.conversation_id,
        content: followup.content,
        explicit_roles: Some(vec![followup.role]),
        mode: Some(args0_core::models::SessionMode::Continue),
        runner_node: None,
        tier: None,
        binding_id: followup.binding_id,
        attachments: Vec::new(),
        queued_at: chrono::Utc::now().timestamp_millis(),
        deliver_mid_turn: true,
        seq: 0,
        scratch: followup.scratch,
        conversation_incarnation: followup.conversation_incarnation,
    });
    drop(gens);
    crate::dispatch::finish_admit(state.clone(), &conversation_id, run_now);
}

/// Keeps a worktree closed to new check runs until dropped. Callers must hold it until the
/// worktree directory has actually been removed (or removal failed), so no request can
/// resolve the still-existing directory and enqueue a run in between.
#[must_use = "hold the guard until the worktree directory has been removed"]
pub struct WorktreeClosingGuard {
    manager: Arc<CheckManager>,
    worktree: String,
}

impl Drop for WorktreeClosingGuard {
    fn drop(&mut self) {
        let mut closing = self.manager.closing.lock().unwrap();
        if let Some(n) = closing.get_mut(&self.worktree) {
            *n -= 1;
            if *n == 0 {
                closing.remove(&self.worktree);
            }
        }
    }
}

/// Cancels a removed worktree's checks, waits for them to stop, and drops its history.
///
/// Ordering guarantees: new runs are refused from the start until the returned guard is
/// dropped (after the caller removes the directory); active run ids are marked discarded
/// (under the same lock `persist` uses) *before* rows are deleted, so a still-finishing
/// executor can never resurrect deleted history; and processes are killed (bounded wait)
/// before this returns.
pub async fn forget_worktree(state: &AppState, worktree: &str) -> WorktreeClosingGuard {
    let worktree = worktree.trim().to_string();
    *state
        .checks
        .closing
        .lock()
        .unwrap()
        .entry(worktree.clone())
        .or_insert(0) += 1;
    let guard = WorktreeClosingGuard {
        manager: Arc::clone(&state.checks),
        worktree: worktree.clone(),
    };
    let ids: Vec<String> = {
        let active = state.checks.active.lock().unwrap();
        active
            .values()
            .filter(|a| a.run.worktree == worktree)
            .map(|a| a.run.id.clone())
            .collect()
    };
    {
        let mut discarded = state.checks.discarded.lock().unwrap();
        discarded.extend(ids.iter().cloned());
        if let Err(err) = state.store.delete_check_runs_for_worktree(&worktree) {
            tracing::warn!(error = %err, worktree = %worktree, "failed deleting check runs");
        }
    }
    {
        let mut followups = state.checks.followups.lock().unwrap();
        for watch in followups.values_mut() {
            if watch.worktree_slug.as_deref() == Some(worktree.as_str()) {
                watch.pending.clear();
            } else {
                for id in &ids {
                    watch.pending.remove(id);
                }
            }
        }
    }
    for id in &ids {
        state.checks.cancel(id);
    }
    let drained = tokio::time::timeout(FORGET_DRAIN_TIMEOUT, async {
        for id in &ids {
            state.checks.wait_for(id).await;
        }
    })
    .await;
    if drained.is_err() {
        tracing::warn!(worktree = %worktree, "timed out waiting for cancelled checks to stop");
    }
    let _ = std::fs::remove_dir_all(run_log_dir(state, &worktree));
    guard
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_lines_are_bounded_at_ingestion_and_flush() {
        let mut p = PendingLines::default();
        for i in 0..(MAX_PENDING_LINES + 50) {
            p.push(format!("l{i}"));
        }
        assert_eq!(p.lines.len(), MAX_PENDING_LINES);
        let out = p.take(10);
        assert_eq!(out.len(), 11);
        assert!(out[0].contains(&format!("{} lines not streamed", MAX_PENDING_LINES + 40)));
        assert_eq!(out.last().unwrap(), &format!("l{}", MAX_PENDING_LINES + 49));
        assert!(p.take(10).is_empty());
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("args0-runlog-{}", Uuid::new_v4().simple()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_state(root: &Path) -> AppState {
        use args0_acp::worktree::WorktreeManager;
        use args0_core::config::ProjectConfig;
        use args0_store::blobs::BlobStore;
        use args0_store::db::Store;
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let cfg = ProjectConfig::default_for_project(&repo);
        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        AppState::new(repo, cfg, store, blobs, worktrees)
    }

    fn finished_run(worktree: &str, id: &str, status: CheckStatus, output: String) -> CheckRun {
        CheckRun {
            id: id.into(),
            worktree: worktree.into(),
            name: "job:demo".into(),
            cmd: "echo hi".into(),
            required: false,
            tree_sha: None,
            status,
            exit_code: Some(if status == CheckStatus::Passed { 0 } else { 1 }),
            created_at: 0,
            started_at: Some(0),
            finished_at: Some(10),
            duration_ms: Some(10),
            output,
            output_truncated: false,
            triggered_by: "user".into(),
            spec_fingerprint: None,
            error: None,
            source_run_id: None,
        }
    }

    #[tokio::test]
    async fn disk_log_keeps_long_lines_that_the_bounded_log_clips() {
        let tmp = TempDir::new();
        let final_path = tmp.0.join("run.log");
        let writer = RunLogWriter::start(final_path.clone());
        let long = "x".repeat(20 * 1024);
        let input = format!("short\n{long}\nend\n");
        let log = Arc::new(Mutex::new(BoundedLog::default()));
        let pending = Arc::new(Mutex::new(PendingLines::default()));
        spawn_reader(std::io::Cursor::new(input.clone().into_bytes()), Arc::clone(&log), pending, writer.sender())
            .await
            .unwrap();
        assert_eq!(writer.finish(true).await.as_deref(), Some(final_path.as_path()));
        assert_eq!(std::fs::read_to_string(&final_path).unwrap(), input);
        assert!(!staging_log_path(&final_path).exists());
        let rendered = log.lock().unwrap().render();
        assert!(!rendered.contains(&long), "bounded log must clip the long line");
        assert!(rendered.contains("end"));
    }

    #[tokio::test]
    async fn small_logs_are_discarded_not_published() {
        let tmp = TempDir::new();
        let final_path = tmp.0.join("run.log");
        let writer = RunLogWriter::start(final_path.clone());
        writer.write(b"tiny\n").await;
        assert!(writer.finish(true).await.is_none());
        assert!(!final_path.exists());
        assert!(!staging_log_path(&final_path).exists());
    }

    #[tokio::test]
    async fn pruning_never_touches_active_staging_logs_or_the_just_published_log() {
        let tmp = TempDir::new();
        let dir = &tmp.0;
        let active_final = dir.join("active.log");
        let active = RunLogWriter::start(active_final.clone());
        active.write(&vec![b'a'; 8 * 1024]).await;
        // Wait until the active writer has created its staging file.
        let part = staging_log_path(&active_final);
        for _ in 0..200 {
            if part.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(part.exists());

        let newer = std::time::SystemTime::now() + Duration::from_secs(3600);
        for i in 0..(RUN_LOGS_KEEP_PER_WORKTREE + 5) {
            let p = dir.join(format!("old-{i:02}.log"));
            std::fs::write(&p, "old").unwrap();
            // Make every existing log look newer than the one about to be published.
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(newer).unwrap();
        }

        let done_final = dir.join("done.log");
        let done = RunLogWriter::start(done_final.clone());
        done.write(&vec![b'd'; 8 * 1024]).await;
        assert!(done.finish(true).await.is_some());

        assert!(done_final.is_file(), "just-published log must survive pruning");
        assert!(part.is_file(), "active staging log must not be pruned");
        let logs = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "log"))
            .count();
        assert_eq!(logs, RUN_LOGS_KEEP_PER_WORKTREE);

        assert!(active.finish(true).await.is_some());
        assert_eq!(std::fs::metadata(&active_final).unwrap().len(), 8 * 1024);
        assert!(!part.exists());
    }

    #[tokio::test]
    async fn capped_log_never_exceeds_the_cap_and_ends_with_the_marker() {
        let tmp = TempDir::new();
        let cap: u64 = 6 * 1024;
        let marker = run_log_cap_marker(cap);
        assert!(!marker.is_empty());
        for chunk in [100usize, 1000, 4096, 7000] {
            let final_path = tmp.0.join(format!("cap-{chunk}.log"));
            let writer = RunLogWriter::start_with_cap(final_path.clone(), cap);
            for _ in 0..100 {
                writer.write(&vec![b'z'; chunk]).await;
            }
            assert!(writer.finish(true).await.is_some(), "capped log is kept");
            let body = std::fs::read(&final_path).unwrap();
            assert_eq!(body.len() as u64, cap, "chunk={chunk}");
            assert!(body.ends_with(marker.as_bytes()));
        }
        // A cap too small for the marker still holds.
        let tiny = tmp.0.join("tiny.log");
        let writer = RunLogWriter::start_with_cap(tiny.clone(), 8);
        writer.write(b"0123456789").await;
        writer.finish(true).await;
        assert!(std::fs::read(&tiny).unwrap().len() <= 8);
    }

    #[tokio::test]
    async fn log_io_failures_never_publish_a_log() {
        let tmp = TempDir::new();
        let state = test_state(&tmp.0);
        let run = finished_run("thread-io", "run-io", CheckStatus::Failed, "x".into());
        let final_path = run_log_path(&state, &run.worktree, &run.id);
        // The worktree's log directory is a regular file, so creating the log fails.
        std::fs::create_dir_all(final_path.parent().unwrap().parent().unwrap()).unwrap();
        std::fs::write(final_path.parent().unwrap(), "not a dir").unwrap();
        let writer = RunLogWriter::start(final_path.clone());
        writer.write(&vec![b'e'; 8 * 1024]).await;
        assert!(writer.finish(true).await.is_none());
        assert!(full_log_path(&state, &run).is_none());

        // Write failure mid-run (ENOSPC via /dev/full): the partial log is discarded.
        #[cfg(target_os = "linux")]
        if Path::new("/dev/full").exists() {
            let final_path = tmp.0.join("full.log");
            std::os::unix::fs::symlink("/dev/full", staging_log_path(&final_path)).unwrap();
            let writer = RunLogWriter::start(final_path.clone());
            for _ in 0..20 {
                writer.write(&vec![b'f'; 8 * 1024]).await;
            }
            assert!(writer.finish(true).await.is_none());
            assert!(!final_path.exists());
            assert!(std::fs::symlink_metadata(staging_log_path(&final_path)).is_err());
        }
    }

    #[tokio::test]
    async fn full_log_path_is_only_reported_for_finished_runs() {
        let tmp = TempDir::new();
        let state = test_state(&tmp.0);
        let mut run = finished_run("thread-x", "run-x", CheckStatus::Running, String::new());
        let path = run_log_path(&state, &run.worktree, &run.id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "log").unwrap();
        assert!(full_log_path(&state, &run).is_none());
        run.status = CheckStatus::Passed;
        assert_eq!(full_log_path(&state, &run), Some(path));
    }

    #[test]
    fn inline_code_renders_backticks_verbatim() {
        assert_eq!(inline_code("echo hi"), "`echo hi`");
        assert_eq!(inline_code("echo `date`"), "`` echo `date` ``");
        assert_eq!(inline_code("a ``b`` c"), "```a ``b`` c```");
        assert_eq!(inline_code("`x"), "`` `x ``");
        assert_eq!(inline_code(" x "), "`  x  `");
        assert_eq!(inline_code("  "), "`  `");
    }

    #[tokio::test]
    async fn run_section_keeps_cmd_backticks_and_excerpts_without_a_log_file() {
        let tmp = TempDir::new();
        let state = test_state(&tmp.0);
        let big: String = (0..2_000).map(|i| format!("line {i}\n")).collect();
        let mut run = finished_run("thread-f", "run-f", CheckStatus::Passed, big);
        run.cmd = "echo `git rev-parse HEAD` && ls".into();
        let section = format_run_section(&state, &run, true);
        assert!(section.contains("- cmd: ``echo `git rev-parse HEAD` && ls``\n"), "{section}");
        assert!(section.contains("full log: unavailable (output excerpted)"), "{section}");
        assert!(section.contains("Output (tail)"));
        assert!(!section.contains("line 0\n"));
        assert!(section.contains("line 1999"));
        assert!(section.len() < FOLLOWUP_TAIL_PASSED_BYTES + 1_000, "{}", section.len());

        // Failed runs use the larger (distilled) budget.
        run.status = CheckStatus::Failed;
        let section = format_run_section(&state, &run, true);
        assert!(section.len() < FOLLOWUP_TAIL_FAILED_BYTES + 1_000, "{}", section.len());

        // Truncated output is excerpted even when small.
        let mut small = finished_run("thread-f", "run-g", CheckStatus::Passed, "ok\n".into());
        small.output_truncated = true;
        assert!(format_run_section(&state, &small, true).contains("full log: unavailable"));
        small.output_truncated = false;
        let section = format_run_section(&state, &small, true);
        assert!(section.contains("\nOutput:\n```text\nok\n```\n"), "{section}");

        // Multi-line commands render as a fenced sh block.
        small.cmd = "set -e\necho ```x```".into();
        let section = format_run_section(&state, &small, true);
        assert!(section.contains("- cmd:\n\n````sh\nset -e\necho ```x```\n````\n"), "{section}");
    }

    #[tokio::test]
    async fn checks_never_inherit_workbench_credentials() {
        use args0_acp::worktree::WorktreeManager;
        use args0_core::config::ProjectConfig;
        use args0_store::blobs::BlobStore;
        use args0_store::db::Store;

        struct Cleanup {
            root: PathBuf,
            vars: Vec<String>,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                for name in &self.vars {
                    std::env::remove_var(name);
                }
                let _ = std::fs::remove_dir_all(&self.root);
            }
        }

        let root = std::env::temp_dir().join(format!("args0-chk-{}", Uuid::new_v4().simple()));
        let repo = root.join("repo");
        let data = root.join("data");
        let wt = data.join("worktrees").join("thread-a");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: /dev/null\n").unwrap();

        let cfg = ProjectConfig::default_for_project(&repo);
        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo, cfg, store, blobs, worktrees);

        let suffix = Uuid::new_v4().simple().to_string()[..8].to_ascii_uppercase();
        let by_name = format!("ARGS0_TEST_CHECK_CUSTOM_TOKEN_ENV_{suffix}");
        let by_value = format!("ARGS0_TEST_CHECK_UNRELATED_NAME_{suffix}");
        let _cleanup = Cleanup {
            root,
            vars: vec![by_name.clone(), by_value.clone()],
        };

        std::env::set_var(&by_name, "custom-env-secret");
        std::env::set_var(&by_value, state.api_token());
        state.services.add_credential_env_names([by_name.clone()]);

        let spec = CheckSpec::new(
            "envdump",
            format!("echo \"a=${{{by_name}:-unset}}\"; echo \"b=${{{by_value}:-unset}}\""),
        );
        let enqueued = enqueue_checks(&state, "thread-a", wt, vec![spec], "user").unwrap();
        assert_eq!(enqueued.len(), 1);
        let done = await_run(&state, &enqueued[0].run.id).await.unwrap();
        assert_eq!(done.status, CheckStatus::Passed, "{}", done.output);
        let lines: Vec<&str> = done.output.lines().collect();
        assert!(lines.contains(&"a=unset"), "{lines:?}");
        assert!(lines.contains(&"b=unset"), "{lines:?}");
        assert!(!done.output.contains(state.api_token()));
    }
    #[test]
    fn scratch_rotation_voids_queued_and_in_flight_followups() {
        let tmp = TempDir::new();
        let mut state = test_state(&tmp.0);
        let slug = args0_acp::worktree::scratch_worktree_slug("conv", "Reviewer");
        let wt_path = tmp.0.join("data").join("worktrees").join(&slug);

        // Watcher registration captures the current generation (0).
        let scratch = scratch_generation_of(&state, &wt_path);
        assert_eq!(scratch, Some((slug.clone(), 0)));
        assert_eq!(scratch_generation_of(&state, &tmp.0.join("thread-conv")), None);

        // A follow-up already queued behind a busy thread is dropped by the rotation.
        state.thread_queue.enter("conv");
        let queued = |id: &str, scratch_slug: Option<String>| crate::thread_queue::QueuedMessage {
            id: id.into(),
            conversation_id: "conv".into(),
            content: "[args0 check result]".into(),
            explicit_roles: Some(vec!["Reviewer".into()]),
            mode: Some(args0_core::models::SessionMode::Continue),
            runner_node: None,
            tier: None,
            binding_id: None,
            attachments: Vec::new(),
            queued_at: 0,
            deliver_mid_turn: true,
            seq: 0,
            scratch: scratch_slug.map(|s| (s, 0)),
            conversation_incarnation: None,
        };
        assert!(state.thread_queue.admit(queued("stale", Some(slug.clone()))).is_none());
        assert!(state.thread_queue.admit(queued("user", None)).is_none());
        state.store.create_conversation(Some("conv"), "Conv").unwrap();
        state.thread_queue.admit(queued("now", Some(slug.clone())));
        let now = state.thread_queue.remove("now").unwrap();
        rotate_scratch_generation(&state, "conv", &slug).unwrap();
        crate::dispatch::dispatch_queued_now(state.clone(), now);
        assert!(state.store.list_messages(Some("conv"), 10).unwrap().is_empty());
        let ids: Vec<String> = state.thread_queue.list("conv").1.into_iter().map(|m| m.id).collect();
        assert_eq!(ids, vec!["user".to_string()]);

        // A fresh manager must load the persisted generation before admitting a follow-up.
        // An in-flight result from the previous generation is still voided.
        state.checks = Arc::new(CheckManager::new());
        let delivered: Arc<Mutex<Vec<CheckFollowup>>> = Arc::default();
        {
            let sink = Arc::clone(&delivered);
            *state.checks.followup_hook.lock().unwrap() =
                Some(Box::new(move |f: &CheckFollowup| sink.lock().unwrap().push(f.clone())));
        }
        let followup = |scratch: Option<(String, u64)>| CheckFollowup {
            conversation_id: "conv".into(),
            conversation_incarnation: None,
            role: "Reviewer".into(),
            binding_id: None,
            content: "[args0 check result]".into(),
            scratch,
        };
        deliver_followup(&state, followup(scratch));
        assert!(delivered.lock().unwrap().is_empty());
        deliver_followup(&state, followup(scratch_generation_of(&state, &wt_path)));
        assert_eq!(delivered.lock().unwrap().len(), 1);
    }

    #[test]
    fn scratch_generation_never_repeats_after_transient_db_write_failure() {
        let tmp = TempDir::new();
        let state = test_state(&tmp.0);
        let slug = args0_acp::worktree::scratch_worktree_slug("conv-fail", "Reviewer");

        assert_eq!(rotate_scratch_generation(&state, "conv-fail", &slug).unwrap(), 1);
        assert_eq!(current_scratch_generation(&state, &slug), 1);

        // Simulate the state immediately after a failed durable write: SQLite is still at 1,
        // while the in-memory high-water mark advanced to 2.
        state.checks.scratch_generations.lock().unwrap().insert(slug.clone(), 2);
        assert_eq!(state.store.get_scratch_generation(&slug).unwrap(), 1);
        assert_eq!(current_scratch_generation(&state, &slug), 2);

        // Next successful durable rotation must jump strictly past the in-memory watermark (2 -> 3)
        // instead of repeating 2.
        let recovered = rotate_scratch_generation(&state, "conv-fail", &slug).unwrap();
        assert_eq!(recovered, 3);
        assert_eq!(state.store.get_scratch_generation(&slug).unwrap(), 3);
    }

    #[tokio::test]
    async fn review_906_writer_self_wait_cycles_and_bounded_wave_holds() {
        use crate::mcp::{execute_hub_tool, McpTurnContext};
        use crate::state::WorktreeLeaseKind;
        use args0_acp::worktree::WorktreeManager;
        use args0_core::config::ProjectConfig;
        use args0_core::interaction::DelegationProvenance;
        use args0_core::models::GitPolicy;
        use args0_store::blobs::BlobStore;
        use args0_store::db::Store;

        let root = std::env::temp_dir().join(format!("args0-chk906-{}", Uuid::new_v4().simple()));
        let repo = root.join("repo");
        let data = root.join("data");
        let wt = data.join("worktrees").join("thread-main");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: /dev/null\n").unwrap();

        let mut cfg = ProjectConfig::default_for_profile(
            &repo,
            args0_core::models::WorkspaceProfile::Dev,
        );
        // Set `check_detach_after_secs = 0` so any remaining self-wait cycle would hang forever!
        cfg.optimizer.session.check_detach_after_secs = 0;
        cfg.checks = vec![
            CheckSpec::new("ui-fast", "echo ui-fast"),
            CheckSpec::new("writer-fast", "echo writer-fast"),
            CheckSpec::new("slow-first", "sleep 0.35 && echo slow-first"),
            CheckSpec::new("second-open", "echo second-open"),
        ];
        let coder_role = cfg
            .roles
            .iter()
            .find(|r| r.name == "Coder")
            .cloned()
            .unwrap();
        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo, cfg, store, blobs, worktrees);

        // --- (1a) Head-of-line UI check cycle ---
        let mut writer_a = state
            .worktree_locks
            .acquire_lease(
                "thread-main",
                "run-writer-a",
                None,
                "Coder",
                false,
                0,
                WorktreeLeaseKind::ScopedWrite {
                    globs: vec!["src/a/**".to_string()],
                },
                None,
                None,
                |_| {},
            )
            .await
            .unwrap();

        // UI queues `ui-fast` while writer A is active -> `ui-fast` requires quiescence and blocks queue head.
        let ui_enq = enqueue_checks(
            &state,
            "thread-main",
            wt.clone(),
            vec![CheckSpec::new("ui-fast", "echo ui-fast")],
            "user",
        )
        .unwrap();
        assert_eq!(ui_enq.len(), 1);
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Writer A (with NO sibling writers!) calls `check_run` for `writer-fast` behind `ui-fast`.
        let (_c_tx, c_rx) = watch::channel(false);
        let turn_a = McpTurnContext {
            run_id: "run-writer-a".into(),
            invocation_id: 1,
            worktree_slug: "thread-main".into(),
            worktree_path: wt.clone(),
            target_node: "local".into(),
            provenance: DelegationProvenance::default(),
            cancel_rx: c_rx.clone(),
            git_policy: GitPolicy::ReviewGated,
            binding_id: None,
            conversation_incarnation: None,
        };
        let hol_res = tokio::time::timeout(
            Duration::from_secs(2),
            execute_hub_tool(
                &state,
                &coder_role,
                "main",
                false,
                false,
                &turn_a,
                "check_run",
                json!({ "names": ["writer-fast"] }),
            ),
        )
        .await
        .expect("head-of-line check_run must detach instead of deadlocking")
        .unwrap();
        assert_eq!(hol_res.get("detached").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            hol_res.get("reason").and_then(|v| v.as_str()),
            Some("writer_quiescence")
        );

        writer_a.mark_finalized();
        drop(writer_a);
        let ui_done = await_run(&state, &ui_enq[0].run.id).await.unwrap();
        assert_eq!(ui_done.status, CheckStatus::Passed);
        let wf_id = hol_res["runs"][0]["run_id"].as_str().unwrap().to_string();
        let wf_done = await_run(&state, &wf_id).await.unwrap();
        assert_eq!(wf_done.status, CheckStatus::Passed);

        // --- (1b) Late quiescence upgrade while writer A is already awaiting synchronously ---
        let mut writer_a2 = state
            .worktree_locks
            .acquire_lease(
                "thread-main",
                "run-writer-a2",
                None,
                "Coder",
                false,
                0,
                WorktreeLeaseKind::ScopedWrite {
                    globs: vec!["src/a/**".to_string()],
                },
                None,
                None,
                |_| {},
            )
            .await
            .unwrap();
        let turn_a2 = McpTurnContext {
            run_id: "run-writer-a2".into(),
            ..turn_a.clone()
        };
        let st_call = state.clone();
        let role_call = coder_role.clone();
        let wait_fut = tokio::spawn(async move {
            execute_hub_tool(
                &st_call,
                &role_call,
                "main",
                false,
                false,
                &turn_a2,
                "check_run",
                json!({ "names": ["slow-first", "second-open"] }),
            )
            .await
        });
        // Give `slow-first` 60ms to start running while `second-open` remains `QueuedOpen`.
        tokio::time::sleep(Duration::from_millis(60)).await;

        let mut writer_b = state
            .worktree_locks
            .acquire_lease(
                "thread-main",
                "run-writer-b",
                None,
                "Coder",
                false,
                0,
                WorktreeLeaseKind::ScopedWrite {
                    globs: vec!["src/b/**".to_string()],
                },
                None,
                None,
                |_| {},
            )
            .await
            .unwrap();
        // Writer B joins `second-open`, upgrading it to `requires_writer_quiescence = true`!
        let b_enq = enqueue_checks_with_source(
            &state,
            "thread-main",
            wt.clone(),
            vec![CheckSpec::new("second-open", "echo second-open")],
            "@Coder",
            Some("run-writer-b".into()),
        )
        .unwrap();
        assert!(!b_enq[0].created, "writer B should coalesce onto QueuedOpen second-open");
        assert!(b_enq[0].force_detach);

        // Writer A2 MUST wake immediately and detach rather than hanging on `second-open`!
        let late_res = tokio::time::timeout(Duration::from_secs(2), wait_fut)
            .await
            .expect("late-upgraded writer wait must detach instead of deadlocking")
            .unwrap()
            .unwrap();
        assert_eq!(late_res.get("detached").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            late_res.get("reason").and_then(|v| v.as_str()),
            Some("writer_quiescence")
        );

        // --- (Minor #7) Bounded wave holds waiting FIFO writer across snapshotted wave, then yields before late check ---
        let b_extra = enqueue_checks_with_source(
            &state,
            "thread-main",
            wt.clone(),
            vec![CheckSpec::new("wave-second", "sleep 0.15 && echo wave-second")],
            "user",
            None,
        )
        .unwrap();

        let wave_second_id = b_extra[0].run.id.clone();
        let late_id_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let late_id_for_writer = Arc::clone(&late_id_slot);
        let st_writer = state.clone();
        let ws_id_for_writer = wave_second_id.clone();
        let fifo_writer_task = tokio::spawn(async move {
            let mut g = st_writer
                .worktree_locks
                .acquire_lease(
                    "thread-main",
                    "fifo-writer-after-wave",
                    None,
                    "Coder",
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
            // At the exact instant FIFO writer enters:
            // 1. `wave-second` (part of snapshotted wave budget) MUST already be terminal (`Passed`);
            // 2. `post-wave-late` (enqueued after wave start) MUST still be `Queued` waiting for us!
            let ws_cur = get_run(&st_writer, &ws_id_for_writer).expect("wave-second exists");
            assert_eq!(
                ws_cur.status,
                CheckStatus::Passed,
                "FIFO writer must not enter before snapshotted wave-second finishes"
            );
            if let Some(late_id) = late_id_for_writer.lock().unwrap().clone() {
                let late_cur = get_run(&st_writer, &late_id).expect("post-wave-late exists");
                assert_eq!(
                    late_cur.status,
                    CheckStatus::Queued,
                    "FIFO writer must enter before post-wave check runs"
                );
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
            g.mark_finalized();
        });
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Let `slow-first` finish while writers A2 & B are still active so `second-open` pops and
        // parks at the head of the queue waiting for writer quiescence, then release A2 & B!
        let slow_first_id = late_res["runs"][0]["run_id"].as_str().unwrap().to_string();
        let _ = await_run(&state, &slow_first_id).await.unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;

        // Release active writers A2 and B so the snapshotted wave (`second-open` + `wave-second`) starts!
        writer_a2.mark_finalized();
        drop(writer_a2);
        writer_b.mark_finalized();
        drop(writer_b);

        // Wait for `second-open` to finish so `wave-second` is actively executing inside the wave,
        // then enqueue `post-wave-late` AFTER the wave budget was snapshotted.
        let _ = await_run(&state, &b_enq[0].run.id).await.unwrap();
        let late_enq = enqueue_checks(
            &state,
            "thread-main",
            wt.clone(),
            vec![CheckSpec::new("post-wave-late", "echo post-wave-late")],
            "user",
        )
        .unwrap();
        *late_id_slot.lock().unwrap() = Some(late_enq[0].run.id.clone());

        let _ = await_run(&state, &wave_second_id).await.unwrap();
        fifo_writer_task.await.unwrap();
        let late_done = await_run(&state, &late_enq[0].run.id).await.unwrap();
        assert_eq!(late_done.status, CheckStatus::Passed);

        let _ = std::fs::remove_dir_all(&root);
    }
}
