//! Project-local repository analysis and the file policy shared by dispatch overlays.

use anyhow::{bail, Context, Result};
use args0_acp::files::{is_noisy_generated_path, resolve_safe_path};
use args0_core::config::{project_id, EntryPointsConfig, ProjectConfig};
use args0_core::entry_points::{
    extract_prompt_query, extract_relations, policy_fingerprint, profile_repo_usage,
    BacktestSummary, IndexedCommit, IndexedFile, InstructionFileInventory, RelationIndex,
    RelationKind, RepoAnalysisSnapshot, RepoUsageProfile, SignalWeights, ThreadHistoryExample,
    RELATION_EXTRACTOR_VERSION, REPO_ANALYSIS_SCHEMA_VERSION,
};
use args0_core::models::MessageKind;
use args0_core::policy::{classify_path, PathPolicyStatus};
use args0_store::db::{EntryPointAccuracy, Store};
use crate::state::AppState;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify};

const SNAPSHOT_FILE: &str = "repo-analysis.json";
const NON_GIT: &str = "non-git";
const MAX_HISTORY_RESULTS: usize = 150;
const MAX_HISTORY_EXAMPLES: usize = 32;

#[derive(Deserialize, Serialize)]
struct StoredAnalysis {
    project_id: String,
    settings_hash: String,
    #[serde(flatten)]
    snapshot: RepoAnalysisSnapshot,
}

#[derive(Default)]
struct AnalysisState {
    snapshot: Option<Arc<RepoAnalysisSnapshot>>,
    settings_hash: String,
    last_checked_at: Option<i64>,
    next_run_at: Option<i64>,
    last_error: Option<String>,
}

pub struct RepoAnalysisManager {
    root: PathBuf,
    data_dir: PathBuf,
    project_id: String,
    state: RwLock<AnalysisState>,
    flight: Arc<Mutex<()>>,
    notify: Notify,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refresh {
    Disabled,
    Unchanged,
    StoreOnly,
    Rebuilt,
}

#[derive(Debug)]
pub(crate) struct RepoAnalysisBusy;

impl std::fmt::Display for RepoAnalysisBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("repo analysis already running")
    }
}

impl std::error::Error for RepoAnalysisBusy {}

#[derive(Serialize)]
pub(crate) struct RepoAnalysisStatusView {
    enabled: bool,
    interval_mins: u64,
    running: bool,
    last_run_at: Option<i64>,
    last_checked_at: Option<i64>,
    next_run_at: Option<i64>,
    last_error: Option<String>,
    snapshot: Option<RepoAnalysisSummary>,
    usage_profile: Option<RepoUsageProfile>,
    calibrated_weights: Option<SignalWeights>,
    backtest_summary: Option<BacktestSummary>,
    entry_points: EntryPointAccuracy,
    avg_pre_edit_calls_baseline: Option<f32>,
}

impl RepoAnalysisStatusView {
    pub(crate) fn broadcast_update(&self, state: &AppState) {
        #[derive(Serialize)]
        struct Update<'a> {
            #[serde(rename = "type")]
            event_type: &'static str,
            status: &'a RepoAnalysisStatusView,
        }

        let update = Update {
            event_type: "repo_analysis_updated",
            status: self,
        };
        match serde_json::to_string(&update) {
            Ok(payload) => {
                let _ = state.tx.send(payload);
            }
            Err(err) => tracing::warn!(error = %err, "Could not serialize repo analysis update"),
        }
    }
}

#[derive(Serialize)]
struct RepoAnalysisSummary {
    head_sha: String,
    generated_at: i64,
    indexed_files: usize,
    indexed_symbols: usize,
    git_commits: usize,
    threads_mined: usize,
    build_ms: u64,
    repo_orientation: String,
    instruction_files: InstructionFileInventory,
}

impl From<&RepoAnalysisSnapshot> for RepoAnalysisSummary {
    fn from(snapshot: &RepoAnalysisSnapshot) -> Self {
        Self {
            head_sha: snapshot.head_sha.clone(),
            generated_at: snapshot.generated_at,
            indexed_files: snapshot.indexed_files.len(),
            indexed_symbols: snapshot.indexed_files.iter().map(|file| file.symbols.len()).sum(),
            git_commits: snapshot.git_commits.len(),
            threads_mined: snapshot.thread_history.len(),
            build_ms: snapshot.build_ms,
            repo_orientation: snapshot.repo_orientation.clone(),
            instruction_files: snapshot.instruction_files.clone(),
        }
    }
}

impl RepoAnalysisManager {
    pub fn new(root: &Path, data_dir: &Path, config: &ProjectConfig) -> Self {
        let project_id = project_id(root);
        let (ignore_hash, settings_hash) = config_hashes(config);
        let manager = Self {
            root: root.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            project_id,
            state: RwLock::new(AnalysisState {
                settings_hash,
                ..AnalysisState::default()
            }),
            flight: Arc::new(Mutex::new(())),
            notify: Notify::new(),
        };
        match File::open(data_dir.join(SNAPSHOT_FILE)) {
            Ok(file) => match serde_json::from_reader::<_, StoredAnalysis>(BufReader::new(file)) {
                Ok(stored)
                    if stored.snapshot.schema_version == REPO_ANALYSIS_SCHEMA_VERSION
                        && stored.project_id == manager.project_id
                        && stored.snapshot.ignore_paths_hash == ignore_hash =>
                {
                    let mut state = manager.state.write().unwrap();
                    state.settings_hash = stored.settings_hash;
                    state.snapshot = Some(Arc::new(stored.snapshot));
                }
                Ok(_) => {}
                Err(err) => tracing::warn!(error = %err, "Failed loading repo analysis"),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => tracing::warn!(error = %err, "Failed opening repo analysis"),
        }
        manager
    }

    pub fn snapshot(&self, config: &ProjectConfig) -> Option<Arc<RepoAnalysisSnapshot>> {
        if !config.optimizer.entry_points.enabled {
            return None;
        }
        self.saved_snapshot(config)
    }

    pub(crate) fn has_snapshot(&self) -> bool {
        self.state.read().unwrap().snapshot.is_some()
    }

    pub(crate) fn saved_snapshot(&self, config: &ProjectConfig) -> Option<Arc<RepoAnalysisSnapshot>> {
        let (ignore_hash, settings_hash) = config_hashes(config);
        let state = self.state.read().unwrap();
        state
            .snapshot
            .as_ref()
            .filter(|snapshot| {
                snapshot.ignore_paths_hash == ignore_hash && state.settings_hash == settings_hash
            })
            .cloned()
    }

    pub(crate) fn status(
        &self,
        config: &ProjectConfig,
        store: &Store,
    ) -> Result<RepoAnalysisStatusView> {
        let entry_points = store.query_entry_point_accuracy()?;
        let running = self.flight.try_lock().is_err();
        let snapshot = self.saved_snapshot(config);
        let state = self.state.read().unwrap();
        let cfg = &config.optimizer.entry_points;
        let usage_profile = snapshot.as_ref().map(|value| value.usage_profile.clone());
        Ok(RepoAnalysisStatusView {
            enabled: cfg.enabled,
            interval_mins: cfg.analyze_interval_mins,
            running,
            last_run_at: snapshot.as_ref().map(|value| value.generated_at),
            last_checked_at: state.last_checked_at,
            next_run_at: cfg.enabled.then_some(state.next_run_at).flatten(),
            last_error: state.last_error.clone(),
            snapshot: snapshot.as_deref().map(RepoAnalysisSummary::from),
            avg_pre_edit_calls_baseline: usage_profile
                .as_ref()
                .and_then(|profile| profile.avg_pre_edit_calls_cold_without_hints),
            usage_profile,
            calibrated_weights: snapshot.as_ref().map(|value| value.calibrated_weights.clone()),
            backtest_summary: snapshot.as_ref().map(|value| value.backtest_summary.clone()),
            entry_points,
        })
    }

    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    pub fn wake(&self) {
        self.notify.notify_one();
    }

    pub fn spawn_scheduler(self: &Arc<Self>, state: AppState) -> tokio::task::JoinHandle<()> {
        let manager = Arc::clone(self);
        let stagger = manager
            .project_id
            .bytes()
            .fold(0_u64, |sum, byte| sum + u64::from(byte))
            % 10;
        manager.schedule_in(5 + stagger);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5 + stagger)).await;
            loop {
                manager.schedule_in(0);
                let cfg = state.config_snapshot();
                let interval = interval_secs(&cfg);
                let result = manager.refresh(cfg, state.store.clone(), false).await;
                manager.schedule_in(interval);
                match result {
                    Ok(Refresh::Disabled) => {}
                    Err(ref err) if err.is::<RepoAnalysisBusy>() => {}
                    result => {
                        if let Err(err) = result {
                            tracing::warn!(project = %manager.project_id, error = %err, "Repo analysis refresh failed");
                        }
                        match manager.status(&state.config_snapshot(), &state.store) {
                            Ok(status) => status.broadcast_update(&state),
                            Err(err) => tracing::warn!(error = %err, "Repo analysis status unavailable"),
                        }
                    }
                }
                let timer = async {
                    if interval == 0 {
                        std::future::pending::<()>().await;
                    } else {
                        tokio::time::sleep(Duration::from_secs(interval)).await;
                    }
                };
                tokio::select! {
                    _ = timer => {}
                    _ = manager.notify.notified() => {
                        manager.schedule_in(3);
                        let debounce = tokio::time::sleep(Duration::from_secs(3));
                        tokio::pin!(debounce);
                        loop {
                            tokio::select! {
                                biased;
                                _ = &mut debounce => break,
                                _ = manager.notify.notified() => {}
                            }
                        }
                    }
                }
            }
        })
    }

    fn schedule_in(&self, seconds: u64) {
        self.state.write().unwrap().next_run_at = (seconds > 0).then(|| {
            chrono::Utc::now()
                .timestamp()
                .saturating_add(i64::try_from(seconds).unwrap_or(i64::MAX))
        });
    }

    /// Waits for a blocking refresh to finish after the scheduler has been aborted.
    pub async fn drain(&self) {
        let _flight = self.flight.lock().await;
    }

    pub(crate) async fn refresh(
        self: &Arc<Self>,
        cfg: ProjectConfig,
        store: Store,
        force: bool,
    ) -> Result<Refresh> {
        let flight = Arc::clone(&self.flight)
            .try_lock_owned()
            .map_err(|_| RepoAnalysisBusy)?;
        let manager = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _flight = flight;
            let result = manager.refresh_blocking(&cfg, &store, force);
            let now = chrono::Utc::now().timestamp();
            let mut state = manager.state.write().unwrap();
            state.last_checked_at = Some(now);
            state.last_error = result.as_ref().err().map(|err| format!("{err:#}"));
            result
        })
        .await?
    }

    fn refresh_blocking(
        &self,
        config: &ProjectConfig,
        store: &Store,
        force: bool,
    ) -> Result<Refresh> {
        let cfg = &config.optimizer.entry_points;
        if !cfg.enabled && !force {
            return Ok(Refresh::Disabled);
        }
        if cfg.enabled && cfg.offload_discovery {
            if let Err(err) = store.refresh_offload_patterns(&self.project_id) {
                tracing::warn!(project = %self.project_id, error = %err, "Offload discovery refresh failed");
            }
        }
        let started = Instant::now();
        let (head_sha, repo_branch) = repo_revision(&self.root)?;
        let max_msg_id = store.max_message_id()?;
        let (ignore_paths_hash, settings_hash) = config_hashes(config);
        let rel_fingerprint = policy_fingerprint(&ignore_paths_hash, cfg);
        let previous = {
            let state = self.state.read().unwrap();
            state
                .snapshot
                .as_ref()
                .filter(|snapshot| {
                    !force
                        && snapshot.head_sha == head_sha
                        && snapshot.repo_branch == repo_branch
                        && snapshot.ignore_paths_hash == ignore_paths_hash
                        && state.settings_hash == settings_hash
                        && snapshot.relations.as_ref().is_some_and(|rel| {
                            rel.extractor_version == RELATION_EXTRACTOR_VERSION
                                && rel.policy_fingerprint == rel_fingerprint
                        })
                })
                .cloned()
        };
        if previous
            .as_ref()
            .is_some_and(|snapshot| snapshot.state_db_watermark_msg_id == max_msg_id)
        {
            return Ok(Refresh::Unchanged);
        }

        let (mut snapshot, outcome) = if let Some(previous) = previous {
            ((*previous).clone(), Refresh::StoreOnly)
        } else {
            let policy = AnalysisPathPolicy::new(&config.ignore_paths, cfg);
            let (mut files_with_rels, layout_paths) = if head_sha == NON_GIT {
                walk_files(&self.root, &self.data_dir, &policy)?
            } else {
                index_git_tree(&self.root, &head_sha, &policy)?
            };
            let rel_started = Instant::now();
            let relations = RelationIndex::build_extracted(
                files_with_rels
                    .iter_mut()
                    .map(|(f, rels)| (f.path.as_str(), std::mem::take(rels))),
                rel_fingerprint,
            );
            let relations_build_ms = rel_started.elapsed().as_millis() as u64;
            let indexed_files: Vec<IndexedFile> =
                files_with_rels.into_iter().map(|(f, _)| f).collect();
            let (repo_orientation, instruction_files) = orientation(&layout_paths);
            let git_commits =
                if head_sha != NON_GIT && cfg.include_git_history && cfg.git_log_depth > 0 {
                    let indexed: HashSet<_> =
                        indexed_files.iter().map(|f| f.path.as_str()).collect();
                    index_git_history(&self.root, &head_sha, cfg.git_log_depth, &indexed)?
                } else {
                    Vec::new()
                };
            let mut snapshot = RepoAnalysisSnapshot {
                head_sha,
                repo_branch,
                ignore_paths_hash,
                repo_orientation,
                instruction_files,
                indexed_files,
                git_commits,
                relations: Some(relations),
                relations_build_ms,
                ..RepoAnalysisSnapshot::default()
            };
            snapshot.rebuild_statistics(cfg);
            (snapshot, Refresh::Rebuilt)
        };
        mine_store(&mut snapshot, cfg, store, &self.data_dir, max_msg_id)?;
        snapshot.generated_at = chrono::Utc::now().timestamp();
        snapshot.state_db_watermark_msg_id = max_msg_id;
        snapshot.build_ms = started.elapsed().as_millis() as u64;
        let stored = StoredAnalysis {
            project_id: self.project_id.clone(),
            settings_hash,
            snapshot,
        };
        self.persist(&stored)?;
        let mut state = self.state.write().unwrap();
        state.settings_hash = stored.settings_hash;
        state.snapshot = Some(Arc::new(stored.snapshot));
        Ok(outcome)
    }

    fn persist(&self, stored: &StoredAnalysis) -> Result<()> {
        let temp = self
            .data_dir
            .join(format!(".repo-analysis-{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut writer = BufWriter::new(options.open(&temp)?);
            serde_json::to_writer(&mut writer, stored)?;
            writer.flush()?;
            writer.get_ref().sync_all()?;
            fs::rename(&temp, self.data_dir.join(SNAPSHOT_FILE))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }
}

fn interval_secs(cfg: &ProjectConfig) -> u64 {
    let entry_points = &cfg.optimizer.entry_points;
    if entry_points.enabled {
        entry_points.analyze_interval_mins.saturating_mul(60)
    } else {
        0
    }
}

pub(crate) fn config_hashes(config: &ProjectConfig) -> (String, String) {
    let cfg = &config.optimizer.entry_points;
    let hash = |bytes: Vec<u8>| hex::encode(Sha256::digest(bytes));
    let ignore = hash(serde_json::to_vec(&config.ignore_paths).expect("ignore paths serialize"));
    // Presentation and scheduling settings do not invalidate the index.
    let index_settings = (
        cfg.max_indexed_files,
        cfg.max_file_bytes,
        cfg.include_git_history,
        cfg.git_log_depth,
        cfg.include_thread_history,
        cfg.auto_calibrate_weights,
    );
    (
        ignore,
        hash(serde_json::to_vec(&index_settings).expect("index settings serialize")),
    )
}

pub(crate) fn git(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
    cmd
}

fn git_output(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = git(root).args(args).output()?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn repo_revision(root: &Path) -> Result<(String, Option<String>)> {
    // A nested non-Git project must never index its enclosing repository.
    match fs::symlink_metadata(root.join(".git")) {
        Ok(meta) if meta.is_symlink() => bail!("Repository metadata is a symbolic link"),
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((NON_GIT.into(), None))
        }
        Err(err) => return Err(err).context("Reading repository metadata"),
    }
    let output = git(root)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()?;
    if !output.status.success() {
        if output.status.code() == Some(1) && output.stderr.is_empty() {
            return Ok((NON_GIT.into(), None)); // Unborn branch.
        }
        bail!(
            "Unable to resolve repository HEAD: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let head = String::from_utf8(output.stdout)?.trim().to_owned();
    let branch = git(root)
        .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
        .output()?;
    let branch = match branch.status.code() {
        Some(0) => Some(String::from_utf8(branch.stdout)?.trim().to_owned()),
        Some(1) => None,
        _ => bail!(
            "Unable to resolve repository branch: {}",
            String::from_utf8_lossy(&branch.stderr)
        ),
    };
    Ok((head, branch))
}

pub(crate) struct AnalysisPathPolicy<'a> {
    ignore_paths: &'a [String],
    pub(crate) cfg: &'a EntryPointsConfig,
}

impl<'a> AnalysisPathPolicy<'a> {
    pub(crate) fn new(ignore_paths: &'a [String], cfg: &'a EntryPointsConfig) -> Self {
        Self { ignore_paths, cfg }
    }

    pub(crate) fn allows(&self, path: &str) -> bool {
        !path.is_empty()
            && path.trim() == path
            && !path.contains(['\\', '\0'])
            && Path::new(path)
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            && !path.split('/').any(|part| {
                part.is_empty()
                    || part == "."
                    || part == ".."
                    || part.eq_ignore_ascii_case(".git")
                    || part.eq_ignore_ascii_case("state.db")
                    || part.to_ascii_lowercase().starts_with(".env")
                    || part.to_ascii_lowercase().contains(".min.")
            })
            && !path.to_ascii_lowercase().contains(".args0/state.db")
            && !is_noisy_generated_path(path)
            && classify_path(path, &[], self.ignore_paths) != PathPolicyStatus::Ignored
    }

    pub(crate) fn read(&self, root: &Path, path: &str) -> Option<String> {
        if !self.allows(path) {
            return None;
        }
        let target = resolve_safe_path(root, path).ok()?;
        let canonical_root = root.canonicalize().ok()?;
        if !self.allows(target.strip_prefix(canonical_root).ok()?.to_str()?) {
            return None;
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options.open(target).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > self.cfg.max_file_bytes as u64 {
            return None;
        }
        let mut bytes = Vec::new();
        file.take((self.cfg.max_file_bytes as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > self.cfg.max_file_bytes {
            return None;
        }
        text_file(bytes)
    }
}

fn text_file(bytes: Vec<u8>) -> Option<String> {
    if bytes.iter().take(8192).any(|&byte| byte == 0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn index_git_tree(
    root: &Path,
    head: &str,
    policy: &AnalysisPathPolicy<'_>,
) -> Result<(Vec<(IndexedFile, Vec<(String, u32, RelationKind)>)>, Vec<String>)> {
    let listing = git_output(root, &["ls-tree", "-rlz", head])?;
    let mut blobs = Vec::new();
    let mut layout = Vec::new();
    for row in listing.split(|&b| b == 0).filter(|row| !row.is_empty()) {
        let Ok(row) = std::str::from_utf8(row) else {
            continue;
        };
        let (header, path) = row.split_once('\t').context("Invalid Git tree listing")?;
        if !policy.allows(path) {
            continue;
        }
        let mut fields = header.split_ascii_whitespace();
        if !matches!(fields.next(), Some("100644" | "100755")) || fields.next() != Some("blob") {
            continue;
        }
        let oid = fields.next().context("Missing Git blob ID")?;
        let size: usize = fields.next().context("Missing Git blob size")?.parse()?;
        layout.push(path.to_owned());
        if size <= policy.cfg.max_file_bytes {
            blobs.push((path, oid, size));
        }
    }
    if blobs.is_empty() || policy.cfg.max_indexed_files == 0 {
        return Ok((Vec::new(), layout));
    }
    let mut child = git(root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().expect("piped stdin");
    let mut output = BufReader::new(child.stdout.take().expect("piped stdout"));
    let result = (|| {
        let mut files = Vec::new();
        let mut header = String::new();
        for (path, oid, size) in blobs {
            writeln!(input, "{oid}")?;
            input.flush()?;
            header.clear();
            output.read_line(&mut header)?;
            anyhow::ensure!(
                header.trim_end() == format!("{oid} blob {size}"),
                "Unexpected Git blob response"
            );
            let mut bytes = vec![0; size];
            output.read_exact(&mut bytes)?;
            let mut delimiter = [0];
            output.read_exact(&mut delimiter)?;
            anyhow::ensure!(delimiter == [b'\n'], "Invalid Git blob delimiter");
            if let Some(text) = text_file(bytes) {
                let indexed = IndexedFile::from_text(path, &text);
                let rels = extract_relations(path, &text, &indexed.symbols);
                drop(text);
                files.push((indexed, rels));
                if files.len() == policy.cfg.max_indexed_files {
                    break;
                }
            }
        }
        Ok(files)
    })();
    drop(input);
    drop(output);
    let status = child.wait()?;
    let files = result?;
    anyhow::ensure!(status.success(), "Git cat-file failed");
    Ok((files, layout))
}

fn walk_files(
    root: &Path,
    data_dir: &Path,
    policy: &AnalysisPathPolicy<'_>,
) -> Result<(Vec<(IndexedFile, Vec<(String, u32, RelationKind)>)>, Vec<String>)> {
    let root = root.canonicalize()?;
    let data_dir = data_dir.canonicalize()?;
    let mut pending = vec![root.clone()];
    let mut files = Vec::new();
    let mut layout = Vec::new();
    while let Some(dir) = pending.pop() {
        let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let absolute = entry.path();
            let Some(path) = absolute.strip_prefix(&root)?.to_str() else {
                continue;
            };
            #[cfg(windows)]
            let normalized = path.replace(std::path::MAIN_SEPARATOR, "/");
            #[cfg(windows)]
            let path = normalized.as_str();
            if absolute.starts_with(&data_dir) || !policy.allows(path) {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() && policy.allows(&format!("{path}/placeholder")) {
                pending.push(absolute);
            } else if kind.is_file() {
                layout.push(path.to_owned());
                if files.len() < policy.cfg.max_indexed_files {
                    if let Some(text) = policy.read(&root, path) {
                        let indexed = IndexedFile::from_text(path, &text);
                        let rels = extract_relations(path, &text, &indexed.symbols);
                        drop(text);
                        files.push((indexed, rels));
                    }
                }
            }
        }
    }
    files.sort_unstable_by(|(a, _), (b, _)| a.path.cmp(&b.path));
    Ok((files, layout))
}

fn index_git_history(
    root: &Path,
    head: &str,
    depth: usize,
    indexed: &HashSet<&str>,
) -> Result<Vec<IndexedCommit>> {
    let output = git_output(
        root,
        &[
            "log",
            "-n",
            &depth.to_string(),
            "--format=%x00%H%x00%s",
            "--name-only",
            "-z",
            "--no-renames",
            head,
        ],
    )?;
    let mut fields = output.split(|&byte| byte == 0).peekable();
    let mut commits = Vec::new();
    while let Some(field) = fields.next() {
        if !field.is_empty() || fields.peek().is_none_or(|field| field.is_empty()) {
            continue;
        }
        let oid = std::str::from_utf8(fields.next().context("Missing commit ID")?)?;
        let subject = String::from_utf8_lossy(fields.next().context("Missing commit subject")?);
        let mut files = BTreeSet::new();
        let mut first = true;
        while let Some(field) = fields.next_if(|field| !field.is_empty()) {
            let field = if first {
                field.strip_prefix(b"\n").unwrap_or(field)
            } else {
                field
            };
            first = false;
            if let Ok(path) = std::str::from_utf8(field) {
                if indexed.contains(path) {
                    files.insert(path.to_owned());
                }
            }
        }
        if !files.is_empty() {
            commits.push(IndexedCommit::new(
                oid.chars().take(7).collect(),
                subject.into_owned(),
                files.into_iter().collect(),
            ));
        }
    }
    Ok(commits)
}

fn orientation(paths: &[String]) -> (String, InstructionFileInventory) {
    let inventory = InstructionFileInventory {
        agents_md: paths
            .iter()
            .any(|p| p == "AGENTS.md" || p.ends_with("/AGENTS.md")),
        claude_md: paths
            .iter()
            .any(|p| p == "CLAUDE.md" || p.ends_with("/CLAUDE.md")),
        args0_memory_md: paths.iter().any(|p| p == ".args0/memory.md"),
    };
    let mut groups = BTreeMap::<&str, BTreeSet<&str>>::new();
    for path in paths {
        let parts: Vec<_> = path.split('/').collect();
        if parts.len() > 1 && !parts[0].starts_with('.') && !path.chars().any(char::is_control) {
            let children = groups.entry(parts[0]).or_default();
            if parts.len() > 2 {
                children.insert(parts[1]);
            }
        }
    }
    let mut layout = Vec::new();
    let mut chars = 0;
    for (parent, children) in groups {
        let group = match children.len() {
            0 => parent.to_owned(),
            1 => format!("{parent}/{}", children.first().expect("one child")),
            _ => format!(
                "{parent}/{{{}}}",
                children.into_iter().take(8).collect::<Vec<_>>().join(",")
            ),
        };
        if chars + group.chars().count() + 2 <= 240 {
            chars += group.chars().count() + 2;
            layout.push(group);
        }
    }
    if layout.is_empty() {
        layout.push("root files".into());
    }
    let present = |value| if value { "present" } else { "none" };
    (
        format!(
            "Repo layout: {} | Instruction files: AGENTS.md={}, CLAUDE.md={}, .args0/memory.md={}",
            layout.join(", "),
            present(inventory.agents_md),
            present(inventory.claude_md),
            present(inventory.args0_memory_md)
        ),
        inventory,
    )
}

fn mine_store(
    snapshot: &mut RepoAnalysisSnapshot,
    cfg: &EntryPointsConfig,
    store: &Store,
    data_dir: &Path,
    max_msg_id: i64,
) -> Result<()> {
    let mut results = store.recent_results(None, max_msg_id, MAX_HISTORY_RESULTS)?;
    // Keep all trial arms and isolated investigations out of future worker signals.
    results.retain(|result| {
        let observation = result.meta.get("entry_point_observation");
        let flagged = |key: &str| {
            observation.and_then(|v| v.get(key)).and_then(serde_json::Value::as_bool) == Some(true)
        };
        !flagged("experiment_enabled")
            && !flagged("isolated_review")
            && observation.and_then(|v| v.get("role_class")).and_then(serde_json::Value::as_str)
                != Some("reviewer")
            && result.meta.get("cold_reviewer_enforced").and_then(serde_json::Value::as_bool) != Some(true)
            && result.verdict.is_none()
    });
    let known: Vec<_> = snapshot
        .indexed_files
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    snapshot.usage_profile = profile_repo_usage(&results, &known, &data_dir.join("worktrees"));
    snapshot.thread_history.clear();
    if cfg.include_thread_history {
        let invocation_ids: Vec<_> = results
            .iter()
            .filter_map(|m| m.meta.get("invocation_id")?.as_i64())
            .collect();
        let invocations: BTreeMap<_, _> = store
            .get_messages_by_ids(&invocation_ids)?
            .into_iter()
            .filter(|m| m.kind == MessageKind::Invocation)
            .map(|m| (m.id, m))
            .collect();
        let known_set: HashSet<_> = known.iter().copied().collect();
        let mut conversations = HashSet::new();
        for result in results.iter().rev() {
            if result.meta.contains_key("error")
                || result.meta.get("stop_reason").and_then(|v| v.as_str()) == Some("cancelled")
            {
                continue;
            }
            let Some(invocation) = result
                .meta
                .get("invocation_id")
                .and_then(|v| v.as_i64())
                .filter(|&id| id < result.id)
                .and_then(|id| invocations.get(&id))
                .filter(|m| m.conversation_id == result.conversation_id)
            else {
                continue;
            };
            let Some(diff_files) = result.meta.get("diff_files").and_then(|v| v.as_array()) else {
                continue;
            };
            let target_files: BTreeSet<_> = diff_files
                .iter()
                .filter_map(|row| row.as_str().or_else(|| row["path"].as_str()))
                .filter(|path| known_set.contains(path))
                .map(str::to_owned)
                .collect();
            if target_files.is_empty() || !conversations.insert(result.conversation_id.as_str()) {
                continue;
            }
            let query = extract_prompt_query(&invocation.content, &[], &known);
            snapshot.thread_history.push(ThreadHistoryExample {
                conversation_id: result.conversation_id.clone(),
                prompt_tokens: query.terms.into_keys().take(128).collect(),
                target_files: target_files.into_iter().collect(),
                finished_at: result.created_at,
            });
            if snapshot.thread_history.len() == MAX_HISTORY_EXAMPLES {
                break;
            }
        }
    }
    let hotspots: HashSet<_> = snapshot
        .usage_profile
        .chunk_hunted_files
        .iter()
        .map(|(path, _)| path.as_str())
        .collect();
    for file in &mut snapshot.indexed_files {
        file.is_hotspot = file.line_count > 500 || hotspots.contains(file.path.as_str());
    }
    snapshot.calibrate(cfg);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    struct Fixture {
        temp: PathBuf,
        root: PathBuf,
        data: PathBuf,
        cfg: ProjectConfig,
        store: Store,
        manager: Arc<RepoAnalysisManager>,
    }

    impl Fixture {
        fn new() -> Self {
            let temp =
                std::env::temp_dir().join(format!("args0-analysis-{}", uuid::Uuid::new_v4()));
            let root = temp.join("repo");
            let data = temp.join("data");
            fs::create_dir_all(&root).unwrap();
            let cfg = ProjectConfig::default_for_project(&root);
            let store = Store::open(data.join("state.db")).unwrap();
            let manager = Arc::new(RepoAnalysisManager::new(&root, &data, &cfg));
            Self {
                temp,
                root,
                data,
                cfg,
                store,
                manager,
            }
        }

        fn commit(&self, message: &str) {
            git_output(&self.root, &["add", "-f", "--all"]).unwrap();
            git_output(
                &self.root,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.org",
                    "commit",
                    "-qm",
                    message,
                ],
            )
            .unwrap();
        }

        async fn refresh(&self) -> Refresh {
            self.manager
                .refresh(self.cfg.clone(), self.store.clone(), false)
                .await
                .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.temp);
        }
    }

    #[tokio::test]
    async fn manual_refresh_forces_rebuild_and_respects_single_flight() {
        let fixture = Fixture::new();
        assert_eq!(fixture.refresh().await, Refresh::Rebuilt);
        assert_eq!(fixture.refresh().await, Refresh::Unchanged);
        let guard = fixture.manager.flight.lock().await;
        let busy = fixture.manager.refresh(fixture.cfg.clone(), fixture.store.clone(), true).await;
        assert!(busy.unwrap_err().is::<RepoAnalysisBusy>());
        drop(guard);
        assert_eq!(
            fixture.manager.refresh(fixture.cfg.clone(), fixture.store.clone(), true).await.unwrap(),
            Refresh::Rebuilt,
        );
        let status = fixture.manager.status(&fixture.cfg, &fixture.store).unwrap();
        assert!(!status.running);
        assert!(status.last_run_at.is_some());
        assert_eq!(status.snapshot.unwrap().indexed_files, fixture.manager.snapshot(&fixture.cfg).unwrap().indexed_files.len());
    }

    #[tokio::test]
    async fn watermarks_reuse_code_refresh_store_and_reload_atomically() {
        let fixture = Fixture::new();
        git_output(&fixture.root, &["init", "-q", "-b", "main"]).unwrap();
        fs::create_dir(fixture.root.join("src")).unwrap();
        fs::write(fixture.root.join("src/app.rs"), "fn ready_flag() {}\n").unwrap();
        fs::write(fixture.root.join("AGENTS.md"), "instruction\n").unwrap();
        fixture.commit("add readiness flag");
        fs::write(fixture.root.join("src/app.rs"), "fn only_dirty() {}\n").unwrap();

        assert_eq!(fixture.refresh().await, Refresh::Rebuilt);
        let initial = fixture.manager.snapshot(&fixture.cfg).unwrap();
        assert_eq!(initial.repo_branch.as_deref(), Some("main"));
        assert!(initial.repo_orientation.contains("AGENTS.md=present"));
        assert_eq!(initial.git_commits[0].subject, "add readiness flag");
        assert_eq!(
            initial.git_commits[0].changed_files,
            ["AGENTS.md", "src/app.rs"]
        );
        let initial_file = initial
            .indexed_files
            .iter()
            .find(|f| f.path == "src/app.rs")
            .unwrap();
        assert_eq!(initial_file.symbols[0].name, "fn ready_flag");
        assert!(fixture.data.join(SNAPSHOT_FILE).is_file());
        assert!(!fixture.root.join(SNAPSHOT_FILE).exists());
        let bytes = fs::read(fixture.data.join(SNAPSHOT_FILE)).unwrap();

        assert_eq!(fixture.refresh().await, Refresh::Unchanged);
        assert!(Arc::ptr_eq(
            &initial,
            &fixture.manager.snapshot(&fixture.cfg).unwrap()
        ));
        assert_eq!(fs::read(fixture.data.join(SNAPSHOT_FILE)).unwrap(), bytes);

        let invocation = fixture
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Coder"),
                "Adjust the readiness flag",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        for observation in [
            json!({"experiment_enabled":true, "arm":"active"}),
            json!({"isolated_review":true}),
            json!({"role_class":"reviewer"}),
        ] {
            fixture.store.insert_message(
                "main", MessageKind::Result, Some("Coder"), "Excluded",
                &[], None, None, None,
                &HashMap::from([
                    ("invocation_id".into(), json!(invocation.id)),
                    ("diff_files".into(), json!(["src/app.rs"])),
                    ("entry_point_observation".into(), observation),
                ]),
            ).unwrap();
        }
        assert_eq!(fixture.refresh().await, Refresh::StoreOnly);
        let excluded = fixture.manager.snapshot(&fixture.cfg).unwrap();
        assert!(excluded.thread_history.is_empty());
        assert_eq!(excluded.usage_profile.turns_analyzed, 0);

        let result = fixture
            .store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "Changed behavior",
                &[],
                None,
                None,
                None,
                &HashMap::from([
                    ("invocation_id".into(), json!(invocation.id)),
                    (
                        "diff_files".into(),
                        json!([{"path":"src/app.rs"}, {"path":".env.local"}]),
                    ),
                    (
                        "tool_calls".into(),
                        json!([
                            {"kind":"read","input":{"path":"src/app.rs","line":1}},
                            {"kind":"read","input":{"path":"src/app.rs","line":20}},
                            {"kind":"read","input":{"path":"src/app.rs","line":40}},
                            {"kind":"edit","input":{"path":"src/app.rs"}}
                        ]),
                    ),
                ]),
            )
            .unwrap();

        assert_eq!(fixture.refresh().await, Refresh::StoreOnly);
        let updated = fixture.manager.snapshot(&fixture.cfg).unwrap();
        assert_eq!(updated.state_db_watermark_msg_id, result.id);
        assert_eq!(updated.indexed_files.len(), initial.indexed_files.len());
        assert_eq!(updated.doc_freq, initial.doc_freq);
        assert_eq!(
            updated.git_commits[0].subject,
            initial.git_commits[0].subject
        );
        assert_eq!(updated.thread_history[0].target_files, ["src/app.rs"]);
        assert_eq!(updated.usage_profile.avg_pre_edit_calls_cold, 3.0);
        assert_eq!(
            updated.usage_profile.chunk_hunted_files,
            [("src/app.rs".into(), 3)]
        );

        let reloaded = Arc::new(RepoAnalysisManager::new(
            &fixture.root,
            &fixture.data,
            &fixture.cfg,
        ));
        assert_eq!(
            reloaded
                .snapshot(&fixture.cfg)
                .unwrap()
                .state_db_watermark_msg_id,
            result.id
        );
        let other = fixture.temp.join("other");
        fs::create_dir(&other).unwrap();
        assert!(
            RepoAnalysisManager::new(&other, &fixture.data, &fixture.cfg)
                .snapshot(&fixture.cfg)
                .is_none()
        );

        fixture.commit("update readiness flag");
        assert_eq!(fixture.refresh().await, Refresh::Rebuilt);
        let current = fixture.manager.snapshot(&fixture.cfg).unwrap();
        assert_ne!(current.head_sha, initial.head_sha);
        assert_eq!(current.git_commits[0].changed_files, ["src/app.rs"]);
        assert_eq!(
            current.git_commits[1].changed_files,
            ["AGENTS.md", "src/app.rs"]
        );

        fs::remove_file(fixture.data.join(SNAPSHOT_FILE)).unwrap();
        fs::create_dir(fixture.data.join(SNAPSHOT_FILE)).unwrap();
        fs::write(fixture.root.join("src/app.rs"), "fn will_not_publish() {}").unwrap();
        fixture.commit("advance head again");
        assert!(fixture
            .manager
            .refresh(fixture.cfg.clone(), fixture.store.clone(), false)
            .await
            .is_err());
        assert!(Arc::ptr_eq(
            &current,
            &fixture.manager.snapshot(&fixture.cfg).unwrap()
        ));
        let state = fixture.manager.state.read().unwrap();
        assert!(state.last_error.is_some());
        assert!(state.last_checked_at.is_some());
        assert!(state.next_run_at.is_none());
        assert!(!fs::read_dir(&fixture.data)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp")));
    }

    #[tokio::test]
    async fn config_invalidates_corpus_and_incompatible_cache_fails_open() {
        let mut fixture = Fixture::new();
        fs::write(fixture.root.join("keep.rs"), "fn keep() {}").unwrap();
        fs::write(fixture.root.join("skip.rs"), "fn skip() {}").unwrap();
        assert_eq!(fixture.refresh().await, Refresh::Rebuilt);

        fixture.cfg.ignore_paths.push("skip.rs".into());
        assert!(fixture.manager.snapshot(&fixture.cfg).is_none());
        assert_eq!(fixture.refresh().await, Refresh::Rebuilt);
        assert_eq!(
            fixture
                .manager
                .snapshot(&fixture.cfg)
                .unwrap()
                .view()
                .paths(),
            ["keep.rs"]
        );

        let path = fixture.data.join(SNAPSHOT_FILE);
        let mut raw: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        raw["schema_version"] = json!(REPO_ANALYSIS_SCHEMA_VERSION + 1);
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        assert!(
            RepoAnalysisManager::new(&fixture.root, &fixture.data, &fixture.cfg)
                .snapshot(&fixture.cfg)
                .is_none()
        );
        fs::write(&path, b"{invalid").unwrap();
        assert!(
            RepoAnalysisManager::new(&fixture.root, &fixture.data, &fixture.cfg)
                .snapshot(&fixture.cfg)
                .is_none()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_walk_and_live_reads_reject_secrets_and_symlink_escapes() {
        use std::os::unix::fs::symlink;

        let mut fixture = Fixture::new();
        fixture.cfg.ignore_paths.push("ignored/**".into());
        fixture.cfg.optimizer.entry_points.max_file_bytes = 100;
        for dir in [".args0", "ignored", "target", "nested"] {
            fs::create_dir(fixture.root.join(dir)).unwrap();
        }
        let outside = fixture.temp.join("outside.rs");
        fs::write(&outside, "fn outside_secret() {}").unwrap();
        symlink(&outside, fixture.root.join("escape.rs")).unwrap();
        symlink(&fixture.temp, fixture.root.join("escaped_directory")).unwrap();
        symlink("nested/.env.local", fixture.root.join("alias.rs")).unwrap();
        for path in [
            "allowed.rs",
            ".env.staging",
            "nested/.env.local",
            ".args0/state.db-wal",
            "ignored/no.rs",
            "target/generated.rs",
            "minified.min.mjs",
            "Cargo.lock",
        ] {
            fs::write(fixture.root.join(path), "fn marker() {}").unwrap();
        }
        fs::write(fixture.root.join("binary.rs"), b"abc\0def").unwrap();
        fs::write(fixture.root.join("large.rs"), vec![b'x'; 101]).unwrap();

        assert_eq!(fixture.refresh().await, Refresh::Rebuilt);
        assert_eq!(
            fixture
                .manager
                .snapshot(&fixture.cfg)
                .unwrap()
                .view()
                .paths(),
            ["allowed.rs"]
        );

        git_output(&fixture.root, &["init", "-q"]).unwrap();
        fixture.commit("first commit");
        assert_eq!(fixture.refresh().await, Refresh::Rebuilt);
        let snapshot = fixture.manager.snapshot(&fixture.cfg).unwrap();
        assert_eq!(snapshot.view().paths(), ["allowed.rs"]);
        assert_eq!(snapshot.git_commits[0].changed_files, ["allowed.rs"]);
        let rel = snapshot.relations.as_ref().unwrap();
        assert_eq!(rel.files, ["allowed.rs"]);
        assert!(!rel.postings.contains_key("outside_secret"));

        let policy = AnalysisPathPolicy::new(
            &fixture.cfg.ignore_paths,
            &fixture.cfg.optimizer.entry_points,
        );
        for path in [
            ".git/config",
            ".env.staging",
            "nested/.env.local",
            ".args0/state.db-wal",
            "ignored/no.rs",
            "target/generated.rs",
            "minified.min.mjs",
            "Cargo.lock",
            "escape.rs",
            "escaped_directory/outside.rs",
            "alias.rs",
            "binary.rs",
            "large.rs",
            "../outside.rs",
        ] {
            assert!(policy.read(&fixture.root, path).is_none(), "{path}");
        }
        assert!(policy.read(&fixture.root, "allowed.rs").is_some());
    }

    #[tokio::test]
    async fn v1_snapshot_is_discarded_and_rebuilt_with_relations() {
        let fixture = Fixture::new();
        fs::write(fixture.root.join("lib.rs"), "pub fn hello_world() {}\n").unwrap();
        assert_eq!(fixture.refresh().await, Refresh::Rebuilt);

        let path = fixture.data.join(SNAPSHOT_FILE);
        let mut raw: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        raw["schema_version"] = json!(1);
        raw["relations"] = serde_json::Value::Null;
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();

        let reloaded = Arc::new(RepoAnalysisManager::new(
            &fixture.root,
            &fixture.data,
            &fixture.cfg,
        ));
        assert!(reloaded.snapshot(&fixture.cfg).is_none());

        assert_eq!(
            reloaded
                .refresh(fixture.cfg.clone(), fixture.store.clone(), false)
                .await
                .unwrap(),
            Refresh::Rebuilt
        );
        let rebuilt = reloaded.snapshot(&fixture.cfg).unwrap();
        assert_eq!(rebuilt.schema_version, REPO_ANALYSIS_SCHEMA_VERSION);
        let rel = rebuilt.relations.as_ref().unwrap();
        assert_eq!(rel.files, ["lib.rs"]);
        assert!(rel.postings.contains_key("hello_world"));
    }

    #[tokio::test]
    async fn store_only_refresh_preserves_relations_and_ignore_paths_forces_rebuild() {
        let mut fixture = Fixture::new();
        fs::write(fixture.root.join("keep.rs"), "pub fn keep_fn() {}\n").unwrap();
        fs::write(fixture.root.join("extra.rs"), "pub fn extra_fn() {}\n").unwrap();
        assert_eq!(fixture.refresh().await, Refresh::Rebuilt);

        let initial_rel = fixture
            .manager
            .snapshot(&fixture.cfg)
            .unwrap()
            .relations
            .clone()
            .unwrap();

        fixture
            .store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Planner"),
                "note",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        assert_eq!(fixture.refresh().await, Refresh::StoreOnly);
        let after_store = fixture
            .manager
            .snapshot(&fixture.cfg)
            .unwrap()
            .relations
            .clone()
            .unwrap();
        assert_eq!(after_store, initial_rel);

        fixture.cfg.ignore_paths.push("extra.rs".into());
        assert_eq!(fixture.refresh().await, Refresh::Rebuilt);
        let after_ignore = fixture
            .manager
            .snapshot(&fixture.cfg)
            .unwrap()
            .relations
            .clone()
            .unwrap();
        assert_ne!(after_ignore.policy_fingerprint, initial_rel.policy_fingerprint);
        assert_eq!(after_ignore.files, ["keep.rs"]);
    }
}
