use anyhow::{bail, Context, Result};
use args0_core::config::WorktreeHydrationConfig;
pub use args0_core::git_diff::extract_section_path;
use args0_core::git_diff::split_unified_diff_sections;
use args0_core::models::GitPolicy;
use args0_core::policy::{
    classify_path, normalize_rel_path, resolve_contained_rel_path, PathPolicyStatus,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use uuid::Uuid;

const EMPTY_TREE_SHA: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
pub const DEFAULT_MAX_DIFF_BYTES: usize = 512 * 1024;
pub const DEFAULT_MAX_SINGLE_FILE_DIFF_BYTES: usize = 128 * 1024;
pub const STAGED_ATTACHMENTS_REL_DIR: &str = ".args0/attachments";

/// Summary of a staged-attachment TTL/LRU sweep pass across worktrees.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StagedSweepReport {
    pub scanned_files: usize,
    pub deleted_ttl_files: usize,
    pub deleted_lru_files: usize,
    pub reclaimed_bytes: u64,
    pub skipped_active_worktrees: usize,
    pub pruned_dirs: usize,
}

/// RAII guard for a temporary `core.excludesFile` created outside the worktree.
pub struct TempExcludesFile(PathBuf);

impl TempExcludesFile {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempExcludesFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncatedDiff {
    pub unified_diff: String,
    pub truncated: bool,
    pub total_bytes: usize,
    pub omitted_files: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffFileStat {
    pub path: String,
    pub additions: u64,
    pub deletions: u64,
    pub binary: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TreeChangeKind {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone, Default)]
pub struct CanonicalAdvanceOutcome {
    pub new_tree: String,
    /// Paths skipped because advancing them would create a file<->directory (`D/F`) conflict
    /// against an entry owned outside `owned_paths`.
    pub df_conflicts: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AttributedRestoreOutcome {
    pub restored_paths: Vec<String>,
    pub skipped_external_edits: Vec<String>,
    pub backed_up_blobs: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnDiff {
    pub unified_diff: String,
    pub files: Vec<DiffFileStat>,
    pub total_additions: u64,
    pub total_deletions: u64,
    pub worktree_path: PathBuf,
    pub base_commit: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WorktreeHandle {
    pub slug: String,
    pub path: PathBuf,
    pub base_commit: Option<String>,
    pub is_git: bool,
    pub ephemeral: bool,
    pub freshly_created: bool,
    pub snapshot_from_worktree: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub slug: String,
    pub path: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub dirty_files: usize,
    #[serde(default)]
    pub ahead_of_repo_head: usize,
    #[serde(default)]
    pub behind_repo_head: usize,
    #[serde(default)]
    pub is_detached: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitSummary {
    pub sha: String,
    pub short_sha: String,
    pub subject: String,
    pub author: String,
    pub timestamp: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeFileStatus {
    pub path: String,
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
    pub binary: bool,
    pub policy: PathPolicyStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoStatusInfo {
    pub is_git: bool,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub head_short: Option<String>,
    pub is_detached: bool,
    pub is_clean: bool,
    pub dirty_files: usize,
    #[serde(default)]
    pub has_origin: bool,
    #[serde(default)]
    pub has_main_branch: bool,
    #[serde(default)]
    pub origin_main_ahead: Option<usize>,
    #[serde(default)]
    pub origin_main_behind: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeStatusDetail {
    pub slug: String,
    pub path: String,
    pub is_git: bool,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub head_short: Option<String>,
    pub is_detached: bool,
    pub dirty_files: usize,
    pub files: Vec<WorktreeFileStatus>,
    pub unified_diff: String,
    #[serde(default)]
    pub unified_diff_truncated: bool,
    #[serde(default)]
    pub unified_diff_total_bytes: usize,
    pub total_additions: u64,
    pub total_deletions: u64,
    pub ahead_of_repo_head: usize,
    #[serde(default)]
    pub behind_repo_head: usize,
    #[serde(default)]
    pub can_fast_forward: bool,
    #[serde(default)]
    pub ahead_commits: Vec<CommitSummary>,
    pub committed_diff: String,
    #[serde(default)]
    pub committed_diff_truncated: bool,
    #[serde(default)]
    pub committed_diff_total_bytes: usize,
    #[serde(default)]
    pub committed_files: Vec<DiffFileStat>,
    pub repo_status: RepoStatusInfo,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PromoteMode {
    Branch,
    Head,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitResult {
    pub worktree: String,
    pub branch: String,
    pub commit_sha: String,
    pub commit_short: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PromoteOptions {
    pub squash: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromoteResult {
    pub mode: PromoteMode,
    pub worktree: String,
    pub target_branch: String,
    pub commit_sha: String,
    pub commit_short: String,
    pub files: Vec<String>,
    #[serde(default)]
    pub synced_to_head: bool,
    #[serde(default)]
    pub worktree_removed: bool,
    #[serde(default)]
    pub sync_warning: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SyncStrategy {
    #[default]
    Rebase,
    Merge,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncResult {
    pub worktree: String,
    pub strategy: SyncStrategy,
    pub repo_branch: Option<String>,
    pub old_head: String,
    pub new_head: String,
    pub new_head_short: String,
    pub ahead_of_repo_head: usize,
    pub behind_repo_head: usize,
    pub stashed_dirty: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushResult {
    pub remote: String,
    pub branch: String,
    pub commit_sha: String,
    pub commit_short: String,
    pub up_to_date: bool,
    pub summary: String,
}

pub fn thread_worktree_slug(conversation_id: &str) -> String {
    format!("thread-{}", sanitize_slug(conversation_id))
}

/// The leading dot reserves a namespace unreachable by sanitized persistent slugs.
pub fn scratch_worktree_slug(conversation_id: &str, role_name: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(conversation_id.as_bytes());
    h.update([0u8]);
    h.update(role_name.to_ascii_lowercase().as_bytes());
    let digest = h.finalize();
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!(".scratch-{hex}")
}

pub fn is_scratch_slug(slug: &str) -> bool {
    slug.strip_prefix(".scratch-").is_some_and(|rest| {
        rest.len() == 16 && rest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn scratch_path_component(slug: &str) -> String {
    if is_scratch_slug(slug) { slug.to_owned() } else { sanitize_slug(slug) }
}

/// Manages isolated git worktrees and captures per-turn unified diffs
/// (including modified, deleted, and untracked files without mutating `.git/index`).
#[derive(Debug, Clone)]
pub struct WorktreeManager {
    repo_root: PathBuf,
    worktrees_dir: PathBuf,
    push_lock: Arc<tokio::sync::Mutex<()>>,
}

impl WorktreeManager {
    pub fn new(repo_root: impl AsRef<Path>, worktrees_dir: impl AsRef<Path>) -> Self {
        Self {
            repo_root: repo_root.as_ref().to_path_buf(),
            worktrees_dir: worktrees_dir.as_ref().to_path_buf(),
            push_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    fn abs_worktrees_dir(&self) -> Result<PathBuf> {
        if self.worktrees_dir.is_absolute() {
            Ok(self.worktrees_dir.clone())
        } else {
            Ok(std::env::current_dir()?.join(&self.worktrees_dir))
        }
    }

    async fn repo_git_toplevel(&self) -> PathBuf {
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["rev-parse", "--show-toplevel"])
            .output()
            .await;
        if let Ok(o) = out {
            if o.status.success() {
                let raw = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if !raw.is_empty() {
                    return PathBuf::from(raw);
                }
            }
        }
        self.repo_root.clone()
    }

    /// Builds a temporary `core.excludesFile` combining existing global excludes with
    /// the target repo's `.gitignore` (and `.git/info/exclude` for `workspace-repo`)
    /// whenever a worktree lacks those up-to-date ignore rules.
    pub async fn extra_excludes_file(&self, worktree_path: &Path) -> Option<TempExcludesFile> {
        if worktree_path == self.repo_root {
            return None;
        }
        if let (Ok(a), Ok(b)) = (worktree_path.canonicalize(), self.repo_root.canonicalize()) {
            if a == b {
                return None;
            }
        }

        let toplevel = self.repo_git_toplevel().await;
        if let (Ok(a), Ok(b)) = (worktree_path.canonicalize(), toplevel.canonicalize()) {
            if a == b {
                return None;
            }
        }

        let repo_gitignore = std::fs::read(toplevel.join(".gitignore"))
            .ok()
            .filter(|b| !b.is_empty());
        let is_workspace_repo = worktree_path.file_name() == Some(OsStr::new("workspace-repo"));
        let repo_info_exclude = if is_workspace_repo {
            std::fs::read(toplevel.join(".git/info/exclude"))
                .ok()
                .filter(|b| !b.is_empty())
        } else {
            None
        };
        let wt_gitignore = std::fs::read(worktree_path.join(".gitignore")).ok();

        if repo_info_exclude.is_none()
            && (repo_gitignore.is_none() || wt_gitignore.as_deref() == repo_gitignore.as_deref())
        {
            return None;
        }

        let existing_global = resolve_existing_global_excludes(worktree_path).await;
        let mut combined = Vec::new();
        for chunk in [
            existing_global.as_deref(),
            repo_gitignore.as_deref(),
            repo_info_exclude.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if chunk.is_empty() {
                continue;
            }
            if !combined.is_empty() && !combined.ends_with(b"\n") {
                combined.push(b'\n');
            }
            combined.extend_from_slice(chunk);
        }
        if combined.is_empty() {
            return None;
        }
        if !combined.ends_with(b"\n") {
            combined.push(b'\n');
        }

        let abs_wt_dir = self.abs_worktrees_dir().ok()?;
        std::fs::create_dir_all(&abs_wt_dir).ok()?;
        let tmp_excludes = abs_wt_dir.join(format!(".tmp-excludes-{}", Uuid::new_v4()));
        std::fs::write(&tmp_excludes, &combined).ok()?;
        Some(TempExcludesFile(tmp_excludes))
    }

    pub async fn porcelain_status_in(&self, dir: &Path) -> Result<Vec<(String, String)>> {
        let excludes = self.extra_excludes_file(dir).await;
        porcelain_status_with_excludes(dir, excludes.as_ref().map(|e| e.path())).await
    }

    /// Returns the subset of `paths` ignored by the target repo's `.gitignore`/exclude rules.
    pub async fn check_ignored_paths(&self, paths: &[String]) -> HashSet<String> {
        let mut unique = Vec::new();
        let mut seen = HashSet::new();
        for raw in paths {
            let norm = normalize_rel_path(raw);
            if norm.is_empty()
                || norm.contains('\0')
                || Path::new(&norm).components().any(|c| {
                    matches!(
                        c,
                        Component::ParentDir | Component::RootDir | Component::Prefix(_)
                    )
                })
            {
                continue;
            }
            if seen.insert(norm.clone()) {
                unique.push(norm);
            }
        }
        if unique.is_empty() {
            return HashSet::new();
        }

        let toplevel = self.repo_git_toplevel().await;
        let Ok(mut child) = Command::new("git")
            .arg("-C")
            .arg(&toplevel)
            .args(["check-ignore", "--no-index", "--stdin", "-z"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return HashSet::new();
        };

        let mut payload = Vec::new();
        for p in &unique {
            payload.extend_from_slice(p.as_bytes());
            payload.push(0);
        }

        let stdin = child.stdin.take();
        let write_task = tokio::spawn(async move {
            if let Some(mut s) = stdin {
                let _ = s.write_all(&payload).await;
                let _ = s.shutdown().await;
            }
        });

        let out_res = child.wait_with_output().await;
        let _ = write_task.await;

        let Ok(output) = out_res else {
            return HashSet::new();
        };
        if output.status.code() != Some(0) {
            return HashSet::new();
        }

        output
            .stdout
            .split(|&b| b == 0)
            .filter(|chunk| !chunk.is_empty())
            .map(|chunk| normalize_rel_path(&String::from_utf8_lossy(chunk)))
            .filter(|s| !s.is_empty())
            .collect()
    }

    pub fn resolve_worktree_path(&self, slug: &str) -> Result<PathBuf> {
        let trimmed = slug.trim();
        if trimmed.is_empty()
            || trimmed == "."
            || trimmed == ".."
            || trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.contains('\0')
        {
            bail!("invalid worktree slug `{slug}`");
        }
        let wt_path = self.worktrees_dir.join(trimmed);
        if !wt_path.is_dir() {
            bail!("worktree `{trimmed}` not found");
        }
        let canon_base = self
            .worktrees_dir
            .canonicalize()
            .context("failed resolving worktrees directory")?;
        let canon_wt = wt_path
            .canonicalize()
            .with_context(|| format!("failed resolving worktree `{trimmed}`"))?;
        if !canon_wt.starts_with(&canon_base) {
            bail!("worktree path escapes worktrees directory");
        }
        Ok(canon_wt)
    }

    pub async fn has_valid_head(&self) -> bool {
        let Ok(output) = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["rev-parse", "--verify", "HEAD"])
            .output()
            .await
        else {
            return false;
        };
        output.status.success()
    }

    /// Prepares or reuses a worktree according to the configured `GitPolicy`.
    pub async fn prepare_worktree(&self, slug: &str, policy: &GitPolicy) -> Result<WorktreeHandle> {
        let safe_slug = if matches!(policy, GitPolicy::Scratch) { scratch_path_component(slug) } else { sanitize_slug(slug) };
        std::fs::create_dir_all(&self.worktrees_dir)?;

        if matches!(policy, GitPolicy::WorkspaceRepo) {
            return self.prepare_workspace_repo().await;
        }

        if !self.has_valid_head().await {
            if matches!(policy, GitPolicy::Scratch) {
                let scratch_dir = self.worktrees_dir.join(&safe_slug);
                std::fs::create_dir(&scratch_dir)?;
                return Ok(WorktreeHandle {
                    slug: safe_slug,
                    path: scratch_dir,
                    base_commit: None,
                    is_git: false,
                    ephemeral: true,
                    freshly_created: true,
                    snapshot_from_worktree: None,
                });
            }
            return Ok(WorktreeHandle {
                slug: safe_slug,
                path: self.repo_root.clone(),
                base_commit: None,
                is_git: false,
                ephemeral: false,
                freshly_created: false,
                snapshot_from_worktree: None,
            });
        }

        let base_commit = self.head_commit().await;
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "prune"])
            .output()
            .await;

        let wt_path = self.worktrees_dir.join(&safe_slug);
        match policy {
            GitPolicy::ReviewGated => {
                let mut freshly_created = false;
                if !wt_path.join(".git").exists() {
                    if wt_path.exists() {
                        let _ = std::fs::remove_dir_all(&wt_path);
                    }
                    self.git_worktree_add_detached(&wt_path).await?;
                    freshly_created = true;
                }
                Ok(WorktreeHandle {
                    slug: safe_slug,
                    path: wt_path,
                    base_commit,
                    is_git: true,
                    ephemeral: false,
                    freshly_created,
                    snapshot_from_worktree: None,
                })
            }
            GitPolicy::BranchAuto => {
                let branch = format!("args0/{safe_slug}");
                let mut freshly_created = false;
                if !wt_path.join(".git").exists() {
                    if wt_path.exists() {
                        let _ = std::fs::remove_dir_all(&wt_path);
                    }
                    let branch_exists = Command::new("git")
                        .arg("-C")
                        .arg(&self.repo_root)
                        .args([
                            "show-ref",
                            "--verify",
                            "--quiet",
                            &format!("refs/heads/{branch}"),
                        ])
                        .status()
                        .await
                        .map(|s| s.success())
                        .unwrap_or(false);

                    let mut cmd = Command::new("git");
                    cmd.arg("-C").arg(&self.repo_root).args(["worktree", "add"]);
                    if branch_exists {
                        cmd.arg(&wt_path).arg(&branch);
                    } else {
                        cmd.args(["-b", &branch]).arg(&wt_path).arg("HEAD");
                    }
                    let output = cmd.output().await.context("failed running git worktree add")?;
                    if !output.status.success() {
                        anyhow::bail!(
                            "git worktree add (branch-auto) failed: {}",
                            String::from_utf8_lossy(&output.stderr)
                        );
                    }
                    freshly_created = true;
                }
                Ok(WorktreeHandle {
                    slug: safe_slug,
                    path: wt_path,
                    base_commit,
                    is_git: true,
                    ephemeral: false,
                    freshly_created,
                    snapshot_from_worktree: None,
                })
            }
            GitPolicy::Scratch => {
                if wt_path.symlink_metadata().is_ok() {
                    bail!("refusing to overwrite existing scratch path {}", wt_path.display());
                }
                self.git_worktree_add_detached(&wt_path).await?;
                Ok(WorktreeHandle {
                    slug: safe_slug,
                    path: wt_path,
                    base_commit,
                    is_git: true,
                    ephemeral: true,
                    freshly_created: true,
                    snapshot_from_worktree: None,
                })
            }
            GitPolicy::WorkspaceRepo => unreachable!(),
        }
    }

    async fn prepare_workspace_repo(&self) -> Result<WorktreeHandle> {
        let ws_path = self.worktrees_dir.join("workspace-repo");
        let mut freshly_created = false;
        if !ws_path.join(".git").exists() {
            std::fs::create_dir_all(&ws_path)?;
            let init = Command::new("git")
                .arg("-C")
                .arg(&ws_path)
                .arg("init")
                .output()
                .await
                .context("failed running git init for workspace-repo")?;
            if !init.status.success() {
                anyhow::bail!(
                    "git init failed: {}",
                    String::from_utf8_lossy(&init.stderr)
                );
            }
            freshly_created = true;
        }
        let has_head = Command::new("git")
            .arg("-C")
            .arg(&ws_path)
            .args(["rev-parse", "--verify", "HEAD"])
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !has_head {
            let commit = Command::new("git")
                .arg("-C")
                .arg(&ws_path)
                .args([
                    "-c",
                    "user.name=args0",
                    "-c",
                    "user.email=args0@local",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "args0 workspace init",
                ])
                .output()
                .await
                .context("failed creating initial workspace-repo commit")?;
            if !commit.status.success() {
                anyhow::bail!(
                    "workspace-repo initial commit failed: {}",
                    String::from_utf8_lossy(&commit.stderr)
                );
            }
        }
        let base_commit = head_commit_in(&ws_path).await;
        Ok(WorktreeHandle {
            slug: "workspace-repo".into(),
            path: ws_path,
            base_commit,
            is_git: true,
            ephemeral: false,
            freshly_created,
            snapshot_from_worktree: None,
        })
    }

    /// Creates an ephemeral detached scratch worktree initialized to the exact
    /// commit and working-tree state (including modified, deleted, and untracked
    /// non-ignored files) of `source_slug`. Falls back to repo `HEAD` if `source_slug`
    /// is unavailable.
    pub async fn prepare_scratch_from_worktree(
        &self,
        scratch_slug: &str,
        source_slug: &str,
    ) -> Result<WorktreeHandle> {
        if !self.has_valid_head().await || source_slug == "workspace-repo" {
            return self
                .prepare_worktree(scratch_slug, &GitPolicy::Scratch)
                .await;
        }
        let Ok(source_path) = self.resolve_worktree_path(source_slug) else {
            return self
                .prepare_worktree(scratch_slug, &GitPolicy::Scratch)
                .await;
        };
        if !source_path.join(".git").exists() {
            return self
                .prepare_worktree(scratch_slug, &GitPolicy::Scratch)
                .await;
        }
        let Some(source_head) = head_commit_in(&source_path).await else {
            return self
                .prepare_worktree(scratch_slug, &GitPolicy::Scratch)
                .await;
        };

        let safe_slug = scratch_path_component(scratch_slug);
        std::fs::create_dir_all(&self.worktrees_dir)?;
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "prune"])
            .output()
            .await;

        let wt_path = self.worktrees_dir.join(&safe_slug);
        if wt_path.symlink_metadata().is_ok() {
            bail!("refusing to overwrite existing scratch path {}", wt_path.display());
        }
        self.git_worktree_add_detached_at(&wt_path, &source_head)
            .await?;

        let tree_sha = match self.snapshot_tree(&source_path).await {
            Ok(t) => t,
            Err(err) => {
                let _ = self.cleanup_worktree(&wt_path).await;
                return Err(err);
            }
        };

        self.materialize_scratch_tree(&wt_path, safe_slug, source_head, source_slug, &tree_sha)
            .await
    }

    /// Creates an ephemeral detached scratch worktree initialized to an explicit `tree_sha`
    /// (for example, `canonical_tree` overlaid with the requesting run's authorized dirty paths
    /// while excluding live sibling writers' unfinished edits).
    pub async fn prepare_scratch_from_tree(
        &self,
        scratch_slug: &str,
        source_slug: &str,
        tree_sha: &str,
    ) -> Result<WorktreeHandle> {
        if !self.has_valid_head().await || source_slug == "workspace-repo" {
            return self
                .prepare_worktree(scratch_slug, &GitPolicy::Scratch)
                .await;
        }
        let Ok(source_path) = self.resolve_worktree_path(source_slug) else {
            return self
                .prepare_worktree(scratch_slug, &GitPolicy::Scratch)
                .await;
        };
        if !source_path.join(".git").exists() {
            return self
                .prepare_worktree(scratch_slug, &GitPolicy::Scratch)
                .await;
        }
        let Some(source_head) = head_commit_in(&source_path).await else {
            return self
                .prepare_worktree(scratch_slug, &GitPolicy::Scratch)
                .await;
        };

        let safe_slug = scratch_path_component(scratch_slug);
        std::fs::create_dir_all(&self.worktrees_dir)?;
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "prune"])
            .output()
            .await;

        let wt_path = self.worktrees_dir.join(&safe_slug);
        if wt_path.symlink_metadata().is_ok() {
            bail!(
                "refusing to overwrite existing scratch path {}",
                wt_path.display()
            );
        }
        self.git_worktree_add_detached_at(&wt_path, &source_head)
            .await?;

        self.materialize_scratch_tree(&wt_path, safe_slug, source_head, source_slug, tree_sha)
            .await
    }

    async fn materialize_scratch_tree(
        &self,
        wt_path: &Path,
        safe_slug: String,
        source_head: String,
        source_slug: &str,
        tree_sha: &str,
    ) -> Result<WorktreeHandle> {
        let read_out = Command::new("git")
            .arg("-C")
            .arg(wt_path)
            .args(["read-tree", "--reset", "-u", tree_sha])
            .output()
            .await
            .context("failed materializing scratch snapshot tree")?;
        if !read_out.status.success() {
            let _ = self.cleanup_worktree(wt_path).await;
            bail!(
                "git read-tree --reset -u failed: {}",
                String::from_utf8_lossy(&read_out.stderr).trim()
            );
        }

        let reset_out = Command::new("git")
            .arg("-C")
            .arg(wt_path)
            .args(["reset", "--mixed", "HEAD"])
            .output()
            .await
            .context("failed resetting scratch snapshot index")?;
        if !reset_out.status.success() {
            let _ = self.cleanup_worktree(wt_path).await;
            bail!(
                "git reset --mixed HEAD failed: {}",
                String::from_utf8_lossy(&reset_out.stderr).trim()
            );
        }

        Ok(WorktreeHandle {
            slug: safe_slug,
            path: wt_path.to_path_buf(),
            base_commit: Some(source_head),
            is_git: true,
            ephemeral: true,
            freshly_created: true,
            snapshot_from_worktree: Some(source_slug.to_string()),
        })
    }

    pub fn resolve_scratch_worktree_path(&self, slug: &str) -> Result<PathBuf> {
        if !is_scratch_slug(slug) {
            bail!("invalid scratch slug {slug}");
        }
        let path = self.worktrees_dir.join(slug);
        if !path.symlink_metadata()?.is_dir()
            || path.canonicalize()? != self.worktrees_dir.canonicalize()?.join(slug)
        {
            bail!("invalid scratch directory {slug}");
        }
        Ok(path)
    }

    pub fn is_scratch_owned_by(&self, slug: &str, conv: &str, role: Option<&str>) -> bool {
        is_scratch_slug(slug) && self.scratch_owner(slug).is_some_and(|(owner, name)| {
            owner == conv && role.is_none_or(|r| r.eq_ignore_ascii_case(&name))
        })
    }

    pub async fn reuse_existing_scratch(
        &self,
        scratch_slug: &str,
        owner: &str,
        role: &str,
        expected_generation: Option<u64>,
    ) -> Result<Option<WorktreeHandle>> {
        if !self.is_scratch_owned_by(scratch_slug, owner, Some(role))
            || expected_generation.is_some_and(|g| self.scratch_owner_generation(scratch_slug) != Some(g))
        {
            return Ok(None);
        }
        let safe_slug = scratch_slug.to_owned();
        let wt_path = match self.resolve_scratch_worktree_path(scratch_slug) {
            Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => return Ok(None),
            result => result?,
        };
        let is_git = wt_path.join(".git").exists();
        let base_commit = if is_git {
            head_commit_in(&wt_path).await
        } else {
            None
        };
        Ok(Some(WorktreeHandle {
            slug: safe_slug,
            path: wt_path,
            base_commit,
            is_git,
            ephemeral: true,
            freshly_created: false,
            snapshot_from_worktree: None,
        }))
    }

    /// Hydrates a prepared worktree (both persistent thread worktrees and ephemeral
    /// scratch snapshots) with gitignored build caches/dependencies from the main repo.
    ///
    /// Safety invariants:
    /// - Rejects relative-path escapes (`..`, absolute paths, `.git`).
    /// - Only symlinks/copies paths confirmed gitignored by the target repo (`check_ignored_paths`)
    ///   so hydrated paths never leak into `snapshot_tree`, turn diffs, or commits.
    /// - Skips targets that already exist inside the worktree.
    pub async fn hydrate_worktree(
        &self,
        wt: &WorktreeHandle,
        cfg: &WorktreeHydrationConfig,
        expanded_env: &HashMap<String, String>,
    ) -> Result<()> {
        if wt.path == self.repo_root {
            return Ok(());
        }
        if let (Ok(a), Ok(b)) = (wt.path.canonicalize(), self.repo_root.canonicalize()) {
            if a == b {
                return Ok(());
            }
        }

        let validate_rel = |raw: &str| -> Option<String> {
            let trimmed = raw.trim().replace('\\', "/");
            if trimmed.is_empty() || trimmed.contains('\0') {
                return None;
            }
            let raw_path = Path::new(&trimmed);
            if raw_path.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            }) {
                return None;
            }
            let norm = normalize_rel_path(&trimmed);
            if norm.is_empty() || norm == ".git" || norm.starts_with(".git/") {
                return None;
            }
            Some(norm)
        };

        let mut sym_candidates = Vec::new();
        for raw in &cfg.symlink_paths {
            if let Some(rel) = validate_rel(raw) {
                if std::fs::symlink_metadata(self.repo_root.join(&rel)).is_ok() {
                    sym_candidates.push(rel);
                } else {
                    tracing::debug!(path = %rel, "Skipping worktree symlink_path absent in main repo");
                }
            } else {
                tracing::warn!(raw = %raw, "Ignoring unsafe worktree symlink_path");
            }
        }

        let mut copy_candidates = Vec::new();
        for raw in &cfg.copy_paths {
            if let Some(rel) = validate_rel(raw) {
                if std::fs::symlink_metadata(self.repo_root.join(&rel)).is_ok() {
                    copy_candidates.push(rel);
                } else {
                    tracing::debug!(path = %rel, "Skipping worktree copy_path absent in main repo");
                }
            } else {
                tracing::warn!(raw = %raw, "Ignoring unsafe worktree copy_path");
            }
        }

        let mut all_candidates = Vec::new();
        all_candidates.extend(sym_candidates.iter().cloned());
        all_candidates.extend(copy_candidates.iter().cloned());

        if !all_candidates.is_empty() && wt.is_git && wt.slug != "workspace-repo" {
            let ignored = self.check_ignored_paths(&all_candidates).await;
            for rel in sym_candidates {
                if !ignored.contains(&rel) {
                    tracing::warn!(
                        path = %rel,
                        worktree = %wt.slug,
                        "Skipping worktree symlink_path because it is not gitignored in repo"
                    );
                    continue;
                }
                let src = self.repo_root.join(&rel);
                let dest = wt.path.join(&rel);
                if std::fs::symlink_metadata(&dest).is_ok() {
                    continue;
                }
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let src_target = src.canonicalize().unwrap_or(src);
                #[cfg(unix)]
                {
                    std::os::unix::fs::symlink(&src_target, &dest).with_context(|| {
                        format!(
                            "failed symlinking {} -> {}",
                            dest.display(),
                            src_target.display()
                        )
                    })?;
                }
                #[cfg(not(unix))]
                {
                    copy_path_recursive(&src_target, &dest)?;
                }
            }

            for rel in copy_candidates {
                if !ignored.contains(&rel) {
                    tracing::warn!(
                        path = %rel,
                        worktree = %wt.slug,
                        "Skipping worktree copy_path because it is not gitignored in repo"
                    );
                    continue;
                }
                let src = self.repo_root.join(&rel);
                let dest = wt.path.join(&rel);
                if std::fs::symlink_metadata(&dest).is_ok() {
                    continue;
                }
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                copy_path_recursive(&src, &dest)?;
            }
        }

        if !wt.ephemeral && wt.freshly_created {
            if let Some(setup_cmd) = cfg
                .setup_cmd
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let mut cmd = Command::new("sh");
                cmd.arg("-c")
                    .arg(setup_cmd)
                    .current_dir(&wt.path)
                    .envs(expanded_env);
                let out = cmd
                    .output()
                    .await
                    .with_context(|| format!("failed executing worktree setup_cmd `{setup_cmd}`"))?;
                if !out.status.success() {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let detail = if !stderr.trim().is_empty() {
                        stderr.trim()
                    } else {
                        stdout.trim()
                    };
                    bail!("worktree setup_cmd `{setup_cmd}` failed: {detail}");
                }
            }
        }

        Ok(())
    }

    async fn git_worktree_add_detached(&self, wt_path: &Path) -> Result<()> {
        self.git_worktree_add_detached_at(wt_path, "HEAD").await
    }

    async fn git_worktree_add_detached_at(&self, wt_path: &Path, commit_ref: &str) -> Result<()> {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "add", "--detach"])
            .arg(wt_path)
            .arg(commit_ref)
            .output()
            .await
            .context("failed running git worktree add")?;
        if !output.status.success() {
            anyhow::bail!(
                "git worktree add failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    /// Creates or reuses an isolated detached git worktree for a thread/role.
    pub async fn ensure_worktree(&self, slug: &str) -> Result<PathBuf> {
        let handle = self.prepare_worktree(slug, &GitPolicy::ReviewGated).await?;
        Ok(handle.path)
    }

    /// Snapshots the entire working tree (tracked, modified, deleted, and untracked files
    /// respecting `.gitignore`) using an isolated temporary `GIT_INDEX_FILE` so `.git/index`
    /// and `HEAD` remain completely untouched.
    pub async fn snapshot_tree(&self, worktree_path: &Path) -> Result<String> {
        let abs_wt_dir = self.abs_worktrees_dir()?;
        std::fs::create_dir_all(&abs_wt_dir)?;
        let tmp_idx = abs_wt_dir.join(format!(".tmp-idx-{}", Uuid::new_v4()));
        let res = self.snapshot_tree_inner(worktree_path, &tmp_idx).await;
        let _ = std::fs::remove_file(&tmp_idx);
        res
    }

    async fn snapshot_tree_inner(&self, worktree_path: &Path, tmp_idx: &Path) -> Result<String> {
        let excludes = self.extra_excludes_file(worktree_path).await;
        let has_head = Command::new("git")
            .arg("-C")
            .arg(worktree_path)
            .args(["rev-parse", "--verify", "HEAD"])
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false);

        if has_head {
            let read_tree = Command::new("git")
                .arg("-C")
                .arg(worktree_path)
                .env("GIT_INDEX_FILE", tmp_idx)
                .args(["read-tree", "HEAD"])
                .output()
                .await
                .context("failed running git read-tree")?;
            if !read_tree.status.success() {
                anyhow::bail!(
                    "git read-tree failed: {}",
                    String::from_utf8_lossy(&read_tree.stderr)
                );
            }
        }

        let mut add_cmd = Command::new("git");
        add_cmd.arg("-C").arg(worktree_path);
        apply_excludes_arg(&mut add_cmd, excludes.as_ref().map(|e| e.path()));
        let add = add_cmd
            .env("GIT_INDEX_FILE", tmp_idx)
            .args(["add", "-A"])
            .output()
            .await
            .context("failed running git add -A")?;
        if !add.status.success() {
            anyhow::bail!(
                "git add -A failed: {}",
                String::from_utf8_lossy(&add.stderr)
            );
        }

        let write_tree = Command::new("git")
            .arg("-C")
            .arg(worktree_path)
            .env("GIT_INDEX_FILE", tmp_idx)
            .arg("write-tree")
            .output()
            .await
            .context("failed running git write-tree")?;
        if !write_tree.status.success() {
            anyhow::bail!(
                "git write-tree failed: {}",
                String::from_utf8_lossy(&write_tree.stderr)
            );
        }
        Ok(String::from_utf8_lossy(&write_tree.stdout).trim().to_string())
    }

    fn shadow_index_paths(&self, slug: &str) -> Result<(PathBuf, PathBuf)> {
        let dir = self.abs_worktrees_dir()?.join(".shadow-indexes");
        std::fs::create_dir_all(&dir)?;
        let safe = sanitize_slug(slug);
        Ok((
            dir.join(format!("{safe}.index")),
            dir.join(format!("{safe}.meta")),
        ))
    }

    /// Removes a worktree's persistent shadow index (called on reset/cleanup/failure).
    pub fn invalidate_shadow_index(&self, slug: &str) {
        if let Ok((idx, meta)) = self.shadow_index_paths(slug) {
            let _ = std::fs::remove_file(&idx);
            let _ = std::fs::remove_file(idx.with_extension("index.lock"));
            let _ = std::fs::remove_file(&meta);
        }
    }

    /// Snapshots `worktree_path` using a persistent external shadow index that retains Git's
    /// `lstat` cache across turns while pruning newly-ignored formerly-untracked entries so
    /// tree SHAs match a fresh `HEAD` index bit-for-bit.
    ///
    /// Callers must serialize calls for the same `slug` (e.g. under `WorktreeLockEntry::finalize`).
    pub async fn snapshot_tree_with_shadow(
        &self,
        slug: &str,
        worktree_path: &Path,
        checkout_gen: u64,
    ) -> Result<String> {
        match self
            .snapshot_tree_with_shadow_once(slug, worktree_path, checkout_gen)
            .await
        {
            Ok(tree) => Ok(tree),
            Err(err) => {
                tracing::debug!(
                    worktree = %slug,
                    error = %err,
                    "Shadow index snapshot failed; rebuilding via fresh temporary index"
                );
                self.invalidate_shadow_index(slug);
                self.snapshot_tree(worktree_path).await
            }
        }
    }

    async fn snapshot_tree_with_shadow_once(
        &self,
        slug: &str,
        worktree_path: &Path,
        checkout_gen: u64,
    ) -> Result<String> {
        let (shadow_idx, shadow_meta) = self.shadow_index_paths(slug)?;
        let _ = std::fs::remove_file(shadow_idx.with_extension("index.lock"));

        let excludes = self.extra_excludes_file(worktree_path).await;
        let head_oid = head_commit_in(worktree_path).await.unwrap_or_default();

        let mut sig_hasher = Sha256::new();
        if let Ok(bytes) = std::fs::read(worktree_path.join(".gitignore")) {
            sig_hasher.update(&bytes);
        }
        sig_hasher.update(b"\0");
        if let Some(ref ex) = excludes {
            if let Ok(bytes) = std::fs::read(ex.path()) {
                sig_hasher.update(&bytes);
            }
        }
        let excludes_sig = hex::encode(sig_hasher.finalize());
        let expected_meta = format!("{head_oid}\n{checkout_gen}\n{excludes_sig}\n");

        let meta_matches = shadow_idx.is_file()
            && std::fs::read_to_string(&shadow_meta)
                .ok()
                .is_some_and(|m| m == expected_meta);

        if !meta_matches {
            let _ = std::fs::remove_file(&shadow_idx);
            if !head_oid.is_empty() {
                let rt = Command::new("git")
                    .arg("-C")
                    .arg(worktree_path)
                    .env("GIT_INDEX_FILE", &shadow_idx)
                    .env("GIT_OPTIONAL_LOCKS", "0")
                    .args(["read-tree", "HEAD"])
                    .output()
                    .await
                    .context("shadow read-tree HEAD failed")?;
                if !rt.status.success() {
                    bail!(
                        "shadow read-tree HEAD failed: {}",
                        String::from_utf8_lossy(&rt.stderr)
                    );
                }
                let _ = Command::new("git")
                    .arg("-C")
                    .arg(worktree_path)
                    .env("GIT_INDEX_FILE", &shadow_idx)
                    .env("GIT_OPTIONAL_LOCKS", "0")
                    .args(["update-index", "-q", "--refresh"])
                    .output()
                    .await;
            }
            std::fs::write(&shadow_meta, &expected_meta)?;
        }

        // Reconcile newly-ignored formerly-untracked files (`#895 Major 1`): any entry cached in
        // `shadow_idx` that now matches `.gitignore` / excludes AND is not tracked in `HEAD`
        // must be force-removed before `git add -A`.
        if shadow_idx.is_file() {
            let mut ls_ign = Command::new("git");
            ls_ign.arg("-C").arg(worktree_path);
            apply_excludes_arg(&mut ls_ign, excludes.as_ref().map(|e| e.path()));
            let ign_out = ls_ign
                .env("GIT_INDEX_FILE", &shadow_idx)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .args(["ls-files", "-i", "-c", "--exclude-standard", "-z"])
                .output()
                .await
                .context("shadow ls-files -i failed")?;
            if ign_out.status.success() && !ign_out.stdout.is_empty() {
                let ignored_cached: Vec<Vec<u8>> = ign_out
                    .stdout
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_vec())
                    .collect();
                if !ignored_cached.is_empty() {
                    let head_tracked: HashSet<Vec<u8>> = if !head_oid.is_empty() {
                        let ht = Command::new("git")
                            .arg("-C")
                            .arg(worktree_path)
                            .env("GIT_OPTIONAL_LOCKS", "0")
                            .args(["ls-tree", "-r", "--name-only", "-z", "HEAD"])
                            .output()
                            .await
                            .context("ls-tree HEAD failed")?;
                        if ht.status.success() {
                            ht.stdout
                                .split(|&b| b == 0)
                                .filter(|s| !s.is_empty())
                                .map(|s| s.to_vec())
                                .collect()
                        } else {
                            HashSet::new()
                        }
                    } else {
                        HashSet::new()
                    };
                    let mut remove_payload = Vec::new();
                    for entry in ignored_cached {
                        if !head_tracked.contains(&entry) {
                            remove_payload.extend_from_slice(&entry);
                            remove_payload.push(0);
                        }
                    }
                    if !remove_payload.is_empty() {
                        run_git_stdin_z(
                            worktree_path,
                            Some(&shadow_idx),
                            &["update-index", "--force-remove", "-z", "--stdin"],
                            &remove_payload,
                        )
                        .await?;
                    }
                }
            }
        }

        // Retry `git add -A` with backoff to ride out transient Windows sharing violations.
        let mut last_err = String::new();
        let mut added_ok = false;
        for (attempt, backoff_ms) in [0_u64, 25, 50, 100, 200, 400].into_iter().enumerate() {
            if backoff_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
            }
            let _ = std::fs::remove_file(shadow_idx.with_extension("index.lock"));
            let mut add_cmd = Command::new("git");
            add_cmd.arg("-C").arg(worktree_path);
            apply_excludes_arg(&mut add_cmd, excludes.as_ref().map(|e| e.path()));
            let add_out = add_cmd
                .env("GIT_INDEX_FILE", &shadow_idx)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .args(["add", "-A"])
                .output()
                .await
                .context("shadow git add -A failed")?;
            if add_out.status.success() {
                added_ok = true;
                break;
            }
            last_err = format!(
                "attempt {}: {}",
                attempt + 1,
                String::from_utf8_lossy(&add_out.stderr).trim()
            );
        }
        if !added_ok {
            bail!("shadow git add -A failed after retries: {last_err}");
        }

        let write_tree = Command::new("git")
            .arg("-C")
            .arg(worktree_path)
            .env("GIT_INDEX_FILE", &shadow_idx)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .arg("write-tree")
            .output()
            .await
            .context("shadow git write-tree failed")?;
        if !write_tree.status.success() {
            bail!(
                "shadow git write-tree failed: {}",
                String::from_utf8_lossy(&write_tree.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&write_tree.stdout).trim().to_string())
    }

    /// Lists all added, modified, and deleted paths between `from_tree` and `to_tree`
    /// without argv pathspecs (`GIT_LITERAL_PATHSPECS=1`).
    pub async fn changed_paths_between_trees(
        &self,
        worktree_path: &Path,
        from_tree: &str,
        to_tree: &str,
    ) -> Result<Vec<(TreeChangeKind, String)>> {
        if from_tree == to_tree {
            return Ok(Vec::new());
        }
        let out = Command::new("git")
            .arg("-C")
            .arg(worktree_path)
            .env("GIT_LITERAL_PATHSPECS", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args([
                "diff-tree",
                "-r",
                "--name-status",
                "--no-renames",
                "-z",
                from_tree,
                to_tree,
            ])
            .output()
            .await
            .context("failed running git diff-tree")?;
        if !out.status.success() {
            bail!(
                "git diff-tree failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let mut changes = Vec::new();
        let mut iter = out.stdout.split(|&b| b == 0).filter(|s| !s.is_empty());
        while let Some(status_bytes) = iter.next() {
            let Some(path_bytes) = iter.next() else {
                break;
            };
            let status = String::from_utf8_lossy(status_bytes);
            let path = normalize_rel_path(&String::from_utf8_lossy(path_bytes));
            if path.is_empty() {
                continue;
            }
            let kind = match status.chars().next() {
                Some('A') => TreeChangeKind::Added,
                Some('D') => TreeChangeKind::Deleted,
                _ => TreeChangeKind::Modified,
            };
            changes.push((kind, path));
        }
        Ok(changes)
    }

    /// Computes a per-turn diff restricted strictly to `owned_paths` (and excluding
    /// `ignore_paths` / `.gitignore`), without passing unbounded path lists on argv.
    pub async fn diff_trees_for_paths(
        &self,
        worktree_path: &Path,
        from_tree: &str,
        to_tree: &str,
        base_commit: Option<String>,
        owned_paths: &[String],
        ignore_paths: &[String],
    ) -> Result<TurnDiff> {
        if from_tree == to_tree || owned_paths.is_empty() {
            return Ok(TurnDiff {
                unified_diff: String::new(),
                files: Vec::new(),
                total_additions: 0,
                total_deletions: 0,
                worktree_path: worktree_path.to_path_buf(),
                base_commit,
            });
        }

        let owned_set: HashSet<String> = owned_paths
            .iter()
            .map(|p| normalize_rel_path(p))
            .filter(|p| !p.is_empty())
            .collect();

        let (all_files, _, _) = self
            .diff_numstat_trees(worktree_path, from_tree, to_tree)
            .await?;
        if all_files.is_empty() {
            return Ok(TurnDiff {
                unified_diff: String::new(),
                files: Vec::new(),
                total_additions: 0,
                total_deletions: 0,
                worktree_path: worktree_path.to_path_buf(),
                base_commit,
            });
        }

        let all_paths: Vec<String> = all_files.iter().map(|f| f.path.clone()).collect();
        let mut excluded = self.check_ignored_paths(&all_paths).await;
        for p in &all_paths {
            let norm = normalize_rel_path(p);
            if !owned_set.contains(&norm)
                || classify_path(&norm, &[], ignore_paths) == PathPolicyStatus::Ignored
            {
                excluded.insert(p.clone());
            }
        }

        let kept_files: Vec<DiffFileStat> = all_files
            .into_iter()
            .filter(|f| !excluded.contains(&f.path))
            .collect();
        if kept_files.is_empty() {
            return Ok(TurnDiff {
                unified_diff: String::new(),
                files: Vec::new(),
                total_additions: 0,
                total_deletions: 0,
                worktree_path: worktree_path.to_path_buf(),
                base_commit,
            });
        }

        let total_additions: u64 = kept_files.iter().map(|f| f.additions).sum();
        let total_deletions: u64 = kept_files.iter().map(|f| f.deletions).sum();

        let raw = self
            .diff_patch_trees(worktree_path, from_tree, to_tree, None)
            .await?;
        let unified_diff = if excluded.is_empty() {
            raw
        } else {
            filter_unified_diff(&raw, &excluded)
        };

        Ok(TurnDiff {
            unified_diff,
            files: kept_files,
            total_additions,
            total_deletions,
            worktree_path: worktree_path.to_path_buf(),
            base_commit,
        })
    }

    /// Advances `canonical_tree` strictly for `owned_paths` from `disk_tree` using an isolated
    /// temporary index (`.tmp-canon-{uuid}`, never touching `.git/index` or the shadow index).
    ///
    /// Emits mode-0 removals before additions to handle file<->directory (`D/F`) transitions
    /// within `owned_paths`, and isolates cross-lease `D/F` collisions into `df_conflicts`.
    pub async fn advance_canonical_tree(
        &self,
        worktree_path: &Path,
        canonical_tree: &str,
        disk_tree: &str,
        owned_paths: &[String],
    ) -> Result<CanonicalAdvanceOutcome> {
        if canonical_tree == disk_tree || owned_paths.is_empty() {
            return Ok(CanonicalAdvanceOutcome {
                new_tree: canonical_tree.to_string(),
                df_conflicts: Vec::new(),
            });
        }

        let canon_entries = ls_tree_map(worktree_path, canonical_tree).await?;
        let disk_entries = ls_tree_map(worktree_path, disk_tree).await?;

        let owned_norm: Vec<String> = owned_paths
            .iter()
            .map(|p| normalize_rel_path(p))
            .filter(|p| !p.is_empty())
            .collect();
        let owned_set: HashSet<String> = owned_norm.iter().cloned().collect();

        let mut removals: HashSet<String> = HashSet::new();
        let mut additions: Vec<(String, String, String)> = Vec::new(); // (mode, oid, path)
        let mut df_conflicts: Vec<String> = Vec::new();

        for path in &owned_norm {
            if let Some((mode, oid)) = disk_entries.get(path) {
                // Check for file<->directory conflicts against existing entries in `canon_entries`.
                let prefix_slash = format!("{path}/");
                let mut cross_conflict = false;
                let mut same_lease_df_removals = Vec::new();

                for canon_path in canon_entries.keys() {
                    if canon_path == path {
                        continue;
                    }
                    let is_ancestor = path
                        .strip_prefix(canon_path.as_str())
                        .is_some_and(|rest| rest.starts_with('/'));
                    let is_descendant = canon_path.starts_with(&prefix_slash);
                    if is_ancestor || is_descendant {
                        if owned_set.contains(canon_path) {
                            same_lease_df_removals.push(canon_path.clone());
                        } else {
                            cross_conflict = true;
                            break;
                        }
                    }
                }

                if cross_conflict {
                    df_conflicts.push(path.clone());
                    continue;
                }
                for rem in same_lease_df_removals {
                    removals.insert(rem);
                }
                additions.push((mode.clone(), oid.clone(), path.clone()));
            } else if canon_entries.contains_key(path) {
                removals.insert(path.clone());
            }
        }

        if removals.is_empty() && additions.is_empty() {
            return Ok(CanonicalAdvanceOutcome {
                new_tree: canonical_tree.to_string(),
                df_conflicts,
            });
        }

        let abs_wt_dir = self.abs_worktrees_dir()?;
        std::fs::create_dir_all(&abs_wt_dir)?;
        let tmp_idx = abs_wt_dir.join(format!(".tmp-canon-{}", Uuid::new_v4()));
        let res = async {
            let rt = Command::new("git")
                .arg("-C")
                .arg(worktree_path)
                .env("GIT_INDEX_FILE", &tmp_idx)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .args(["read-tree", canonical_tree])
                .output()
                .await
                .context("failed reading canonical_tree into temp index")?;
            if !rt.status.success() {
                bail!(
                    "git read-tree canonical_tree failed: {}",
                    String::from_utf8_lossy(&rt.stderr).trim()
                );
            }

            let mut index_info = Vec::new();
            let mut sorted_removals: Vec<String> = removals.into_iter().collect();
            sorted_removals.sort();
            for rem in sorted_removals {
                index_info.extend_from_slice(
                    format!("0 0000000000000000000000000000000000000000\t{rem}\0").as_bytes(),
                );
            }
            for (mode, oid, path) in additions {
                index_info.extend_from_slice(format!("{mode} {oid}\t{path}\0").as_bytes());
            }

            run_git_stdin_z(
                worktree_path,
                Some(&tmp_idx),
                &["update-index", "-z", "--index-info"],
                &index_info,
            )
            .await?;

            let wt_out = Command::new("git")
                .arg("-C")
                .arg(worktree_path)
                .env("GIT_INDEX_FILE", &tmp_idx)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .arg("write-tree")
                .output()
                .await
                .context("failed writing updated canonical_tree")?;
            if !wt_out.status.success() {
                bail!(
                    "git write-tree canonical_tree failed: {}",
                    String::from_utf8_lossy(&wt_out.stderr).trim()
                );
            }
            Ok(String::from_utf8_lossy(&wt_out.stdout).trim().to_string())
        }
        .await;
        let _ = std::fs::remove_file(&tmp_idx);
        Ok(CanonicalAdvanceOutcome {
            new_tree: res?,
            df_conflicts,
        })
    }

    /// Computes the raw-bytes SHA-256 hex digest of a worktree-contained regular file
    /// (`None` if absent or not a regular non-symlink file).
    pub fn sha256_worktree_file(worktree_path: &Path, rel_path: &str) -> Option<String> {
        let clean = resolve_contained_rel_path(worktree_path, Path::new(rel_path)).ok()?;
        let full = worktree_path.join(clean);
        let meta = std::fs::symlink_metadata(&full).ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        let bytes = std::fs::read(&full).ok()?;
        let mut h = Sha256::new();
        h.update(&bytes);
        Some(hex::encode(h.finalize()))
    }

    /// Surgically restores positively attributed `paths` back to `target_tree` while:
    /// 1. Enforcing `SEC-6` managed-worktree & component-by-component non-symlink containment;
    /// 2. Failing closed (`skipped_external_edits`) when any path lacks a recorded post-edit entry
    ///    in `expected_sha256` or has been replaced on disk by a directory / symlink;
    /// 3. Pre-fetching target git blobs first and performing the SHA-256 revalidation immediately
    ///    before backing up bytes via `backup_blob` and atomically renaming (or deleting) the file.
    pub async fn restore_attributed_paths<F>(
        &self,
        worktree_path: &Path,
        target_tree: &str,
        paths: &[String],
        expected_sha256: &HashMap<String, Option<String>>,
        mut backup_blob: F,
    ) -> Result<AttributedRestoreOutcome>
    where
        F: FnMut(&str, &[u8]) -> Option<String>,
    {
        let sha = target_tree.trim();
        if sha.len() < 7 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("invalid git tree SHA `{target_tree}`");
        }
        let abs_wt_dir = self.abs_worktrees_dir()?.canonicalize()?;
        let canon_wt = worktree_path.canonicalize()?;
        if !canon_wt.starts_with(&abs_wt_dir) || canon_wt == abs_wt_dir {
            bail!(
                "refusing restore_attributed_paths outside managed worktrees directory: {}",
                canon_wt.display()
            );
        }
        if paths.is_empty() {
            return Ok(AttributedRestoreOutcome::default());
        }

        let target_entries = ls_tree_map(&canon_wt, sha).await?;
        let mut outcome = AttributedRestoreOutcome::default();
        let mut to_checkout: Vec<(String, String, String, Option<String>)> = Vec::new();
        let mut to_delete: Vec<(String, Option<String>)> = Vec::new();

        for raw in paths {
            let Ok(clean_rel) = resolve_contained_rel_path(&canon_wt, Path::new(raw)) else {
                outcome.skipped_external_edits.push(raw.clone());
                continue;
            };
            let Some(expected) = expected_sha256.get(&clean_rel) else {
                // Fail-closed (`#906`): never restore a path without recorded attribution state.
                outcome.skipped_external_edits.push(clean_rel);
                continue;
            };
            if let Some((mode, oid)) = target_entries.get(&clean_rel) {
                if mode == "120000" || mode == "160000" {
                    outcome.skipped_external_edits.push(clean_rel);
                    continue;
                }
                to_checkout.push((clean_rel, mode.clone(), oid.clone(), expected.clone()));
            } else {
                to_delete.push((clean_rel, expected.clone()));
            }
        }

        let inspect_disk_entry = |full: &Path| -> std::result::Result<Option<(Vec<u8>, String)>, ()> {
            match std::fs::symlink_metadata(full) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(_) => Err(()),
                Ok(meta) => {
                    if !meta.file_type().is_file() {
                        return Err(());
                    }
                    let bytes = std::fs::read(full).map_err(|_| ())?;
                    let mut h = Sha256::new();
                    h.update(&bytes);
                    let digest = hex::encode(h.finalize());
                    Ok(Some((bytes, digest)))
                }
            }
        };

        for (clean_rel, mode, oid, expected) in to_checkout {
            let blob_out = Command::new("git")
                .arg("-C")
                .arg(&canon_wt)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .args(["cat-file", "blob", &oid])
                .output()
                .await
                .with_context(|| format!("failed reading target blob {oid} for `{clean_rel}`"))?;
            if !blob_out.status.success() {
                bail!(
                    "git cat-file blob {oid} failed: {}",
                    String::from_utf8_lossy(&blob_out.stderr).trim()
                );
            }
            if resolve_contained_rel_path(&canon_wt, Path::new(&clean_rel)).is_err() {
                outcome.skipped_external_edits.push(clean_rel);
                continue;
            }
            let full = canon_wt.join(&clean_rel);
            let Ok(disk_state) = inspect_disk_entry(&full) else {
                outcome.skipped_external_edits.push(clean_rel);
                continue;
            };
            let current_digest = disk_state.as_ref().map(|(_, d)| d.clone());
            if current_digest != expected {
                outcome.skipped_external_edits.push(clean_rel);
                continue;
            }
            if let Some((ref bytes, _)) = disk_state {
                if let Some(blob_id) = backup_blob(&clean_rel, bytes) {
                    outcome.backed_up_blobs.insert(clean_rel.clone(), blob_id);
                }
            }
            let Some(parent) = full.parent() else {
                outcome.skipped_external_edits.push(clean_rel);
                continue;
            };
            if !parent.exists() {
                std::fs::create_dir_all(parent)?;
                if resolve_contained_rel_path(&canon_wt, Path::new(&clean_rel)).is_err() {
                    outcome.skipped_external_edits.push(clean_rel);
                    continue;
                }
            }
            let tmp_file = parent.join(format!(".args0-restore-{}.tmp", Uuid::new_v4()));
            std::fs::write(&tmp_file, &blob_out.stdout)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let perm_mode = if mode == "100755" { 0o755 } else { 0o644 };
                let _ = std::fs::set_permissions(
                    &tmp_file,
                    std::fs::Permissions::from_mode(perm_mode),
                );
            }
            let mut renamed = false;
            for backoff_ms in [0_u64, 25, 50, 100, 200] {
                if backoff_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                    if resolve_contained_rel_path(&canon_wt, Path::new(&clean_rel)).is_err() {
                        break;
                    }
                    let Ok(recheck) = inspect_disk_entry(&full) else {
                        break;
                    };
                    if recheck.as_ref().map(|(_, d)| d.clone()) != expected {
                        break;
                    }
                }
                if std::fs::rename(&tmp_file, &full).is_ok() {
                    renamed = true;
                    break;
                }
            }
            let _ = std::fs::remove_file(&tmp_file);
            if renamed {
                outcome.restored_paths.push(clean_rel);
            } else {
                outcome.skipped_external_edits.push(clean_rel);
            }
        }

        for (rel, expected) in to_delete {
            if resolve_contained_rel_path(&canon_wt, Path::new(&rel)).is_err() {
                outcome.skipped_external_edits.push(rel);
                continue;
            }
            let full = canon_wt.join(&rel);
            let Ok(disk_state) = inspect_disk_entry(&full) else {
                // Directories, symlinks, or unreadable entries are explicitly skipped rather than dropped (`#906`).
                outcome.skipped_external_edits.push(rel);
                continue;
            };
            let current_digest = disk_state.as_ref().map(|(_, d)| d.clone());
            if current_digest != expected {
                outcome.skipped_external_edits.push(rel);
                continue;
            }
            if let Some((bytes, _)) = disk_state {
                if let Some(blob_id) = backup_blob(&rel, &bytes) {
                    outcome.backed_up_blobs.insert(rel.clone(), blob_id);
                }
                let mut removed = false;
                for backoff_ms in [0_u64, 25, 50, 100, 200] {
                    if backoff_ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                        let Ok(recheck) = inspect_disk_entry(&full) else {
                            break;
                        };
                        if recheck.as_ref().map(|(_, d)| d.clone()) != expected {
                            break;
                        }
                    }
                    if std::fs::remove_file(&full).is_ok() || !full.exists() {
                        removed = true;
                        break;
                    }
                }
                if removed {
                    let mut cur_parent = full.parent();
                    while let Some(dir) = cur_parent {
                        if dir == canon_wt || !dir.starts_with(&canon_wt) {
                            break;
                        }
                        if std::fs::remove_dir(dir).is_err() {
                            break;
                        }
                        cur_parent = dir.parent();
                    }
                    outcome.restored_paths.push(rel);
                } else {
                    outcome.skipped_external_edits.push(rel);
                }
            } else {
                outcome.restored_paths.push(rel);
            }
        }

        Ok(outcome)
    }

    /// Safely restores a managed worktree back to a previously snapshotted `tree_sha`
    /// while preserving gitignored caches and enforcing `SEC-6` worktree-dir containment.
    pub async fn restore_tree(&self, worktree_path: &Path, tree_sha: &str) -> Result<()> {
        let sha = tree_sha.trim();
        if sha.len() < 7 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
            anyhow::bail!("invalid git tree SHA `{tree_sha}`");
        }
        let abs_wt_dir = self.abs_worktrees_dir()?.canonicalize().with_context(|| {
            format!(
                "failed canonicalizing worktrees dir {}",
                self.worktrees_dir.display()
            )
        })?;
        let canon_wt = worktree_path.canonicalize().with_context(|| {
            format!(
                "failed canonicalizing worktree path {}",
                worktree_path.display()
            )
        })?;
        if !canon_wt.starts_with(&abs_wt_dir) || canon_wt == abs_wt_dir {
            anyhow::bail!(
                "refusing restore_tree outside managed worktrees directory: {}",
                canon_wt.display()
            );
        }

        let read_tree = Command::new("git")
            .arg("-C")
            .arg(&canon_wt)
            .args(["read-tree", "--reset", "-u", sha])
            .output()
            .await
            .context("failed running git read-tree --reset -u")?;
        if !read_tree.status.success() {
            anyhow::bail!(
                "git read-tree --reset -u failed: {}",
                String::from_utf8_lossy(&read_tree.stderr)
            );
        }

        let clean = Command::new("git")
            .arg("-C")
            .arg(&canon_wt)
            .args(["clean", "-fd"])
            .output()
            .await
            .context("failed running git clean -fd")?;
        if !clean.status.success() {
            anyhow::bail!(
                "git clean -fd failed: {}",
                String::from_utf8_lossy(&clean.stderr)
            );
        }

        let has_head = Command::new("git")
            .arg("-C")
            .arg(&canon_wt)
            .args(["rev-parse", "--verify", "HEAD"])
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false);
        if has_head {
            let reset = Command::new("git")
                .arg("-C")
                .arg(&canon_wt)
                .args(["reset", "--mixed", "HEAD"])
                .output()
                .await
                .context("failed running git reset --mixed HEAD")?;
            if !reset.status.success() {
                anyhow::bail!(
                    "git reset --mixed HEAD failed: {}",
                    String::from_utf8_lossy(&reset.stderr)
                );
            }
        }
        Ok(())
    }

    async fn diff_numstat_trees(
        &self,
        worktree_path: &Path,
        from_tree: &str,
        to_tree: &str,
    ) -> Result<(Vec<DiffFileStat>, u64, u64)> {
        let numstat_out = Command::new("git")
            .arg("-C")
            .arg(worktree_path)
            .args(["diff", "--numstat", "-z", "--no-ext-diff", from_tree, to_tree])
            .output()
            .await
            .context("failed running git diff --numstat")?;
        if !numstat_out.status.success() {
            anyhow::bail!(
                "git diff --numstat failed: {}",
                String::from_utf8_lossy(&numstat_out.stderr)
            );
        }
        Ok(parse_numstat_z(&numstat_out.stdout))
    }

    async fn diff_patch_trees(
        &self,
        worktree_path: &Path,
        from_tree: &str,
        to_tree: &str,
        only_paths: Option<&[String]>,
    ) -> Result<String> {
        let mut cmd = Command::new("git");
        if only_paths.is_some() {
            cmd.arg("--literal-pathspecs");
        }
        cmd.arg("-C")
            .arg(worktree_path)
            .args(["diff", "--no-color", "--no-ext-diff", from_tree, to_tree]);
        if let Some(paths) = only_paths {
            cmd.arg("--");
            for p in paths {
                cmd.arg(p);
            }
        }
        let diff_out = cmd.output().await.context("failed running git diff")?;
        if !diff_out.status.success() {
            anyhow::bail!(
                "git diff failed: {}",
                String::from_utf8_lossy(&diff_out.stderr)
            );
        }
        Ok(String::from_utf8_lossy(&diff_out.stdout).into_owned())
    }

    /// Computes a structured per-turn diff between two snapshots `from_tree` and `to_tree`.
    pub async fn diff_trees(
        &self,
        worktree_path: &Path,
        from_tree: &str,
        to_tree: &str,
        base_commit: Option<String>,
    ) -> Result<TurnDiff> {
        if from_tree == to_tree {
            return Ok(TurnDiff {
                unified_diff: String::new(),
                files: Vec::new(),
                total_additions: 0,
                total_deletions: 0,
                worktree_path: worktree_path.to_path_buf(),
                base_commit,
            });
        }

        let unified_diff = self
            .diff_patch_trees(worktree_path, from_tree, to_tree, None)
            .await?;
        let (files, total_additions, total_deletions) = self
            .diff_numstat_trees(worktree_path, from_tree, to_tree)
            .await?;

        Ok(TurnDiff {
            unified_diff,
            files,
            total_additions,
            total_deletions,
            worktree_path: worktree_path.to_path_buf(),
            base_commit,
        })
    }

    /// Computes a per-turn diff excluding both `ignore_paths` and `.gitignore`-matched paths.
    pub async fn diff_trees_filtered(
        &self,
        worktree_path: &Path,
        from_tree: &str,
        to_tree: &str,
        base_commit: Option<String>,
        ignore_paths: &[String],
    ) -> Result<TurnDiff> {
        if from_tree == to_tree {
            return Ok(TurnDiff {
                unified_diff: String::new(),
                files: Vec::new(),
                total_additions: 0,
                total_deletions: 0,
                worktree_path: worktree_path.to_path_buf(),
                base_commit,
            });
        }

        let (all_files, _, _) = self
            .diff_numstat_trees(worktree_path, from_tree, to_tree)
            .await?;
        if all_files.is_empty() {
            return Ok(TurnDiff {
                unified_diff: String::new(),
                files: Vec::new(),
                total_additions: 0,
                total_deletions: 0,
                worktree_path: worktree_path.to_path_buf(),
                base_commit,
            });
        }

        let all_paths: Vec<String> = all_files.iter().map(|f| f.path.clone()).collect();
        let mut excluded = self.check_ignored_paths(&all_paths).await;
        for p in &all_paths {
            if classify_path(p, &[], ignore_paths) == PathPolicyStatus::Ignored {
                excluded.insert(p.clone());
            }
        }

        let kept_files: Vec<DiffFileStat> = all_files
            .into_iter()
            .filter(|f| !excluded.contains(&f.path))
            .collect();
        if kept_files.is_empty() {
            return Ok(TurnDiff {
                unified_diff: String::new(),
                files: Vec::new(),
                total_additions: 0,
                total_deletions: 0,
                worktree_path: worktree_path.to_path_buf(),
                base_commit,
            });
        }

        let total_additions: u64 = kept_files.iter().map(|f| f.additions).sum();
        let total_deletions: u64 = kept_files.iter().map(|f| f.deletions).sum();

        let unified_diff = if !excluded.is_empty() && kept_files.len() <= 500 {
            let kept_paths: Vec<String> = kept_files.iter().map(|f| f.path.clone()).collect();
            self.diff_patch_trees(worktree_path, from_tree, to_tree, Some(&kept_paths))
                .await?
        } else {
            let raw = self
                .diff_patch_trees(worktree_path, from_tree, to_tree, None)
                .await?;
            if excluded.is_empty() {
                raw
            } else {
                filter_unified_diff(&raw, &excluded)
            }
        };

        Ok(TurnDiff {
            unified_diff,
            files: kept_files,
            total_additions,
            total_deletions,
            worktree_path: worktree_path.to_path_buf(),
            base_commit,
        })
    }

    pub async fn cleanup_worktree(&self, worktree_path: &Path) -> Result<()> {
        if worktree_path == self.repo_root {
            return Ok(());
        }
        if let Some(slug) = worktree_path.file_name().and_then(|s| s.to_str()) {
            self.invalidate_shadow_index(slug);
        }
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(worktree_path)
            .output()
            .await;
        if worktree_path.exists() {
            let _ = std::fs::remove_dir_all(worktree_path);
        }
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "prune"])
            .output()
            .await;
        Ok(())
    }

    fn scratch_owner_path(&self, scratch_slug: &str) -> PathBuf {
        self.worktrees_dir
            .join(".scratch-owners")
            .join(scratch_path_component(scratch_slug))
    }

    /// Records which conversation/role owns a scratch snapshot so cleanup can verify
    /// ownership exactly instead of inferring it from the slug.
    pub fn record_scratch_owner(&self, scratch_slug: &str, conversation_id: &str, role_name: &str) -> Result<()> {
        self.write_scratch_owner(scratch_slug, conversation_id, role_name, None)
    }

    pub fn record_scratch_owner_with_generation(
        &self, scratch_slug: &str, owner: &str, role_name: &str, generation: u64,
    ) -> Result<()> {
        self.write_scratch_owner(scratch_slug, owner, role_name, Some(generation))
    }

    pub fn scratch_owner_generation(&self, scratch_slug: &str) -> Option<u64> {
        std::fs::read_to_string(self.scratch_owner_path(scratch_slug)).ok()?.lines().nth(2)?.parse().ok()
    }

    fn write_scratch_owner(
        &self, scratch_slug: &str, conversation_id: &str, role_name: &str, generation: Option<u64>,
    ) -> Result<()> {
        let path = self.scratch_owner_path(scratch_slug);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut data = format!("{conversation_id}\n{role_name}\n");
        if let Some(generation) = generation {
            data.push_str(&format!("{generation}\n"));
        }
        std::fs::write(&path, data)?;
        Ok(())
    }

    /// `(conversation_id, role_name)` recorded for a scratch snapshot, if any.
    pub fn scratch_owner(&self, scratch_slug: &str) -> Option<(String, String)> {
        let raw = std::fs::read_to_string(self.scratch_owner_path(scratch_slug)).ok()?;
        let mut lines = raw.lines();
        let conv = lines.next()?.to_string();
        let role = lines.next().unwrap_or_default().to_string();
        Some((conv, role))
    }

    pub fn clear_scratch_owner(&self, scratch_slug: &str) {
        let _ = std::fs::remove_file(self.scratch_owner_path(scratch_slug));
    }

    pub fn list_scratch_worktree_slugs(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.worktrees_dir.is_dir() {
            return out;
        }
        let Ok(entries) = std::fs::read_dir(&self.worktrees_dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let slug = entry.file_name().to_string_lossy().into_owned();
            if is_scratch_slug(&slug) && path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                out.push(slug);
            }
        }
        out.sort();
        out
    }

    pub async fn list_worktrees(&self) -> Result<Vec<WorktreeInfo>> {
        let mut out = Vec::new();
        if !self.worktrees_dir.is_dir() {
            return Ok(out);
        }
        let Ok(entries) = std::fs::read_dir(&self.worktrees_dir) else {
            return Ok(out);
        };
        let repo_head = self.head_commit().await;
        for entry in entries.flatten() {
            let path = entry.path();
            let slug = entry.file_name().to_string_lossy().into_owned();
            if slug.starts_with('.')
                || is_scratch_slug(&slug)
                || !path.is_dir()
                || !path.join(".git").exists()
            {
                continue;
            }
            let head = Command::new("git")
                .arg("-C")
                .arg(&path)
                .args(["rev-parse", "--short", "HEAD"])
                .output()
                .await
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());

            let branch = git_branch_in(&path).await;
            let is_detached = branch.as_deref() == Some("HEAD");

            let dirty_files = self
                .porcelain_status_in(&path)
                .await
                .map(|v| v.len())
                .unwrap_or(0);

            let (behind_repo_head, ahead_of_repo_head) = if slug != "workspace-repo" {
                if let Some(ref rh) = repo_head {
                    rev_list_counts(&path, rh).await
                } else {
                    (0, 0)
                }
            } else {
                (0, 0)
            };

            out.push(WorktreeInfo {
                slug,
                path: path.to_string_lossy().into_owned(),
                branch,
                head,
                dirty_files,
                ahead_of_repo_head,
                behind_repo_head,
                is_detached,
            });
        }
        out.sort_by(|a, b| a.slug.cmp(&b.slug));
        Ok(out)
    }

    pub async fn repo_status(&self) -> Result<RepoStatusInfo> {
        let is_git = self.has_valid_head().await;
        if !is_git {
            return Ok(RepoStatusInfo {
                is_git: false,
                branch: None,
                head: None,
                head_short: None,
                is_detached: false,
                is_clean: false,
                dirty_files: 0,
                has_origin: false,
                has_main_branch: false,
                origin_main_ahead: None,
                origin_main_behind: None,
            });
        }
        let branch = git_branch_in(&self.repo_root).await;
        let is_detached = branch.as_deref() == Some("HEAD");
        let head = head_commit_in(&self.repo_root).await;
        let head_short = head.as_deref().map(|h| h.chars().take(8).collect());
        let dirty_files = porcelain_status_with_excludes(&self.repo_root, None)
            .await
            .map(|v| v.len())
            .unwrap_or(0);
        let has_origin = git_has_remote(&self.repo_root, "origin").await;
        let has_main_branch = git_ref_sha(&self.repo_root, "refs/heads/main")
            .await
            .is_some();
        let (origin_main_behind, origin_main_ahead) = if has_origin
            && has_main_branch
            && git_ref_sha(&self.repo_root, "refs/remotes/origin/main")
                .await
                .is_some()
        {
            match rev_list_counts_between(
                &self.repo_root,
                "refs/remotes/origin/main",
                "refs/heads/main",
            )
            .await
            {
                Some((behind, ahead)) => (Some(behind), Some(ahead)),
                None => (None, None),
            }
        } else {
            (None, None)
        };
        Ok(RepoStatusInfo {
            is_git: true,
            branch,
            head,
            head_short,
            is_detached,
            is_clean: dirty_files == 0,
            dirty_files,
            has_origin,
            has_main_branch,
            origin_main_ahead,
            origin_main_behind,
        })
    }

    /// Pushes local `refs/heads/main` to `origin/main` without forcing.
    pub async fn push_origin_main(&self) -> Result<PushResult> {
        let _guard = self
            .push_lock
            .try_lock()
            .map_err(|_| anyhow::anyhow!("CONFLICT: a push to origin/main is already in progress"))?;
        if !self.has_valid_head().await {
            bail!("target repository is not a git repository with commits");
        }
        if !git_has_remote(&self.repo_root, "origin").await {
            bail!("no `origin` remote configured in target repository");
        }
        let commit_sha = git_ref_sha(&self.repo_root, "refs/heads/main")
            .await
            .context("local branch `main` does not exist in target repository")?;
        let commit_short = commit_sha.chars().take(8).collect();

        let child = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["push", "origin", "refs/heads/main:refs/heads/main"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_MESSAGES", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("failed to run git push origin main")?;

        let output = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            child.wait_with_output(),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "git push origin main timed out after 60s (check credentials or network)"
            )
        })?
        .context("failed waiting for git push origin main")?;

        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        // git writes normal push progress and status lines to stderr.
        let summary = if !stderr.is_empty() { stderr } else { stdout };

        if !output.status.success() {
            let lower = summary.to_ascii_lowercase();
            if lower.contains("non-fast-forward")
                || lower.contains("fetch first")
                || lower.contains("[rejected]")
                || lower.contains("cannot lock ref")
            {
                bail!("CONFLICT: git push origin main rejected: {summary}");
            }
            bail!("git push origin main failed: {summary}");
        }

        let up_to_date = summary.contains("Everything up-to-date");
        Ok(PushResult {
            remote: "origin".to_string(),
            branch: "main".to_string(),
            commit_sha,
            commit_short,
            up_to_date,
            summary,
        })
    }

    /// Branches agents must never commit to through the MCP `git_commit` tool: the target
    /// repository's checked-out branch, its `origin/HEAD` default branch, and `main`/`master`.
    pub async fn protected_branches(&self) -> Vec<String> {
        let mut out = vec!["main".to_string(), "master".to_string()];
        if let Some(b) = git_branch_in(&self.repo_root).await {
            if b != "HEAD" && !out.contains(&b) {
                out.push(b);
            }
        }
        let origin_head = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"])
            .output()
            .await;
        if let Ok(o) = origin_head {
            if o.status.success() {
                let full = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if let Some(b) = full.strip_prefix("origin/").filter(|b| !b.is_empty()) {
                    if !out.iter().any(|p| p == b) {
                        out.push(b.to_string());
                    }
                }
            }
        }
        out
    }

    /// Refuses agent commits when worktree `slug` is checked out on a protected branch.
    /// Returns its current branch (`HEAD` when detached; `commit_worktree` then creates
    /// `args0/<slug>`).
    pub async fn ensure_agent_commit_target(&self, slug: &str) -> Result<String> {
        let wt_path = self.resolve_worktree_path(slug)?;
        if !wt_path.join(".git").exists() {
            bail!("worktree `{slug}` is not a git repository");
        }
        let branch = git_branch_in(&wt_path)
            .await
            .with_context(|| format!("failed reading branch of worktree `{slug}`"))?;
        if branch != "HEAD" && self.protected_branches().await.contains(&branch) {
            bail!(
                "refusing to commit: worktree `{slug}` is on protected target branch `{branch}`; agents may only commit to worktree branches such as `args0/{slug}`"
            );
        }
        Ok(branch)
    }

    pub async fn worktree_status(
        &self,
        slug: &str,
        allowed_paths: &[String],
        ignore_paths: &[String],
    ) -> Result<WorktreeStatusDetail> {
        let wt_path = self.resolve_worktree_path(slug)?;
        let repo_status = self.repo_status().await?;
        let is_git = wt_path.join(".git").exists();
        if !is_git {
            return Ok(WorktreeStatusDetail {
                slug: slug.to_string(),
                path: wt_path.to_string_lossy().into_owned(),
                is_git: false,
                branch: None,
                head: None,
                head_short: None,
                is_detached: false,
                dirty_files: 0,
                files: Vec::new(),
                unified_diff: String::new(),
                unified_diff_truncated: false,
                unified_diff_total_bytes: 0,
                total_additions: 0,
                total_deletions: 0,
                ahead_of_repo_head: 0,
                behind_repo_head: 0,
                can_fast_forward: false,
                ahead_commits: Vec::new(),
                committed_diff: String::new(),
                committed_diff_truncated: false,
                committed_diff_total_bytes: 0,
                committed_files: Vec::new(),
                repo_status,
            });
        }

        let branch = git_branch_in(&wt_path).await;
        let is_detached = branch.as_deref() == Some("HEAD");
        let head = head_commit_in(&wt_path).await;
        let head_short = head.as_deref().map(|h| h.chars().take(8).collect());
        let status_entries = self.porcelain_status_in(&wt_path).await?;

        let mut ignored_set = HashSet::new();
        for (_, rel_path) in &status_entries {
            let norm = normalize_rel_path(rel_path);
            if classify_path(&norm, allowed_paths, ignore_paths) == PathPolicyStatus::Ignored {
                ignored_set.insert(norm);
            }
        }

        let (
            unified_diff,
            unified_diff_truncated,
            unified_diff_total_bytes,
            stat_map,
            total_additions,
            total_deletions,
        ) = if !status_entries.is_empty() {
            let cur_tree = self.snapshot_tree(&wt_path).await?;
            let base_ref = head.as_deref().unwrap_or(EMPTY_TREE_SHA);
            let (numstat_files, total_additions, total_deletions) =
                self.diff_numstat_trees(&wt_path, base_ref, &cur_tree).await?;

            let mut map = HashMap::new();
            let mut kept_paths = Vec::new();
            for f in numstat_files {
                if !ignored_set.contains(&f.path) {
                    kept_paths.push(f.path.clone());
                }
                map.insert(f.path.clone(), f);
            }

            let raw_diff = if kept_paths.is_empty() {
                String::new()
            } else if !ignored_set.is_empty() && kept_paths.len() <= 500 {
                self.diff_patch_trees(&wt_path, base_ref, &cur_tree, Some(&kept_paths))
                    .await?
            } else {
                let raw = self
                    .diff_patch_trees(&wt_path, base_ref, &cur_tree, None)
                    .await?;
                if ignored_set.is_empty() {
                    raw
                } else {
                    filter_unified_diff(&raw, &ignored_set)
                }
            };

            let trunc = truncate_unified_diff(
                &raw_diff,
                DEFAULT_MAX_DIFF_BYTES,
                DEFAULT_MAX_SINGLE_FILE_DIFF_BYTES,
                None,
            );
            (
                trunc.unified_diff,
                trunc.truncated,
                trunc.total_bytes,
                map,
                total_additions,
                total_deletions,
            )
        } else {
            (String::new(), false, 0, HashMap::new(), 0, 0)
        };

        let mut files = Vec::with_capacity(status_entries.len());
        for (st, rel_path) in &status_entries {
            let norm = normalize_rel_path(rel_path);
            let stat = stat_map.get(&norm);
            files.push(WorktreeFileStatus {
                path: norm.clone(),
                status: st.clone(),
                additions: stat.map(|s| s.additions).unwrap_or(0),
                deletions: stat.map(|s| s.deletions).unwrap_or(0),
                binary: stat.map(|s| s.binary).unwrap_or(false),
                policy: classify_path(&norm, allowed_paths, ignore_paths),
            });
        }

        let mut ahead_of_repo_head = 0usize;
        let mut behind_repo_head = 0usize;
        let mut ahead_commits = Vec::new();
        let mut committed_diff = String::new();
        let mut committed_diff_truncated = false;
        let mut committed_diff_total_bytes = 0usize;
        let mut committed_files = Vec::new();
        if slug != "workspace-repo" {
            if let (Some(ref repo_head), Some(ref wt_head)) = (&repo_status.head, &head) {
                if repo_head != wt_head {
                    let (behind, ahead) = rev_list_counts(&wt_path, repo_head).await;
                    behind_repo_head = behind;
                    ahead_of_repo_head = ahead;
                    if ahead_of_repo_head > 0 {
                        if let Ok(num_out) = Command::new("git")
                            .arg("-C")
                            .arg(&wt_path)
                            .args([
                                "diff",
                                "--numstat",
                                "-z",
                                "--no-ext-diff",
                                &format!("{repo_head}...HEAD"),
                            ])
                            .output()
                            .await
                        {
                            if num_out.status.success() {
                                committed_files = parse_numstat_z(&num_out.stdout).0;
                            }
                        }
                        if let Ok(diff_out) = Command::new("git")
                            .arg("-C")
                            .arg(&wt_path)
                            .args([
                                "diff",
                                "--no-color",
                                "--no-ext-diff",
                                &format!("{repo_head}...HEAD"),
                            ])
                            .output()
                            .await
                        {
                            if diff_out.status.success() {
                                let raw_committed =
                                    String::from_utf8_lossy(&diff_out.stdout).into_owned();
                                let trunc = truncate_unified_diff(
                                    &raw_committed,
                                    DEFAULT_MAX_DIFF_BYTES,
                                    DEFAULT_MAX_SINGLE_FILE_DIFF_BYTES,
                                    None,
                                );
                                committed_diff = trunc.unified_diff;
                                committed_diff_truncated = trunc.truncated;
                                committed_diff_total_bytes = trunc.total_bytes;
                            }
                        }
                        ahead_commits = list_ahead_commits(&wt_path, repo_head, 50).await;
                    }
                }
            }
        }
        let can_fast_forward = slug != "workspace-repo"
            && repo_status.is_git
            && !repo_status.is_detached
            && behind_repo_head == 0
            && (ahead_of_repo_head > 0 || !files.is_empty());

        Ok(WorktreeStatusDetail {
            slug: slug.to_string(),
            path: wt_path.to_string_lossy().into_owned(),
            is_git: true,
            branch,
            head,
            head_short,
            is_detached,
            dirty_files: files.len(),
            files,
            unified_diff,
            unified_diff_truncated,
            unified_diff_total_bytes,
            total_additions,
            total_deletions,
            ahead_of_repo_head,
            behind_repo_head,
            can_fast_forward,
            ahead_commits,
            committed_diff,
            committed_diff_truncated,
            committed_diff_total_bytes,
            committed_files,
            repo_status,
        })
    }

    /// Fetches a single file's uncommitted or committed unified diff inside a worktree.
    pub async fn worktree_file_diff(
        &self,
        slug: &str,
        rel_path: &str,
        committed: bool,
        max_bytes: Option<usize>,
    ) -> Result<(String, bool, usize)> {
        let wt_path = self.resolve_worktree_path(slug)?;
        if !wt_path.join(".git").exists() {
            bail!("worktree `{slug}` is not a git repository");
        }
        let norm = normalize_rel_path(rel_path);
        if norm.is_empty()
            || norm.contains('\0')
            || Path::new(&norm).components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            bail!("invalid relative path `{rel_path}`");
        }

        let mut raw = String::new();
        if committed {
            if slug == "workspace-repo" {
                return Ok((String::new(), false, 0));
            }
            let Some(repo_head) = self.head_commit().await else {
                bail!("target repository has no HEAD commit");
            };
            let diff_out = Command::new("git")
                .arg("--literal-pathspecs")
                .arg("-C")
                .arg(&wt_path)
                .args([
                    "diff",
                    "--no-color",
                    "--no-ext-diff",
                    &format!("{repo_head}...HEAD"),
                    "--",
                    &norm,
                ])
                .output()
                .await
                .context("failed running git diff for committed file")?;
            if !diff_out.status.success() {
                bail!(
                    "git diff failed: {}",
                    String::from_utf8_lossy(&diff_out.stderr).trim()
                );
            }
            raw = String::from_utf8_lossy(&diff_out.stdout).into_owned();
        } else {
            if let Some(head) = head_commit_in(&wt_path).await {
                let diff_out = Command::new("git")
                    .arg("--literal-pathspecs")
                    .arg("-C")
                    .arg(&wt_path)
                    .args(["diff", "--no-color", "--no-ext-diff", &head, "--", &norm])
                    .output()
                    .await
                    .context("failed running git diff for worktree file")?;
                if diff_out.status.success() {
                    raw = String::from_utf8_lossy(&diff_out.stdout).into_owned();
                }
            }
            if raw.is_empty() {
                let candidate = wt_path.join(&norm);
                if candidate.is_file() {
                    if let (Ok(canon_wt), Ok(canon_file)) =
                        (wt_path.canonicalize(), candidate.canonicalize())
                    {
                        if canon_file.starts_with(&canon_wt) {
                            let no_idx = Command::new("git")
                                .arg("-C")
                                .arg(&wt_path)
                                .args([
                                    "diff",
                                    "--no-color",
                                    "--no-ext-diff",
                                    "--no-index",
                                    "--",
                                    "/dev/null",
                                    &norm,
                                ])
                                .output()
                                .await
                                .context("failed running git diff --no-index")?;
                            if matches!(no_idx.status.code(), Some(0) | Some(1)) {
                                raw = String::from_utf8_lossy(&no_idx.stdout).into_owned();
                            }
                        }
                    }
                }
            }
        }

        let total_bytes = raw.len();
        if let Some(limit) = max_bytes {
            if raw.len() > limit {
                let sliced = truncate_utf8_at_line(&raw, limit).to_string();
                return Ok((sliced, true, total_bytes));
            }
        }
        Ok((raw, false, total_bytes))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn commit_worktree(
        &self,
        slug: &str,
        message: &str,
        selected_files: &[String],
        branch_name: Option<&str>,
        allowed_paths: &[String],
        ignore_paths: &[String],
        allow_outside_allowed: bool,
    ) -> Result<CommitResult> {
        let clean_msg = message.trim();
        if clean_msg.is_empty() {
            bail!("commit message cannot be empty");
        }
        let wt_path = self.resolve_worktree_path(slug)?;
        if !wt_path.join(".git").exists() {
            bail!("worktree `{slug}` is not a git repository");
        }

        let excludes = self.extra_excludes_file(&wt_path).await;
        let approved_files = validate_and_select_files(
            &wt_path,
            excludes.as_ref().map(|e| e.path()),
            selected_files,
            allowed_paths,
            ignore_paths,
            allow_outside_allowed,
        )
        .await?;

        let cur_branch = git_branch_in(&wt_path).await;
        let target_branch = match branch_name.map(str::trim).filter(|s| !s.is_empty()) {
            Some(b) => b.to_string(),
            None if cur_branch.as_deref().is_some_and(|b| b != "HEAD") => {
                cur_branch.clone().unwrap()
            }
            None => format!("args0/{slug}"),
        };

        if cur_branch.as_deref() != Some(target_branch.as_str()) {
            ensure_worktree_on_branch(&wt_path, &target_branch).await?;
        }

        git_stage_files(&wt_path, &approved_files).await?;
        git_commit_with_identity_fallback(&wt_path, clean_msg).await?;

        let commit_sha = head_commit_in(&wt_path)
            .await
            .context("missing HEAD after commit")?;
        let commit_short = commit_sha.chars().take(8).collect();

        Ok(CommitResult {
            worktree: slug.to_string(),
            branch: target_branch,
            commit_sha,
            commit_short,
            files: approved_files,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn promote_worktree(
        &self,
        slug: &str,
        mode: PromoteMode,
        target_branch: Option<&str>,
        message: &str,
        selected_files: &[String],
        allowed_paths: &[String],
        ignore_paths: &[String],
        allow_outside_allowed: bool,
    ) -> Result<PromoteResult> {
        self.promote_worktree_with_options(
            slug,
            mode,
            target_branch,
            message,
            selected_files,
            allowed_paths,
            ignore_paths,
            allow_outside_allowed,
            PromoteOptions::default(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn promote_worktree_with_options(
        &self,
        slug: &str,
        mode: PromoteMode,
        target_branch: Option<&str>,
        message: &str,
        selected_files: &[String],
        allowed_paths: &[String],
        ignore_paths: &[String],
        allow_outside_allowed: bool,
        options: PromoteOptions,
    ) -> Result<PromoteResult> {
        let wt_path = self.resolve_worktree_path(slug)?;
        if !wt_path.join(".git").exists() {
            bail!("worktree `{slug}` is not a git repository");
        }

        let excludes = self.extra_excludes_file(&wt_path).await;
        let excludes_path = excludes.as_ref().map(|e| e.path());

        match mode {
            PromoteMode::Branch => {
                let status_entries = porcelain_status_with_excludes(&wt_path, excludes_path).await?;
                let has_eligible_dirty = status_entries.iter().any(|(_, p)| {
                    classify_path(p, allowed_paths, ignore_paths) != PathPolicyStatus::Ignored
                });
                if has_eligible_dirty || !selected_files.is_empty() {
                    let msg = if message.trim().is_empty() {
                        format!("args0: commit worktree {slug}")
                    } else {
                        message.trim().to_string()
                    };
                    let committed = self
                        .commit_worktree(
                            slug,
                            &msg,
                            selected_files,
                            target_branch,
                            allowed_paths,
                            ignore_paths,
                            allow_outside_allowed,
                        )
                        .await?;
                    return Ok(PromoteResult {
                        mode: PromoteMode::Branch,
                        worktree: slug.to_string(),
                        target_branch: committed.branch,
                        commit_sha: committed.commit_sha,
                        commit_short: committed.commit_short,
                        files: committed.files,
                        synced_to_head: false,
                        worktree_removed: false,
                        sync_warning: None,
                    });
                }

                // Worktree clean: promote existing ahead commits onto target branch.
                let repo = self.repo_status().await?;
                let wt_head = head_commit_in(&wt_path)
                    .await
                    .context("worktree has no HEAD commit")?;
                let repo_head = repo.head.context("target repo has no HEAD commit")?;
                let ahead_files = changed_files_between(&wt_path, &repo_head, &wt_head).await?;
                if ahead_files.is_empty() && wt_head == repo_head {
                    bail!("worktree has no uncommitted changes or ahead commits to promote");
                }
                enforce_path_policy(&ahead_files, allowed_paths, ignore_paths, allow_outside_allowed)?;

                let cur_branch = git_branch_in(&wt_path).await;
                let branch = match target_branch.map(str::trim).filter(|s| !s.is_empty()) {
                    Some(b) => b.to_string(),
                    None if cur_branch.as_deref().is_some_and(|b| b != "HEAD") => {
                        cur_branch.clone().unwrap()
                    }
                    None => format!("args0/{slug}"),
                };
                if cur_branch.as_deref() != Some(branch.as_str()) {
                    ensure_worktree_on_branch(&wt_path, &branch).await?;
                }
                let commit_short = wt_head.chars().take(8).collect();
                Ok(PromoteResult {
                    mode: PromoteMode::Branch,
                    worktree: slug.to_string(),
                    target_branch: branch,
                    commit_sha: wt_head,
                    commit_short,
                    files: ahead_files,
                    synced_to_head: false,
                    worktree_removed: false,
                    sync_warning: None,
                })
            }
            PromoteMode::Head => {
                if slug == "workspace-repo" {
                    bail!("workspace-repo cannot be promoted directly to target repo HEAD; commit to a branch instead");
                }
                let repo = self.repo_status().await?;
                if !repo.is_git {
                    bail!("target repository has no initial commit yet");
                }
                if repo.is_detached {
                    bail!("CONFLICT: target repository is on detached HEAD; checkout a branch before promoting");
                }
                if !repo.is_clean {
                    bail!("CONFLICT: target repository has uncommitted changes; commit or stash them before promoting to HEAD");
                }
                let repo_branch = repo.branch.context("missing target repository branch")?;
                let repo_head = repo.head.context("missing target repository HEAD")?;

                let status_entries = porcelain_status_with_excludes(&wt_path, excludes_path).await?;
                let has_eligible_dirty = status_entries.iter().any(|(_, p)| {
                    classify_path(p, allowed_paths, ignore_paths) != PathPolicyStatus::Ignored
                });
                let mut created_temp_commit = false;
                let mut promoted_files = Vec::new();

                if has_eligible_dirty || !selected_files.is_empty() {
                    let msg = if message.trim().is_empty() {
                        format!("args0: promote worktree {slug}")
                    } else {
                        message.trim().to_string()
                    };
                    let approved = validate_and_select_files(
                        &wt_path,
                        excludes_path,
                        selected_files,
                        allowed_paths,
                        ignore_paths,
                        allow_outside_allowed,
                    )
                    .await?;
                    git_stage_files(&wt_path, &approved).await?;
                    git_commit_with_identity_fallback(&wt_path, &msg).await?;
                    created_temp_commit = true;
                    promoted_files = approved;
                }

                let wt_head = head_commit_in(&wt_path)
                    .await
                    .context("worktree missing HEAD")?;
                if wt_head == repo_head {
                    bail!("nothing to promote: worktree matches target repo HEAD");
                }

                if promoted_files.is_empty() {
                    promoted_files = changed_files_between(&wt_path, &repo_head, &wt_head).await?;
                    enforce_path_policy(
                        &promoted_files,
                        allowed_paths,
                        ignore_paths,
                        allow_outside_allowed,
                    )?;
                } else {
                    let all_changed = changed_files_between(&wt_path, &repo_head, &wt_head).await?;
                    for f in all_changed {
                        if !promoted_files.contains(&f) {
                            promoted_files.push(f);
                        }
                    }
                }

                if options.squash {
                    let squash_msg = if message.trim().is_empty() {
                        format!("args0: merge worktree {slug}")
                    } else {
                        message.trim().to_string()
                    };
                    let sq_out = Command::new("git")
                        .arg("-C")
                        .arg(&self.repo_root)
                        .args(["merge", "--squash", &wt_head])
                        .output()
                        .await
                        .context("failed running git merge --squash")?;
                    if !sq_out.status.success() {
                        cleanup_squash_msg(&self.repo_root).await;
                        let _ = Command::new("git")
                            .arg("-C")
                            .arg(&self.repo_root)
                            .args(["reset", "--hard", "HEAD"])
                            .output()
                            .await;
                        let _ = Command::new("git")
                            .arg("-C")
                            .arg(&self.repo_root)
                            .args(["clean", "-fd"])
                            .output()
                            .await;
                        if created_temp_commit {
                            let _ = git_reset_mixed_prev(&wt_path).await;
                        }
                        bail!(
                            "CONFLICT: squash merge onto `{}` conflicted and was rolled back cleanly: {}",
                            repo_branch,
                            String::from_utf8_lossy(&sq_out.stderr).trim()
                        );
                    }
                    let has_staged = Command::new("git")
                        .arg("-C")
                        .arg(&self.repo_root)
                        .args(["diff", "--cached", "--quiet"])
                        .status()
                        .await
                        .map(|s| !s.success())
                        .unwrap_or(false);
                    if !has_staged {
                        cleanup_squash_msg(&self.repo_root).await;
                        if created_temp_commit {
                            let _ = git_reset_mixed_prev(&wt_path).await;
                        }
                        bail!("nothing to merge: worktree changes are already present on `{repo_branch}`");
                    }
                    if let Err(err) =
                        git_commit_with_identity_fallback(&self.repo_root, &squash_msg).await
                    {
                        cleanup_squash_msg(&self.repo_root).await;
                        let _ = Command::new("git")
                            .arg("-C")
                            .arg(&self.repo_root)
                            .args(["reset", "--hard", "HEAD"])
                            .output()
                            .await;
                        if created_temp_commit {
                            let _ = git_reset_mixed_prev(&wt_path).await;
                        }
                        return Err(err);
                    }
                } else {
                    let is_ancestor = Command::new("git")
                        .arg("-C")
                        .arg(&self.repo_root)
                        .args(["merge-base", "--is-ancestor", &repo_head, &wt_head])
                        .status()
                        .await
                        .map(|s| s.success())
                        .unwrap_or(false);

                    if is_ancestor {
                        let merge_out = Command::new("git")
                            .arg("-C")
                            .arg(&self.repo_root)
                            .args(["merge", "--ff-only", &wt_head])
                            .output()
                            .await
                            .context("failed running git merge --ff-only")?;
                        if !merge_out.status.success() {
                            if created_temp_commit {
                                let _ = git_reset_mixed_prev(&wt_path).await;
                            }
                            bail!(
                                "CONFLICT: fast-forward promote failed: {}",
                                String::from_utf8_lossy(&merge_out.stderr).trim()
                            );
                        }
                    } else {
                        let merge_base_out = Command::new("git")
                            .arg("-C")
                            .arg(&self.repo_root)
                            .args(["merge-base", &repo_head, &wt_head])
                            .output()
                            .await
                            .context("failed finding merge-base")?;
                        if !merge_base_out.status.success() {
                            if created_temp_commit {
                                let _ = git_reset_mixed_prev(&wt_path).await;
                            }
                            bail!("CONFLICT: worktree and target repo share no common ancestor");
                        }
                        let merge_base = String::from_utf8_lossy(&merge_base_out.stdout)
                            .trim()
                            .to_string();
                        let range = format!("{merge_base}..{wt_head}");
                        let mut cp_cmd = git_cmd_with_identity(&self.repo_root).await;
                        let cp_out = cp_cmd
                            .args(["cherry-pick", &range])
                            .output()
                            .await
                            .context("failed running git cherry-pick")?;
                        if !cp_out.status.success() {
                            let _ = Command::new("git")
                                .arg("-C")
                                .arg(&self.repo_root)
                                .args(["cherry-pick", "--abort"])
                                .output()
                                .await;
                            if created_temp_commit {
                                let _ = git_reset_mixed_prev(&wt_path).await;
                            }
                            bail!(
                                "CONFLICT: cherry-pick onto `{}` conflicted and was rolled back cleanly: {}",
                                repo_branch,
                                String::from_utf8_lossy(&cp_out.stderr).trim()
                            );
                        }
                    }
                }

                let new_head = head_commit_in(&self.repo_root)
                    .await
                    .context("missing repo HEAD after promote")?;
                let (synced_to_head, sync_warning) = if new_head == wt_head {
                    (true, None)
                } else {
                    sync_worktree_head_after_promote(&wt_path, &wt_head, &new_head, excludes_path)
                        .await
                };
                let commit_short = new_head.chars().take(8).collect();
                Ok(PromoteResult {
                    mode: PromoteMode::Head,
                    worktree: slug.to_string(),
                    target_branch: repo_branch,
                    commit_sha: new_head,
                    commit_short,
                    files: promoted_files,
                    synced_to_head,
                    worktree_removed: false,
                    sync_warning,
                })
            }
        }
    }

    /// Re-bases or merges target repository `HEAD` into `slug` so the worktree
    /// catches up with changes landed on `main` since it branched.
    pub async fn sync_worktree(&self, slug: &str, strategy: SyncStrategy) -> Result<SyncResult> {
        if slug == "workspace-repo" {
            bail!("workspace-repo is an independent workspace and cannot sync with target repo HEAD");
        }
        let wt_path = self.resolve_worktree_path(slug)?;
        if !wt_path.join(".git").exists() {
            bail!("worktree `{slug}` is not a git repository");
        }
        let repo = self.repo_status().await?;
        if !repo.is_git {
            bail!("target repository has no initial commit yet");
        }
        let repo_head = repo.head.context("target repository has no HEAD commit")?;
        let old_head = head_commit_in(&wt_path)
            .await
            .context("worktree has no HEAD commit")?;
        let (behind_before, ahead_before) = rev_list_counts(&wt_path, &repo_head).await;

        if behind_before == 0 {
            let new_head_short = old_head.chars().take(8).collect();
            return Ok(SyncResult {
                worktree: slug.to_string(),
                strategy,
                repo_branch: repo.branch,
                old_head: old_head.clone(),
                new_head: old_head,
                new_head_short,
                ahead_of_repo_head: ahead_before,
                behind_repo_head: 0,
                stashed_dirty: false,
            });
        }

        let status_entries = self.porcelain_status_in(&wt_path).await?;
        let has_tracked_dirty = status_entries.iter().any(|(st, _)| st != "??");
        let wt_branch = git_branch_in(&wt_path).await;
        let is_detached = wt_branch.as_deref() == Some("HEAD");
        let repo_branch_disp = repo.branch.as_deref().unwrap_or("HEAD").to_string();

        let mut stashed_dirty = false;
        if ahead_before == 0 && !has_tracked_dirty {
            let ff_out = if is_detached {
                Command::new("git")
                    .arg("-C")
                    .arg(&wt_path)
                    .args(["checkout", "--detach", &repo_head])
                    .output()
                    .await
                    .context("failed fast-forwarding detached worktree")?
            } else {
                Command::new("git")
                    .arg("-C")
                    .arg(&wt_path)
                    .args(["merge", "--ff-only", &repo_head])
                    .output()
                    .await
                    .context("failed fast-forwarding worktree")?
            };
            if !ff_out.status.success() {
                bail!(
                    "CONFLICT: fast-forward sync with `{}` failed: {}",
                    repo_branch_disp,
                    String::from_utf8_lossy(&ff_out.stderr).trim()
                );
            }
        } else {
            if has_tracked_dirty {
                let mut stash_cmd = git_cmd_with_identity(&wt_path).await;
                let stash_out = stash_cmd
                    .args(["stash", "push", "-m", "args0-sync-autostash"])
                    .output()
                    .await
                    .context("failed stashing dirty files before sync")?;
                if !stash_out.status.success() {
                    bail!(
                        "failed stashing uncommitted changes before sync: {}",
                        String::from_utf8_lossy(&stash_out.stderr).trim()
                    );
                }
                stashed_dirty = true;
            }

            let op_out = match strategy {
                SyncStrategy::Rebase => {
                    let mut cmd = git_cmd_with_identity(&wt_path).await;
                    cmd.args(["rebase", &repo_head])
                        .output()
                        .await
                        .context("failed running git rebase")?
                }
                SyncStrategy::Merge => {
                    let mut cmd = git_cmd_with_identity(&wt_path).await;
                    cmd.args(["merge", "--no-edit", &repo_head])
                        .output()
                        .await
                        .context("failed running git merge")?
                }
            };

            if !op_out.status.success() {
                let abort_args = match strategy {
                    SyncStrategy::Rebase => ["rebase", "--abort"],
                    SyncStrategy::Merge => ["merge", "--abort"],
                };
                let _ = Command::new("git")
                    .arg("-C")
                    .arg(&wt_path)
                    .args(abort_args)
                    .output()
                    .await;
                if stashed_dirty {
                    let _ = Command::new("git")
                        .arg("-C")
                        .arg(&wt_path)
                        .args(["stash", "pop"])
                        .output()
                        .await;
                }
                let verb = match strategy {
                    SyncStrategy::Rebase => "rebase",
                    SyncStrategy::Merge => "merge",
                };
                let stderr = String::from_utf8_lossy(&op_out.stderr).trim().to_string();
                let stdout = String::from_utf8_lossy(&op_out.stdout).trim().to_string();
                let detail = if !stderr.is_empty() { stderr } else { stdout };
                bail!(
                    "CONFLICT: {verb} onto `{repo_branch_disp}` conflicted and was rolled back cleanly: {detail}"
                );
            }

            if stashed_dirty {
                let pop_out = Command::new("git")
                    .arg("-C")
                    .arg(&wt_path)
                    .args(["stash", "pop"])
                    .output()
                    .await
                    .context("failed restoring stashed changes after sync")?;
                if !pop_out.status.success() {
                    let _ = Command::new("git")
                        .arg("-C")
                        .arg(&wt_path)
                        .args(["reset", "--hard", &old_head])
                        .output()
                        .await;
                    let _ = Command::new("git")
                        .arg("-C")
                        .arg(&wt_path)
                        .args(["stash", "pop"])
                        .output()
                        .await;
                    bail!(
                        "CONFLICT: uncommitted changes conflicted with updates from `{repo_branch_disp}` (rolled back cleanly): {}",
                        String::from_utf8_lossy(&pop_out.stderr).trim()
                    );
                }
            }
        }

        let new_head = head_commit_in(&wt_path)
            .await
            .context("worktree missing HEAD after sync")?;
        let new_head_short = new_head.chars().take(8).collect();
        let (behind_after, ahead_after) = rev_list_counts(&wt_path, &repo_head).await;

        Ok(SyncResult {
            worktree: slug.to_string(),
            strategy,
            repo_branch: repo.branch,
            old_head,
            new_head,
            new_head_short,
            ahead_of_repo_head: ahead_after,
            behind_repo_head: behind_after,
            stashed_dirty,
        })
    }

    /// Removes an isolated worktree directory and optionally deletes its `args0/*` branch.
    pub async fn remove_worktree(&self, slug: &str, delete_branch: bool) -> Result<()> {
        let wt_path = self.resolve_worktree_path(slug)?;
        let cur_branch = if wt_path.join(".git").exists() {
            git_branch_in(&wt_path).await
        } else {
            None
        };
        self.cleanup_worktree(&wt_path).await?;
        if delete_branch && slug != "workspace-repo" {
            if let Some(branch) = cur_branch {
                if branch.starts_with("args0/") {
                    let _ = Command::new("git")
                        .arg("-C")
                        .arg(&self.repo_root)
                        .args(["branch", "-D", &branch])
                        .output()
                        .await;
                }
            }
        }
        Ok(())
    }

    pub async fn discard_worktree(&self, slug: &str, reset_to_repo_head: bool) -> Result<()> {
        let wt_path = self.resolve_worktree_path(slug)?;
        if !wt_path.join(".git").exists() {
            bail!("worktree `{slug}` is not a git repository");
        }
        let target = if reset_to_repo_head && slug != "workspace-repo" {
            self.head_commit().await.unwrap_or_else(|| "HEAD".into())
        } else {
            "HEAD".into()
        };

        let reset = Command::new("git")
            .arg("-C")
            .arg(&wt_path)
            .args(["reset", "--hard", &target])
            .output()
            .await
            .context("failed running git reset --hard")?;
        if !reset.status.success() {
            bail!(
                "git reset --hard failed: {}",
                String::from_utf8_lossy(&reset.stderr)
            );
        }

        let clean = Command::new("git")
            .arg("-C")
            .arg(&wt_path)
            .args(["clean", "-fd"])
            .output()
            .await
            .context("failed running git clean -fd")?;
        if !clean.status.success() {
            bail!(
                "git clean -fd failed: {}",
                String::from_utf8_lossy(&clean.stderr)
            );
        }
        // `git clean -fd` skips git-excluded paths such as `.args0/attachments/`.
        let _ = self.cleanup_all_staged_attachments_in_worktree(&wt_path);
        Ok(())
    }

    /// Root directory for worktree-staged attachments (`<wt>/.args0/attachments`).
    pub fn staged_attachments_dir(&self, worktree_path: &Path) -> PathBuf {
        worktree_path.join(STAGED_ATTACHMENTS_REL_DIR)
    }

    /// Conversation-scoped staged attachment directory (`<wt>/.args0/attachments/<conversation_id>`).
    pub fn staged_attachments_for_conversation(
        &self,
        worktree_path: &Path,
        conversation_id: &str,
    ) -> Result<PathBuf> {
        let conv = sanitize_single_path_component(conversation_id)?;
        Ok(self.staged_attachments_dir(worktree_path).join(conv))
    }

    /// Stages attachment bytes into `<wt>/.args0/attachments/<conversation_id>/<filename>`.
    /// If the file already exists, updates its mtime (by rewriting/touching) and returns its path.
    pub fn stage_attachment_bytes(
        &self,
        worktree_path: &Path,
        conversation_id: &str,
        filename: &str,
        bytes: &[u8],
    ) -> Result<PathBuf> {
        let root = self.staged_attachments_dir(worktree_path);
        if root.exists() && std::fs::symlink_metadata(&root)?.file_type().is_symlink() {
            bail!("refusing to stage attachment through symlinked root: {}", root.display());
        }
        let conv_dir = self.staged_attachments_for_conversation(worktree_path, conversation_id)?;
        if conv_dir.exists() && std::fs::symlink_metadata(&conv_dir)?.file_type().is_symlink() {
            bail!(
                "refusing to stage attachment through symlinked conversation dir: {}",
                conv_dir.display()
            );
        }
        std::fs::create_dir_all(&conv_dir)?;
        let safe_name = sanitize_single_path_component(filename)?;
        let dest = conv_dir.join(safe_name);
        if dest.exists() && std::fs::symlink_metadata(&dest)?.file_type().is_symlink() {
            bail!("refusing to overwrite symlinked attachment: {}", dest.display());
        }
        let tmp = conv_dir.join(format!(".{}.tmp", Uuid::new_v4()));
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, &dest)?;
        Ok(dest)
    }

    /// Removes all staged attachments for `conversation_id` inside a single worktree.
    /// Returns the number of files removed.
    pub fn cleanup_staged_attachments_for_conversation(
        &self,
        worktree_path: &Path,
        conversation_id: &str,
    ) -> Result<usize> {
        let root = self.staged_attachments_dir(worktree_path);
        if !root.exists() {
            return Ok(0);
        }
        if std::fs::symlink_metadata(&root)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Ok(0);
        }
        let conv_dir = self.staged_attachments_for_conversation(worktree_path, conversation_id)?;
        if !conv_dir.exists() {
            return Ok(0);
        }
        let meta = std::fs::symlink_metadata(&conv_dir)?;
        if meta.file_type().is_symlink() {
            return Ok(0);
        }
        let mut removed = 0usize;
        if meta.is_dir() {
            for entry in std::fs::read_dir(&conv_dir)?.flatten() {
                let p = entry.path();
                if let Ok(m) = std::fs::symlink_metadata(&p) {
                    if m.file_type().is_symlink() {
                        continue;
                    }
                    if m.is_file() && std::fs::remove_file(&p).is_ok() {
                        removed += 1;
                    } else if m.is_dir() && std::fs::remove_dir_all(&p).is_ok() {
                        removed += 1;
                    }
                }
            }
            let _ = std::fs::remove_dir(&conv_dir);
        }
        if std::fs::read_dir(&root)
            .map(|mut it| it.next().is_none())
            .unwrap_or(false)
        {
            let _ = std::fs::remove_dir(&root);
        }
        Ok(removed)
    }

    /// Removes `<wt>/.args0/attachments/` wholesale (used by `discard_worktree`).
    fn cleanup_all_staged_attachments_in_worktree(&self, worktree_path: &Path) -> Result<()> {
        let root = self.staged_attachments_dir(worktree_path);
        if !root.exists() {
            return Ok(());
        }
        let meta = std::fs::symlink_metadata(&root)?;
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        if meta.is_dir() {
            std::fs::remove_dir_all(&root)?;
        }
        Ok(())
    }

    /// Cleans up staged attachments for `conversation_id` across `workspace-repo` and every
    /// managed worktree directory under `worktrees_dir`.
    pub fn cleanup_staged_attachments_all_worktrees(&self, conversation_id: &str) -> usize {
        let mut removed = 0usize;
        if let Ok(n) = self.cleanup_staged_attachments_for_conversation(&self.repo_root, conversation_id) {
            removed += n;
        }
        if let Ok(entries) = std::fs::read_dir(&self.worktrees_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if let Ok(n) = self.cleanup_staged_attachments_for_conversation(&path, conversation_id) {
                        removed += n;
                    }
                }
            }
        }
        removed
    }

    /// Sweeps staged attachments across `workspace-repo` and all managed worktrees:
    /// - Skips any worktree whose slug is in `active_worktree_slugs`.
    /// - Never follows symlinks.
    /// - Evicts files older than `ttl` first, then enforces `max_bytes` per worktree via LRU (`mtime`).
    /// - Prunes empty conversation and `.args0/attachments` directories.
    pub fn sweep_staged_attachments(
        &self,
        ttl: std::time::Duration,
        max_bytes: u64,
        active_worktree_slugs: &HashSet<String>,
    ) -> Result<StagedSweepReport> {
        self.sweep_staged_attachments_at(ttl, max_bytes, active_worktree_slugs, std::time::SystemTime::now())
    }

    fn sweep_staged_attachments_at(
        &self,
        ttl: std::time::Duration,
        max_bytes: u64,
        active_worktree_slugs: &HashSet<String>,
        now: std::time::SystemTime,
    ) -> Result<StagedSweepReport> {
        let mut report = StagedSweepReport::default();
        let mut targets: Vec<(String, PathBuf)> = vec![("workspace-repo".into(), self.repo_root.clone())];
        if let Ok(entries) = std::fs::read_dir(&self.worktrees_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                if path.is_dir() {
                    targets.push((name.to_owned(), path));
                }
            }
        }

        for (slug, wt_path) in targets {
            if active_worktree_slugs.contains(&slug) {
                report.skipped_active_worktrees += 1;
                continue;
            }
            let root = self.staged_attachments_dir(&wt_path);
            let Ok(root_meta) = std::fs::symlink_metadata(&root) else {
                continue;
            };
            if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
                continue;
            }

            let mut survivors: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
            let Ok(conv_dirs) = std::fs::read_dir(&root) else {
                continue;
            };
            let mut conv_dir_paths = Vec::new();
            for conv_entry in conv_dirs.flatten() {
                let conv_path = conv_entry.path();
                let Ok(conv_meta) = std::fs::symlink_metadata(&conv_path) else {
                    continue;
                };
                if !conv_meta.is_dir() || conv_meta.file_type().is_symlink() {
                    continue;
                }
                conv_dir_paths.push(conv_path.clone());
                let Ok(files) = std::fs::read_dir(&conv_path) else {
                    continue;
                };
                for file_entry in files.flatten() {
                    let file_path = file_entry.path();
                    let Ok(meta) = std::fs::symlink_metadata(&file_path) else {
                        continue;
                    };
                    if !meta.is_file() || meta.file_type().is_symlink() {
                        continue;
                    }
                    report.scanned_files += 1;
                    let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                    let size = meta.len();
                    let age = now.duration_since(mtime).unwrap_or(std::time::Duration::ZERO);
                    if !ttl.is_zero() && age >= ttl {
                        if std::fs::remove_file(&file_path).is_ok() {
                            report.deleted_ttl_files += 1;
                            report.reclaimed_bytes += size;
                        }
                    } else {
                        survivors.push((file_path, size, mtime));
                    }
                }
            }

            // Enforce per-worktree soft byte cap via LRU (oldest mtime first).
            if max_bytes > 0 {
                let mut total_bytes: u64 = survivors.iter().map(|(_, sz, _)| *sz).sum();
                if total_bytes > max_bytes {
                    survivors.sort_by_key(|(_, _, mtime)| *mtime);
                    for (file_path, size, _) in survivors {
                        if total_bytes <= max_bytes {
                            break;
                        }
                        if std::fs::remove_file(&file_path).is_ok() {
                            total_bytes = total_bytes.saturating_sub(size);
                            report.deleted_lru_files += 1;
                            report.reclaimed_bytes += size;
                        }
                    }
                }
            }

            // Prune empty conversation dirs and empty `.args0/attachments` root.
            for conv_path in conv_dir_paths {
                if std::fs::read_dir(&conv_path)
                    .map(|mut it| it.next().is_none())
                    .unwrap_or(false)
                    && std::fs::remove_dir(&conv_path).is_ok()
                {
                    report.pruned_dirs += 1;
                }
            }
            if std::fs::read_dir(&root)
                .map(|mut it| it.next().is_none())
                .unwrap_or(false)
                && std::fs::remove_dir(&root).is_ok()
            {
                report.pruned_dirs += 1;
            }
        }
        Ok(report)
    }

    /// Captures the current unified diff of a worktree against HEAD.
    pub async fn capture_diff(&self, worktree_path: &Path) -> Result<String> {
        let output = Command::new("git")
            .arg("-C")
            .arg(worktree_path)
            .args(["diff", "HEAD"])
            .output()
            .await
            .context("failed running git diff")?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Returns the current HEAD commit SHA of the target repo (if it is a git repo).
    pub async fn head_commit(&self) -> Option<String> {
        head_commit_in(&self.repo_root).await
    }
}

async fn head_commit_in(dir: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

async fn git_branch_in(dir: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

async fn porcelain_status_with_excludes(
    dir: &Path,
    excludes_file: Option<&Path>,
) -> Result<Vec<(String, String)>> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir);
    apply_excludes_arg(&mut cmd, excludes_file);
    let output = cmd
        .args(["status", "--porcelain", "-uall", "-z"])
        .output()
        .await
        .context("failed running git status --porcelain")?;
    if !output.status.success() {
        bail!(
            "git status failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let chunks: Vec<&[u8]> = output
        .stdout
        .split(|&b| b == 0)
        .filter(|c| !c.is_empty())
        .collect();
    let mut entries = Vec::new();
    let mut i = 0;
    while i < chunks.len() {
        let chunk = chunks[i];
        if chunk.len() < 4 {
            i += 1;
            continue;
        }
        let xy = &chunk[..2];
        let status = String::from_utf8_lossy(xy).trim().to_string();
        let path = normalize_rel_path(&String::from_utf8_lossy(&chunk[3..]));
        entries.push((status, path));
        if matches!(xy[0], b'R' | b'C') || matches!(xy[1], b'R' | b'C') {
            i += 2;
        } else {
            i += 1;
        }
    }
    Ok(entries)
}

async fn validate_and_select_files(
    wt_path: &Path,
    excludes_file: Option<&Path>,
    selected_files: &[String],
    allowed_paths: &[String],
    ignore_paths: &[String],
    allow_outside_allowed: bool,
) -> Result<Vec<String>> {
    let dirty = porcelain_status_with_excludes(wt_path, excludes_file).await?;
    if dirty.is_empty() {
        bail!("worktree has no uncommitted changes");
    }

    let dirty_paths: Vec<String> = dirty.into_iter().map(|(_, p)| p).collect();
    let chosen: Vec<String> = if selected_files.is_empty() {
        dirty_paths
            .into_iter()
            .filter(|p| classify_path(p, allowed_paths, ignore_paths) != PathPolicyStatus::Ignored)
            .collect()
    } else {
        let mut out = Vec::new();
        for raw in selected_files {
            let norm = normalize_rel_path(raw);
            if norm.is_empty() {
                continue;
            }
            if !dirty_paths.iter().any(|d| d == &norm) {
                bail!("selected file `{norm}` has no uncommitted changes in worktree");
            }
            if !out.contains(&norm) {
                out.push(norm);
            }
        }
        out
    };

    if chosen.is_empty() {
        bail!("no eligible files to commit (ignored files are excluded by policy)");
    }
    enforce_path_policy(&chosen, allowed_paths, ignore_paths, allow_outside_allowed)?;
    Ok(chosen)
}

fn enforce_path_policy(
    files: &[String],
    allowed_paths: &[String],
    ignore_paths: &[String],
    allow_outside_allowed: bool,
) -> Result<()> {
    let mut outside = Vec::new();
    for path in files {
        match classify_path(path, allowed_paths, ignore_paths) {
            PathPolicyStatus::Ignored => {
                bail!("file `{path}` is blocked by ignore_paths policy and cannot be committed or promoted");
            }
            PathPolicyStatus::OutsideAllowed => {
                if !allow_outside_allowed {
                    outside.push(path.clone());
                }
            }
            PathPolicyStatus::Allowed => {}
        }
    }
    if !outside.is_empty() {
        bail!(
            "OUTSIDE_ALLOWED: file(s) outside allowed_paths policy ({}) — confirm allow_outside_allowed to proceed",
            outside.join(", ")
        );
    }
    Ok(())
}

async fn ensure_worktree_on_branch(wt_path: &Path, branch: &str) -> Result<()> {
    if branch.is_empty() || branch.contains("..") || branch.starts_with('-') {
        bail!("invalid branch name `{branch}`");
    }
    let ref_name = format!("refs/heads/{branch}");
    let exists = Command::new("git")
        .arg("-C")
        .arg(wt_path)
        .args(["show-ref", "--verify", "--quiet", &ref_name])
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false);

    if !exists {
        let out = Command::new("git")
            .arg("-C")
            .arg(wt_path)
            .args(["checkout", "-b", branch])
            .output()
            .await
            .context("failed creating branch")?;
        if !out.status.success() {
            bail!(
                "failed creating branch `{branch}`: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        return Ok(());
    }

    let branch_sha = Command::new("git")
        .arg("-C")
        .arg(wt_path)
        .args(["rev-parse", &ref_name])
        .output()
        .await
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let cur_head = head_commit_in(wt_path).await;
    if branch_sha.is_some() && branch_sha != cur_head {
        bail!("branch `{branch}` already exists at a different commit; choose a new branch name");
    }

    let out = Command::new("git")
        .arg("-C")
        .arg(wt_path)
        .args(["checkout", branch])
        .output()
        .await
        .context("failed checking out branch")?;
    if !out.status.success() {
        bail!(
            "failed checking out branch `{branch}`: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

async fn git_stage_files(wt_path: &Path, files: &[String]) -> Result<()> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(wt_path).args(["add", "-A", "--"]);
    for f in files {
        cmd.arg(f);
    }
    let out = cmd.output().await.context("failed staging selected files")?;
    if !out.status.success() {
        bail!(
            "git add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

async fn git_cmd_with_identity(dir: &Path) -> Command {
    let has_name = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["config", "user.name"])
        .output()
        .await
        .map(|o| o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty())
        .unwrap_or(false);
    let has_email = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["config", "user.email"])
        .output()
        .await
        .map(|o| o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty())
        .unwrap_or(false);

    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir);
    if !has_name {
        cmd.args(["-c", "user.name=args0"]);
    }
    if !has_email {
        cmd.args(["-c", "user.email=args0@local"]);
    }
    cmd
}

async fn git_commit_with_identity_fallback(dir: &Path, message: &str) -> Result<()> {
    let mut cmd = git_cmd_with_identity(dir).await;
    let out = cmd
        .args(["commit", "-m", message])
        .output()
        .await
        .context("failed running git commit")?;
    if !out.status.success() {
        bail!(
            "git commit failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

async fn cleanup_squash_msg(repo_root: &Path) {
    if let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--git-path", "SQUASH_MSG"])
        .output()
        .await
    {
        if out.status.success() {
            let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !raw.is_empty() {
                let p = PathBuf::from(&raw);
                let full = if p.is_absolute() { p } else { repo_root.join(p) };
                let _ = std::fs::remove_file(full);
            }
        }
    }
}

async fn git_ref_sha(dir: &Path, rev: &str) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--verify", "--quiet", rev])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

async fn git_has_remote(dir: &Path, remote: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["remote", "get-url", remote])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success())
}

async fn rev_list_counts_between(dir: &Path, left: &str, right: &str) -> Option<(usize, usize)> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-list", "--left-right", "--count", &format!("{left}...{right}")])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let mut parts = raw.trim().split_whitespace();
    let left_count = parts.next()?.parse::<usize>().ok()?;
    let right_count = parts.next()?.parse::<usize>().ok()?;
    Some((left_count, right_count))
}

async fn rev_list_counts(dir: &Path, repo_head: &str) -> (usize, usize) {
    rev_list_counts_between(dir, repo_head, "HEAD")
        .await
        .unwrap_or((0, 0))
}

async fn list_ahead_commits(dir: &Path, repo_head: &str, limit: usize) -> Vec<CommitSummary> {
    let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "log",
            "-n",
            &limit.to_string(),
            "--format=%H%x1f%h%x1f%s%x1f%an%x1f%ct",
            &format!("{repo_head}..HEAD"),
        ])
        .output()
        .await
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut cols = line.split('\x1f');
            let sha = cols.next()?.trim().to_string();
            let short_sha = cols.next()?.trim().to_string();
            let subject = cols.next()?.trim().to_string();
            let author = cols.next()?.trim().to_string();
            let timestamp = cols.next()?.trim().parse::<i64>().unwrap_or(0);
            if sha.is_empty() {
                None
            } else {
                Some(CommitSummary {
                    sha,
                    short_sha,
                    subject,
                    author,
                    timestamp,
                })
            }
        })
        .collect()
}

async fn sync_worktree_head_after_promote(
    wt_path: &Path,
    old_wt_head: &str,
    new_repo_head: &str,
    excludes_file: Option<&Path>,
) -> (bool, Option<String>) {
    let status_entries = porcelain_status_with_excludes(wt_path, excludes_file)
        .await
        .unwrap_or_default();
    let has_tracked_dirty = status_entries.iter().any(|(st, _)| st != "??");
    let is_detached = git_branch_in(wt_path).await.as_deref() == Some("HEAD");

    let mut stashed = false;
    if has_tracked_dirty {
        let mut stash_cmd = git_cmd_with_identity(wt_path).await;
        let Ok(stash_out) = stash_cmd
            .args(["stash", "push", "-m", "args0-post-promote-sync"])
            .output()
            .await
        else {
            return (
                false,
                Some("Merged to main, but failed stashing remaining uncommitted changes during auto-sync; run Sync with main.".into()),
            );
        };
        if !stash_out.status.success() {
            return (
                false,
                Some(format!(
                    "Merged to main, but auto-sync stash failed: {}",
                    String::from_utf8_lossy(&stash_out.stderr).trim()
                )),
            );
        }
        stashed = true;
    }

    let move_res = if is_detached {
        Command::new("git")
            .arg("-C")
            .arg(wt_path)
            .args(["checkout", "--detach", new_repo_head])
            .output()
            .await
    } else {
        Command::new("git")
            .arg("-C")
            .arg(wt_path)
            .args(["reset", "--hard", new_repo_head])
            .output()
            .await
    };

    match move_res {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            if stashed {
                let _ = Command::new("git")
                    .arg("-C")
                    .arg(wt_path)
                    .args(["stash", "pop"])
                    .output()
                    .await;
            }
            return (
                false,
                Some(format!(
                    "Merged to main, but auto-syncing worktree failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )),
            );
        }
        Err(err) => {
            if stashed {
                let _ = Command::new("git")
                    .arg("-C")
                    .arg(wt_path)
                    .args(["stash", "pop"])
                    .output()
                    .await;
            }
            return (
                false,
                Some(format!(
                    "Merged to main, but auto-syncing worktree failed: {err}"
                )),
            );
        }
    }

    if stashed {
        let pop_res = Command::new("git")
            .arg("-C")
            .arg(wt_path)
            .args(["stash", "pop"])
            .output()
            .await;
        if !pop_res.as_ref().is_ok_and(|o| o.status.success()) {
            let _ = Command::new("git")
                .arg("-C")
                .arg(wt_path)
                .args(["reset", "--hard", old_wt_head])
                .output()
                .await;
            let _ = Command::new("git")
                .arg("-C")
                .arg(wt_path)
                .args(["stash", "pop"])
                .output()
                .await;
            return (
                false,
                Some("Merged to main, but remaining uncommitted files conflicted during auto-sync; run Sync with main.".into()),
            );
        }
    }

    (true, None)
}

async fn git_reset_mixed_prev(wt_path: &Path) -> Result<()> {
    let out = Command::new("git")
        .arg("-C")
        .arg(wt_path)
        .args(["reset", "--mixed", "HEAD~1"])
        .output()
        .await?;
    if !out.status.success() {
        bail!(
            "git reset --mixed HEAD~1 failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

async fn changed_files_between(dir: &Path, from: &str, to: &str) -> Result<Vec<String>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["diff", "--name-only", &format!("{from}...{to}")])
        .output()
        .await
        .context("failed listing changed files")?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(normalize_rel_path)
        .filter(|s| !s.is_empty())
        .collect())
}

pub fn sanitize_slug(slug: &str) -> String {
    let cleaned: String = slug
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "worktree".into()
    } else {
        trimmed.to_string()
    }
}

fn apply_excludes_arg(cmd: &mut Command, excludes_file: Option<&Path>) {
    if let Some(path) = excludes_file {
        let mut opt = OsString::from("core.excludesFile=");
        opt.push(path.as_os_str());
        cmd.arg("-c").arg(opt);
    }
}

async fn resolve_existing_global_excludes(dir: &Path) -> Option<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["config", "--path", "--get", "core.excludesFile"])
        .output()
        .await;
    if let Ok(o) = out {
        if o.status.success() {
            let raw = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !raw.is_empty() {
                return std::fs::read(Path::new(&raw)).ok();
            }
        }
    }
    let default_path = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(|xdg| PathBuf::from(xdg).join("git/ignore"))
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".config/git/ignore"))
        });
    default_path.and_then(|p| std::fs::read(p).ok())
}

fn parse_numstat_z(raw: &[u8]) -> (Vec<DiffFileStat>, u64, u64) {
    let chunks: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
    let mut files = Vec::new();
    let mut total_additions = 0u64;
    let mut total_deletions = 0u64;
    let mut i = 0;
    while i < chunks.len() {
        let chunk = chunks[i];
        if chunk.is_empty() {
            i += 1;
            continue;
        }
        let line = String::from_utf8_lossy(chunk);
        let mut parts = line.splitn(3, '\t');
        let (Some(add_s), Some(del_s), Some(path_part)) =
            (parts.next(), parts.next(), parts.next())
        else {
            i += 1;
            continue;
        };
        let path = if path_part.is_empty() {
            if i + 2 < chunks.len() {
                let new_p = String::from_utf8_lossy(chunks[i + 2]);
                i += 3;
                normalize_rel_path(&new_p)
            } else {
                i += 1;
                continue;
            }
        } else {
            i += 1;
            normalize_rel_path(path_part)
        };
        if path.is_empty() {
            continue;
        }
        let binary = add_s == "-" || del_s == "-";
        let additions = if binary {
            0
        } else {
            add_s.parse::<u64>().unwrap_or(0)
        };
        let deletions = if binary {
            0
        } else {
            del_s.parse::<u64>().unwrap_or(0)
        };
        total_additions += additions;
        total_deletions += deletions;
        files.push(DiffFileStat {
            path,
            additions,
            deletions,
            binary,
        });
    }
    (files, total_additions, total_deletions)
}

pub fn filter_unified_diff(unified_diff: &str, excluded: &HashSet<String>) -> String {
    if excluded.is_empty() || unified_diff.is_empty() {
        return unified_diff.to_string();
    }
    let mut out = String::new();
    for (path_opt, sec) in split_unified_diff_sections(unified_diff) {
        if path_opt.as_ref().is_some_and(|p| excluded.contains(p)) {
            continue;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(sec);
    }
    out
}

fn truncate_utf8_at_line(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = &s[..end];
    if let Some(nl) = prefix.rfind('\n') {
        &s[..=nl]
    } else {
        prefix
    }
}

pub fn truncate_unified_diff(
    unified_diff: &str,
    max_bytes: usize,
    max_single_file_bytes: usize,
    deprioritized: Option<&HashSet<String>>,
) -> TruncatedDiff {
    let total_bytes = unified_diff.len();
    if total_bytes <= max_bytes {
        return TruncatedDiff {
            unified_diff: unified_diff.to_string(),
            truncated: false,
            total_bytes,
            omitted_files: 0,
        };
    }

    let sections = split_unified_diff_sections(unified_diff);
    let has_git_headers = sections
        .iter()
        .any(|(_, s)| s.starts_with("diff --git "));
    if !has_git_headers {
        let sliced = truncate_utf8_at_line(unified_diff, max_bytes);
        return TruncatedDiff {
            unified_diff: sliced.to_string(),
            truncated: true,
            total_bytes,
            omitted_files: 1,
        };
    }

    let mut out = String::new();
    let mut omitted_files = 0usize;
    for (path_opt, sec) in sections {
        if deprioritized.is_some_and(|set| path_opt.as_ref().is_some_and(|p| set.contains(p))) {
            omitted_files += 1;
            continue;
        }
        let sep_len = if !out.is_empty() && !out.ends_with('\n') {
            1
        } else {
            0
        };
        if sec.len() <= max_single_file_bytes && out.len() + sep_len + sec.len() <= max_bytes {
            if sep_len == 1 {
                out.push('\n');
            }
            out.push_str(sec);
        } else {
            omitted_files += 1;
        }
    }

    TruncatedDiff {
        unified_diff: out,
        truncated: true,
        total_bytes,
        omitted_files,
    }
}

pub fn extract_diff_paths(unified_diff: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (path_opt, _) in split_unified_diff_sections(unified_diff) {
        if let Some(p) = path_opt {
            if seen.insert(p.clone()) {
                out.push(p);
            }
        }
    }
    out
}

pub fn extract_file_diff(
    unified_diff: &str,
    target_path: &str,
    max_bytes: Option<usize>,
) -> Option<(String, bool, usize)> {
    let target = normalize_rel_path(target_path);
    if target.is_empty() {
        return None;
    }
    for (path_opt, sec) in split_unified_diff_sections(unified_diff) {
        if path_opt.as_deref() == Some(target.as_str()) {
            let total_bytes = sec.len();
            if let Some(limit) = max_bytes {
                if sec.len() > limit {
                    let sliced = truncate_utf8_at_line(sec, limit).to_string();
                    return Some((sliced, true, total_bytes));
                }
            }
            return Some((sec.to_string(), false, total_bytes));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;

    fn run_git(dir: &Path, args: &[&str]) {
        let out = StdCommand::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[tokio::test]
    async fn captures_per_turn_diffs_including_untracked_and_cleans_scratch() {
        let root = std::env::temp_dir().join(format!("args0-wt-test-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(&repo).unwrap();

        run_git(&repo, &["init"]);
        std::fs::write(repo.join("main.txt"), "line1\n").unwrap();
        run_git(&repo, &["add", "main.txt"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let mgr = WorktreeManager::new(&repo, &worktrees);
        let wt = mgr
            .prepare_worktree("main-runner", &GitPolicy::ReviewGated)
            .await
            .unwrap();
        assert!(wt.is_git);
        assert!(!wt.ephemeral);

        // Turn 1: modify tracked file and add a new untracked file.
        let t0 = mgr.snapshot_tree(&wt.path).await.unwrap();
        std::fs::write(wt.path.join("main.txt"), "line1\nline2\n").unwrap();
        std::fs::write(wt.path.join("new_file.txt"), "brand new\n").unwrap();
        let t1 = mgr.snapshot_tree(&wt.path).await.unwrap();
        let diff1 = mgr
            .diff_trees(&wt.path, &t0, &t1, wt.base_commit.clone())
            .await
            .unwrap();
        assert_eq!(diff1.files.len(), 2);
        assert_eq!(diff1.total_additions, 2);
        assert_eq!(diff1.total_deletions, 0);
        assert!(diff1.unified_diff.contains("main.txt"));
        assert!(diff1.unified_diff.contains("new_file.txt"));

        // Verify `.git/index` in the worktree wasn't polluted by snapshot_tree.
        let status_out = StdCommand::new("git")
            .arg("-C")
            .arg(&wt.path)
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        let status_str = String::from_utf8_lossy(&status_out.stdout);
        assert!(status_str.contains("?? new_file.txt"));

        // Turn 2: edit a second new file; diff2 must ONLY contain Turn 2's change.
        std::fs::write(wt.path.join("turn2.txt"), "only turn 2\n").unwrap();
        let t2 = mgr.snapshot_tree(&wt.path).await.unwrap();
        let diff2 = mgr
            .diff_trees(&wt.path, &t1, &t2, wt.base_commit.clone())
            .await
            .unwrap();
        assert_eq!(diff2.files.len(), 1);
        assert_eq!(diff2.files[0].path, "turn2.txt");
        assert!(!diff2.unified_diff.contains("new_file.txt"));

        // List worktrees reports main-runner cleanly.
        let listed = mgr.list_worktrees().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].slug, "main-runner");
        assert_eq!(listed[0].dirty_files, 3);

        // Scratch worktree creates and cleans up.
        let scratch = mgr
            .prepare_worktree("scratch-ref", &GitPolicy::Scratch)
            .await
            .unwrap();
        assert!(scratch.ephemeral);
        assert!(scratch.path.exists());
        mgr.cleanup_worktree(&scratch.path).await.unwrap();
        assert!(!scratch.path.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn inspects_status_enforces_policy_commits_promotes_and_rolls_back_conflicts() {
        let root = std::env::temp_dir().join(format!("args0-wt-promote-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(repo.join("src")).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
        std::fs::write(repo.join("README.md"), "# Demo\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let allowed = vec!["src/**".to_string(), "reports/**".to_string()];
        let ignore = vec!["*.pt".to_string(), ".args0/state.db*".to_string()];

        let mgr = WorktreeManager::new(&repo, &worktrees);
        let wt = mgr
            .prepare_worktree("main-runner", &GitPolicy::ReviewGated)
            .await
            .unwrap();

        std::fs::write(wt.path.join("src/lib.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
        std::fs::write(wt.path.join("README.md"), "# Updated\n").unwrap();
        std::fs::write(wt.path.join("model.pt"), "weights").unwrap();

        let status = mgr
            .worktree_status("main-runner", &allowed, &ignore)
            .await
            .unwrap();
        assert_eq!(status.dirty_files, 3);
        let find_policy = |p: &str| {
            status
                .files
                .iter()
                .find(|f| f.path == p)
                .unwrap()
                .policy
        };
        assert_eq!(find_policy("src/lib.rs"), PathPolicyStatus::Allowed);
        assert_eq!(find_policy("README.md"), PathPolicyStatus::OutsideAllowed);
        assert_eq!(find_policy("model.pt"), PathPolicyStatus::Ignored);

        // 1. Ignored file is hard-blocked even if explicitly selected.
        assert!(mgr
            .commit_worktree(
                "main-runner",
                "bad",
                &["model.pt".into()],
                None,
                &allowed,
                &ignore,
                true,
            )
            .await
            .is_err());

        // 2. Outside-allowed file fails without opt-in, succeeds with opt-in or when only src/lib.rs is selected.
        assert!(mgr
            .commit_worktree(
                "main-runner",
                "outside blocked",
                &["README.md".into()],
                None,
                &allowed,
                &ignore,
                false,
            )
            .await
            .is_err());

        // Commit only src/lib.rs to branch `args0/main-runner`.
        let committed = mgr
            .commit_worktree(
                "main-runner",
                "bump v to 2",
                &["src/lib.rs".into()],
                None,
                &allowed,
                &ignore,
                false,
            )
            .await
            .unwrap();
        assert_eq!(committed.branch, "args0/main-runner");
        assert_eq!(committed.files, vec!["src/lib.rs"]);

        // README.md and model.pt remain uncommitted; ahead_of_repo_head == 1.
        let status_after_commit = mgr
            .worktree_status("main-runner", &allowed, &ignore)
            .await
            .unwrap();
        assert_eq!(status_after_commit.ahead_of_repo_head, 1);
        assert_eq!(status_after_commit.dirty_files, 2);

        // 3. Promote refuses dirty outside-allowed README.md unless opted-in, then promotes ahead commits cleanly once README.md is restored (ignoring model.pt).
        assert!(mgr
            .promote_worktree(
                "main-runner",
                PromoteMode::Head,
                None,
                "",
                &[],
                &allowed,
                &ignore,
                false,
            )
            .await
            .is_err());

        run_git(&wt.path, &["checkout", "--", "README.md"]);
        let promoted = mgr
            .promote_worktree(
                "main-runner",
                PromoteMode::Head,
                None,
                "",
                &[],
                &allowed,
                &ignore,
                false,
            )
            .await
            .unwrap();
        assert_eq!(promoted.mode, PromoteMode::Head);
        assert_eq!(promoted.target_branch, "main");
        assert_eq!(
            std::fs::read_to_string(repo.join("src/lib.rs")).unwrap(),
            "pub fn v() -> i32 { 2 }\n"
        );

        // Re-edit README.md in worktree for conflict & rollback tests.
        std::fs::write(wt.path.join("README.md"), "# Updated\n").unwrap();

        // 4. Dirty target repo rejects Head promote with CONFLICT.
        std::fs::write(repo.join("dirty.txt"), "dirty").unwrap();
        let err = mgr
            .promote_worktree(
                "main-runner",
                PromoteMode::Head,
                None,
                "update readme",
                &["README.md".into()],
                &allowed,
                &ignore,
                true,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("CONFLICT"));
        std::fs::remove_file(repo.join("dirty.txt")).unwrap();

        // 5. Diverged cherry-pick conflict rolls back both target repo and worktree temp commit atomically.
        std::fs::write(repo.join("README.md"), "# Conflicting upstream change\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "upstream readme",
            ],
        );
        let conflict_err = mgr
            .promote_worktree(
                "main-runner",
                PromoteMode::Head,
                None,
                "readme conflict",
                &["README.md".into()],
                &allowed,
                &ignore,
                true,
            )
            .await
            .unwrap_err();
        assert!(conflict_err.to_string().contains("CONFLICT"));
        assert!(mgr.repo_status().await.unwrap().is_clean);
        let wt_after_rollback = mgr
            .worktree_status("main-runner", &allowed, &ignore)
            .await
            .unwrap();
        assert!(wt_after_rollback
            .files
            .iter()
            .any(|f| f.path == "README.md"));

        // 6. Discard cleans all uncommitted worktree files.
        mgr.discard_worktree("main-runner", false).await.unwrap();
        let clean_wt = mgr
            .worktree_status("main-runner", &allowed, &ignore)
            .await
            .unwrap();
        assert_eq!(clean_wt.dirty_files, 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn scratch_snapshots_source_worktree_including_uncommitted_and_untracked_changes() {
        let root = std::env::temp_dir().join(format!("args0-wt-scratch-snap-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(repo.join("src")).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join("src/keep.txt"), "v1\n").unwrap();
        std::fs::write(repo.join("src/drop.txt"), "remove me\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let mgr = WorktreeManager::new(&repo, &worktrees);
        let src = mgr
            .prepare_worktree("thread-main", &GitPolicy::BranchAuto)
            .await
            .unwrap();

        // Commit 1 ahead commit + leave uncommitted modified, deleted, and nested untracked files.
        std::fs::write(src.path.join("src/committed.txt"), "ahead commit\n").unwrap();
        run_git(&src.path, &["add", "src/committed.txt"]);
        run_git(
            &src.path,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "ahead work",
            ],
        );
        std::fs::write(src.path.join("src/keep.txt"), "v2 uncommitted\n").unwrap();
        std::fs::remove_file(src.path.join("src/drop.txt")).unwrap();
        std::fs::create_dir_all(src.path.join("src/nested")).unwrap();
        std::fs::write(src.path.join("src/nested/new.txt"), "brand new\n").unwrap();

        let scratch = mgr
            .prepare_scratch_from_worktree("scratch-1234", "thread-main")
            .await
            .unwrap();
        assert!(scratch.ephemeral);
        assert_eq!(scratch.snapshot_from_worktree.as_deref(), Some("thread-main"));
        assert_eq!(
            std::fs::read_to_string(scratch.path.join("src/committed.txt")).unwrap(),
            "ahead commit\n"
        );
        assert_eq!(
            std::fs::read_to_string(scratch.path.join("src/keep.txt")).unwrap(),
            "v2 uncommitted\n"
        );
        assert!(!scratch.path.join("src/drop.txt").exists());
        assert_eq!(
            std::fs::read_to_string(scratch.path.join("src/nested/new.txt")).unwrap(),
            "brand new\n"
        );

        // Mutating and cleaning up scratch must not affect the source worktree.
        std::fs::write(scratch.path.join("src/keep.txt"), "scratch only\n").unwrap();
        mgr.cleanup_worktree(&scratch.path).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(src.path.join("src/keep.txt")).unwrap(),
            "v2 uncommitted\n"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn promote_auto_syncs_squash_merges_syncs_and_removes_worktree() {
        let root = std::env::temp_dir().join(format!("args0-wt-lifecycle-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(repo.join("src")).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join("src/a.txt"), "a1\n").unwrap();
        std::fs::write(repo.join("src/b.txt"), "b1\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let allowed = vec!["src/**".to_string()];
        let ignore = vec![];
        let mgr = WorktreeManager::new(&repo, &worktrees);
        let wt = mgr
            .prepare_worktree("thread-main", &GitPolicy::BranchAuto)
            .await
            .unwrap();

        // Make an upstream commit on main so the worktree falls behind by 1.
        std::fs::write(repo.join("src/b.txt"), "b2 from main\n").unwrap();
        run_git(&repo, &["add", "src/b.txt"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "upstream b2",
            ],
        );

        let st_behind = mgr
            .worktree_status("thread-main", &allowed, &ignore)
            .await
            .unwrap();
        assert_eq!(st_behind.behind_repo_head, 1);
        assert_eq!(st_behind.ahead_of_repo_head, 0);
        assert!(!st_behind.can_fast_forward);

        // Sync clean worktree fast-forwards cleanly.
        let sync1 = mgr
            .sync_worktree("thread-main", SyncStrategy::Rebase)
            .await
            .unwrap();
        assert_eq!(sync1.behind_repo_head, 0);
        assert_eq!(
            std::fs::read_to_string(wt.path.join("src/b.txt")).unwrap(),
            "b2 from main\n"
        );

        // Create 2 commits in worktree while main advances independently on b.txt.
        std::fs::write(wt.path.join("src/a.txt"), "a2\n").unwrap();
        mgr.commit_worktree("thread-main", "step 1", &["src/a.txt".into()], None, &allowed, &ignore, false)
            .await
            .unwrap();
        std::fs::write(wt.path.join("src/a.txt"), "a3\n").unwrap();
        mgr.commit_worktree("thread-main", "step 2", &["src/a.txt".into()], None, &allowed, &ignore, false)
            .await
            .unwrap();

        std::fs::write(repo.join("src/b.txt"), "b3 from main\n").unwrap();
        run_git(&repo, &["add", "src/b.txt"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "upstream b3",
            ],
        );

        // Dirty file in worktree gets stashed & restored during sync.
        std::fs::write(wt.path.join("src/c.txt"), "dirty c\n").unwrap();
        let st_div = mgr
            .worktree_status("thread-main", &allowed, &ignore)
            .await
            .unwrap();
        assert_eq!(st_div.ahead_of_repo_head, 2);
        assert_eq!(st_div.behind_repo_head, 1);
        assert_eq!(st_div.ahead_commits.len(), 2);

        let sync2 = mgr
            .sync_worktree("thread-main", SyncStrategy::Rebase)
            .await
            .unwrap();
        assert_eq!(sync2.behind_repo_head, 0);
        assert_eq!(sync2.ahead_of_repo_head, 2);
        assert_eq!(
            std::fs::read_to_string(wt.path.join("src/b.txt")).unwrap(),
            "b3 from main\n"
        );
        assert_eq!(
            std::fs::read_to_string(wt.path.join("src/c.txt")).unwrap(),
            "dirty c\n"
        );

        // Advance main again so cherry-pick / squash takes non-ff path; verify squash + auto-sync!
        std::fs::write(repo.join("src/b.txt"), "b4 from main\n").unwrap();
        run_git(&repo, &["add", "src/b.txt"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "upstream b4",
            ],
        );

        let count_before = String::from_utf8_lossy(
            &StdCommand::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["rev-list", "--count", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .parse::<usize>()
        .unwrap();

        let promoted = mgr
            .promote_worktree_with_options(
                "thread-main",
                PromoteMode::Head,
                None,
                "squash merge a3 + c",
                &["src/c.txt".into()],
                &allowed,
                &ignore,
                false,
                PromoteOptions { squash: true },
            )
            .await
            .unwrap();
        assert!(promoted.synced_to_head);
        assert_eq!(promoted.sync_warning, None);

        let count_after = String::from_utf8_lossy(
            &StdCommand::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["rev-list", "--count", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .parse::<usize>()
        .unwrap();
        assert_eq!(count_after, count_before + 1);
        assert_eq!(std::fs::read_to_string(repo.join("src/a.txt")).unwrap(), "a3\n");
        assert_eq!(std::fs::read_to_string(repo.join("src/c.txt")).unwrap(), "dirty c\n");

        // Worktree is now synced at repo HEAD with 0 ahead, 0 behind, 0 dirty.
        let st_after = mgr
            .worktree_status("thread-main", &allowed, &ignore)
            .await
            .unwrap();
        assert_eq!(st_after.ahead_of_repo_head, 0);
        assert_eq!(st_after.behind_repo_head, 0);
        assert_eq!(st_after.dirty_files, 0);

        // Sync conflict rolls back cleanly preserving dirty worktree files.
        std::fs::write(repo.join("src/a.txt"), "a_upstream\n").unwrap();
        run_git(&repo, &["add", "src/a.txt"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "upstream a conflict",
            ],
        );
        std::fs::write(wt.path.join("src/a.txt"), "a_local_dirty\n").unwrap();
        let sync_err = mgr
            .sync_worktree("thread-main", SyncStrategy::Rebase)
            .await
            .unwrap_err();
        assert!(sync_err.to_string().contains("CONFLICT"));
        assert_eq!(
            std::fs::read_to_string(wt.path.join("src/a.txt")).unwrap(),
            "a_local_dirty\n"
        );

        // Remove worktree and delete args0/* branch.
        mgr.remove_worktree("thread-main", true).await.unwrap();
        assert!(!wt.path.exists());
        assert!(mgr.list_worktrees().await.unwrap().is_empty());
        let branch_check = StdCommand::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["show-ref", "--verify", "--quiet", "refs/heads/args0/thread-main"])
            .status()
            .unwrap();
        assert!(!branch_check.success());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn uncommitted_and_newer_gitignore_propagates_to_worktrees_and_workspace_repo() {
        let root = std::env::temp_dir().join(format!("args0-wt-gitignore-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(repo.join("src")).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join("src/lib.rs"), "pub fn x() -> i32 { 1 }\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let mgr = WorktreeManager::new(&repo, &worktrees);
        let wt = mgr
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();
        let ws = mgr
            .prepare_worktree("unused", &GitPolicy::WorkspaceRepo)
            .await
            .unwrap();

        // Add `runs/` to repo/.gitignore WITHOUT committing yet.
        std::fs::write(repo.join(".gitignore"), "runs/\n").unwrap();

        let t0 = mgr.snapshot_tree(&wt.path).await.unwrap();
        std::fs::create_dir_all(wt.path.join("runs/exp1")).unwrap();
        std::fs::write(wt.path.join("runs/exp1/log.txt"), "huge run log\n").unwrap();
        std::fs::write(wt.path.join("src/lib.rs"), "pub fn x() -> i32 { 2 }\n").unwrap();
        let t1 = mgr.snapshot_tree(&wt.path).await.unwrap();

        let diff = mgr
            .diff_trees(&wt.path, &t0, &t1, wt.base_commit.clone())
            .await
            .unwrap();
        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.files[0].path, "src/lib.rs");
        assert!(!diff.unified_diff.contains("runs/exp1/log.txt"));

        let listed = mgr.list_worktrees().await.unwrap();
        let tm_info = listed.iter().find(|w| w.slug == "thread-main").unwrap();
        assert_eq!(tm_info.dirty_files, 1);

        let st = mgr
            .worktree_status("thread-main", &["src/**".into()], &[])
            .await
            .unwrap();
        assert_eq!(st.dirty_files, 1);
        assert_eq!(st.files[0].path, "src/lib.rs");
        assert!(!st.unified_diff.contains("runs/exp1/log.txt"));

        // WorkspaceRepo also honors repo/.gitignore.
        std::fs::create_dir_all(ws.path.join("runs/exp2")).unwrap();
        std::fs::write(ws.path.join("runs/exp2/trace.json"), "{}\n").unwrap();
        std::fs::create_dir_all(ws.path.join("src")).unwrap();
        std::fs::write(ws.path.join("src/notes.txt"), "kept\n").unwrap();
        let ws_st = mgr
            .worktree_status("workspace-repo", &["src/**".into()], &[])
            .await
            .unwrap();
        assert_eq!(ws_st.dirty_files, 1);
        assert_eq!(ws_st.files[0].path, "src/notes.txt");

        // Commit a newer ignore rule on main after worktree branched.
        std::fs::write(repo.join(".gitignore"), "runs/\nartifacts_tmp/\n").unwrap();
        run_git(&repo, &["add", ".gitignore"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "ignore artifacts_tmp",
            ],
        );
        std::fs::create_dir_all(wt.path.join("artifacts_tmp")).unwrap();
        std::fs::write(wt.path.join("artifacts_tmp/out.bin"), "ignored").unwrap();
        let st2 = mgr
            .worktree_status("thread-main", &["src/**".into()], &[])
            .await
            .unwrap();
        assert_eq!(st2.dirty_files, 1);
        assert_eq!(st2.files[0].path, "src/lib.rs");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn diff_trees_filtered_excludes_ignore_paths_and_tracked_gitignored_files() {
        let root = std::env::temp_dir().join(format!("args0-wt-filtered-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("runs")).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(repo.join("runs/old.txt"), "tracked legacy\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        // Now add `runs/` to `.gitignore` in target repo even though `runs/old.txt` was tracked.
        std::fs::write(repo.join(".gitignore"), "runs/\n").unwrap();

        let mgr = WorktreeManager::new(&repo, &worktrees);
        let wt = mgr
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();
        let t0 = mgr.snapshot_tree(&wt.path).await.unwrap();

        std::fs::write(wt.path.join("runs/old.txt"), "modified tracked run file\n").unwrap();
        std::fs::write(wt.path.join("model.pt"), "weights\n").unwrap();
        std::fs::write(wt.path.join("src/main.rs"), "fn main() { println!(\"hi\"); }\n").unwrap();

        let t1 = mgr.snapshot_tree(&wt.path).await.unwrap();
        let diff = mgr
            .diff_trees_filtered(
                &wt.path,
                &t0,
                &t1,
                wt.base_commit.clone(),
                &["*.pt".to_string()],
            )
            .await
            .unwrap();

        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.files[0].path, "src/main.rs");
        assert!(diff.unified_diff.contains("src/main.rs"));
        assert!(!diff.unified_diff.contains("runs/old.txt"));
        assert!(!diff.unified_diff.contains("model.pt"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn truncates_and_extracts_unified_diffs_cleanly() {
        let small = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-a\n+b\n";
        let small_res = truncate_unified_diff(small, 4096, 1024, None);
        assert!(!small_res.truncated);
        assert_eq!(small_res.omitted_files, 0);
        assert_eq!(small_res.unified_diff, small);

        let huge_line = "+x".repeat(400);
        let big_run = format!(
            "diff --git a/runs/exp/log.txt b/runs/exp/log.txt\nnew file mode 100644\n--- /dev/null\n+++ b/runs/exp/log.txt\n@@ -0,0 +1,20 @@\n{}\n",
            vec![huge_line.as_str(); 5].join("\n")
        );
        let big_code = format!(
            "diff --git a/src/big.rs b/src/big.rs\n--- a/src/big.rs\n+++ b/src/big.rs\n@@ -1 +1,5 @@\n{}\n",
            vec![huge_line.as_str(); 5].join("\n")
        );
        let deleted_file = "diff --git a/src/deleted.rs b/src/deleted.rs\ndeleted file mode 100644\n--- a/src/deleted.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n";
        let combined = format!("{big_run}{small}{big_code}{deleted_file}");

        let mut deprio = HashSet::new();
        deprio.insert("runs/exp/log.txt".to_string());
        let trunc = truncate_unified_diff(&combined, 1024, 512, Some(&deprio));
        assert!(trunc.truncated);
        assert_eq!(trunc.omitted_files, 2);
        assert!(trunc.unified_diff.contains("src/a.rs"));
        assert!(trunc.unified_diff.contains("src/deleted.rs"));
        assert!(!trunc.unified_diff.contains("runs/exp/log.txt"));
        assert!(!trunc.unified_diff.contains("src/big.rs"));

        let (extracted_del, del_trunc, _) =
            extract_file_diff(&combined, "src/deleted.rs", None).unwrap();
        assert!(!del_trunc);
        assert!(extracted_del.contains("-old"));

        let (extracted_big, big_trunc, big_total) =
            extract_file_diff(&combined, "src/big.rs", Some(400)).unwrap();
        assert!(big_trunc);
        assert_eq!(big_total, big_code.len());
        assert!(extracted_big.len() <= 400);
        assert!(extracted_big.ends_with('\n'));
    }

    #[tokio::test]
    async fn worktree_file_diff_handles_modified_and_untracked_files() {
        let root = std::env::temp_dir().join(format!("args0-wt-file-diff-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(repo.join("src")).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let mgr = WorktreeManager::new(&repo, &worktrees);
        let _wt = mgr
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();
        let wt_path = mgr.resolve_worktree_path("thread-main").unwrap();

        std::fs::write(wt_path.join("src/lib.rs"), "pub fn v() -> i32 { 42 }\n").unwrap();
        std::fs::write(wt_path.join("src/new_mod.rs"), "pub fn added() {}\n").unwrap();

        let (tracked_diff, tracked_trunc, _) = mgr
            .worktree_file_diff("thread-main", "src/lib.rs", false, None)
            .await
            .unwrap();
        assert!(!tracked_trunc);
        assert!(tracked_diff.contains("42"));

        let (untracked_diff, untracked_trunc, total) = mgr
            .worktree_file_diff("thread-main", "src/new_mod.rs", false, None)
            .await
            .unwrap();
        assert!(!untracked_trunc);
        assert!(untracked_diff.contains("pub fn added()"));

        let (capped_diff, capped_trunc, capped_total) = mgr
            .worktree_file_diff("thread-main", "src/new_mod.rs", false, Some(64))
            .await
            .unwrap();
        assert!(capped_trunc);
        assert_eq!(capped_total, total);
        assert!(capped_diff.len() <= 64);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn hydrate_worktree_links_ignored_caches_without_diff_or_target_deletion() {
        let root = std::env::temp_dir().join(format!("args0-wt-hydrate-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("web/node_modules/pkg")).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join(".gitignore"), "web/node_modules/\n.env.local\n").unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
        std::fs::write(repo.join("README.md"), "# demo\n").unwrap();
        std::fs::write(
            repo.join("web/node_modules/pkg/index.js"),
            "export const x = 1;\n",
        )
        .unwrap();
        std::fs::write(repo.join(".env.local"), "SECRET_LOCAL=1\n").unwrap();

        run_git(&repo, &["add", ".gitignore", "src/lib.rs", "README.md"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let mgr = WorktreeManager::new(&repo, &worktrees);
        let wt = mgr
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();
        assert!(wt.freshly_created);

        let cfg = WorktreeHydrationConfig {
            env: HashMap::new(),
            symlink_paths: vec![
                "web/node_modules".into(),
                "README.md".into(), // NOT gitignored -> must be skipped!
                "../escape".into(), // unsafe -> must be skipped!
            ],
            copy_paths: vec![".env.local".into()],
            setup_cmd: Some("echo hydrated > .hydrated-marker".into()),
        };

        // Ignore .hydrated-marker in .gitignore for clean diff test, or check diff before/after.
        mgr.hydrate_worktree(&wt, &cfg, &HashMap::new())
            .await
            .unwrap();

        assert!(wt.path.join("web/node_modules/pkg/index.js").is_file());
        assert!(wt.path.join(".env.local").is_file());
        assert!(wt.path.join(".hydrated-marker").is_file());
        // README.md in worktree was tracked, not overwritten/symlinked.
        assert!(!std::fs::symlink_metadata(wt.path.join("README.md"))
            .unwrap()
            .file_type()
            .is_symlink());
        let _ = std::fs::remove_file(wt.path.join(".hydrated-marker"));

        let before = mgr.snapshot_tree(&wt.path).await.unwrap();
        let after = mgr.snapshot_tree(&wt.path).await.unwrap();
        let diff = mgr
            .diff_trees_filtered(&wt.path, &before, &after, wt.base_commit.clone(), &[])
            .await
            .unwrap();
        assert!(diff.unified_diff.trim().is_empty());

        // Scratch snapshot also hydrates symlinked web/node_modules and copied .env.local.
        let scratch = mgr
            .prepare_scratch_from_worktree("scratch-1234", "thread-main")
            .await
            .unwrap();
        assert!(scratch.freshly_created);
        mgr.hydrate_worktree(&scratch, &cfg, &HashMap::new())
            .await
            .unwrap();
        assert!(scratch.path.join("web/node_modules/pkg/index.js").is_file());
        assert!(scratch.path.join(".env.local").is_file());
        // setup_cmd does not run on ephemeral scratch worktrees.
        assert!(!scratch.path.join(".hydrated-marker").exists());

        // Cleanup scratch and remove thread worktree must NOT delete main repo files!
        mgr.cleanup_worktree(&scratch.path).await.unwrap();
        mgr.remove_worktree("thread-main", false).await.unwrap();
        assert!(repo.join("web/node_modules/pkg/index.js").is_file());
        assert!(repo.join(".env.local").is_file());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn restore_tree_reverts_edits_and_preserves_gitignored_and_enforces_scope() {
        let root = std::env::temp_dir().join(format!("args0-wt-restore-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let worktrees_dir = root.join("worktrees");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(repo.join("lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let mgr = WorktreeManager::new(&repo, &worktrees_dir);
        let wt = mgr
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();

        // Pre-checkpoint uncommitted edit + gitignored file.
        std::fs::write(wt.path.join("lib.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
        std::fs::create_dir_all(wt.path.join("target")).unwrap();
        std::fs::write(wt.path.join("target/cache.bin"), "keep-me").unwrap();
        let checkpoint = mgr.snapshot_tree(&wt.path).await.unwrap();

        // Post-checkpoint bad edits + new untracked file.
        std::fs::write(wt.path.join("lib.rs"), "BROKEN").unwrap();
        std::fs::write(wt.path.join("stray.rs"), "bad file").unwrap();

        mgr.restore_tree(&wt.path, &checkpoint).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.path.join("lib.rs")).unwrap(),
            "pub fn v() -> i32 { 2 }\n"
        );
        assert!(!wt.path.join("stray.rs").exists());
        assert_eq!(
            std::fs::read_to_string(wt.path.join("target/cache.bin")).unwrap(),
            "keep-me"
        );

        // SEC-6: refusing restore_tree on main repo root.
        let err = mgr.restore_tree(&repo, &checkpoint).await.unwrap_err();
        assert!(err.to_string().contains("outside managed worktrees"), "{err}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn scratch_worktree_helpers_hide_scratch_from_list_and_reuse_existing() {
        let main_rev = scratch_worktree_slug("main", "Reviewer");
        assert!(is_scratch_slug(&main_rev), "{main_rev}");
        assert_eq!(main_rev, scratch_worktree_slug("main", "reviewer"));
        assert_ne!(main_rev, scratch_worktree_slug("main", "Coder"));
        // Sanitization/prefix ambiguity no longer collides.
        assert_ne!(
            scratch_worktree_slug("foo", "bar-x"),
            scratch_worktree_slug("foo-bar", "x")
        );
        // Persistent role-scoped slugs (conversation `scratch-foo`, role Coder) are not scratch.
        assert!(!is_scratch_slug("scratch-foo-coder"));
        assert!(!is_scratch_slug("thread-main"));
        assert!(!is_scratch_slug("scratch-0123abcd"));
        assert_eq!(scratch_worktree_slug("foo", "Reviewer"), ".scratch-db607c2a3e8c0dba");

        let root = std::env::temp_dir().join(format!("args0-wt-scratch-reuse-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let worktrees_dir = root.join("worktrees");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join("lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let mgr = WorktreeManager::new(&repo, &worktrees_dir);
        let thread_wt = mgr
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();
        std::fs::write(thread_wt.path.join("lib.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();

        let slug = scratch_worktree_slug("main", "Reviewer");
        assert!(mgr.reuse_existing_scratch(&slug, "main", "Reviewer", None).await.unwrap().is_none());

        let created = mgr
            .prepare_scratch_from_worktree(&slug, "thread-main")
            .await
            .unwrap();
        assert!(created.ephemeral);
        assert!(created.freshly_created);
        std::fs::write(created.path.join("scratch_note.txt"), "keep\n").unwrap();

        // list_worktrees excludes scratch-* while keeping thread-main; list_scratch_worktree_slugs finds it.
        let listed = mgr.list_worktrees().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].slug, "thread-main");
        assert_eq!(mgr.list_scratch_worktree_slugs(), vec![slug.clone()]);

        for persistent in ["scratch-deadbeef", "scratch-db607c2a3e8c0dba"] {
            assert!(!is_scratch_slug(persistent));
            mgr.prepare_worktree(persistent, &GitPolicy::ReviewGated).await.unwrap();
            assert!(mgr.list_worktrees().await.unwrap().iter().any(|wt| wt.slug == persistent));
        }
        #[cfg(unix)]
        {
            let alias = scratch_worktree_slug("alias", "Reviewer");
            std::os::unix::fs::symlink(&thread_wt.path, mgr.worktrees_dir.join(&alias)).unwrap();
            assert!(mgr.resolve_scratch_worktree_path(&alias).is_err());
            assert_eq!(mgr.list_scratch_worktree_slugs(), vec![slug.clone()]);
        }
        assert!(mgr.reuse_existing_scratch(&slug, "main", "Reviewer", None).await.unwrap().is_none());
        mgr.record_scratch_owner(&slug, "main", "reviewer").unwrap();
        assert!(mgr.reuse_existing_scratch(&slug, "other", "Reviewer", None).await.unwrap().is_none());
        assert!(mgr.reuse_existing_scratch(&slug, "main", "Reviewer", Some(0)).await.unwrap().is_none());
        mgr.record_scratch_owner_with_generation(&slug, "main", "reviewer", 7).unwrap();
        assert!(mgr.reuse_existing_scratch(&slug, "main", "Reviewer", Some(6)).await.unwrap().is_none());
        assert!(mgr.reuse_existing_scratch(&slug, "main", "Reviewer", Some(7)).await.unwrap().is_some());
        // reuse_existing_scratch preserves path & files and marks freshly_created = false.
        let reused = mgr
            .reuse_existing_scratch(&slug, "main", "Reviewer", None)
            .await
            .unwrap()
            .expect("existing scratch worktree should be reused");
        assert_eq!(reused.slug, slug);
        assert_eq!(reused.path, created.path);
        assert!(reused.is_git);
        assert!(reused.ephemeral);
        assert!(!reused.freshly_created);
        assert_eq!(
            std::fs::read_to_string(reused.path.join("scratch_note.txt")).unwrap(),
            "keep\n"
        );

        mgr.cleanup_worktree(&created.path).await.unwrap();
        mgr.remove_worktree("thread-main", false).await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn shadow_index_prunes_newly_ignored_untracked_files_matching_fresh_tree() {
        let root = std::env::temp_dir().join(format!("args0-wt-shadow-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let worktrees_dir = root.join("worktrees");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join(".gitignore"), "tracked_ignored.txt\n").unwrap();
        std::fs::write(repo.join("tracked_ignored.txt"), "keep_tracked\n").unwrap();
        std::fs::write(repo.join("lib.rs"), "pub fn a() {}\n").unwrap();
        run_git(&repo, &["add", "-f", "tracked_ignored.txt", ".gitignore", "lib.rs"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let mgr = WorktreeManager::new(&repo, &worktrees_dir);
        let wt = mgr
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();

        // Step 1: untracked `generated.out` exists and is snapshotted into persistent shadow index.
        std::fs::write(wt.path.join("generated.out"), "v1\n").unwrap();
        let t1_shadow = mgr
            .snapshot_tree_with_shadow("thread-main", &wt.path, 1)
            .await
            .unwrap();
        let t1_fresh = mgr.snapshot_tree(&wt.path).await.unwrap();
        assert_eq!(t1_shadow, t1_fresh);

        // Step 2: `generated.out` becomes gitignored and modified (#895 Major 1 reproduction).
        std::fs::write(
            wt.path.join(".gitignore"),
            "tracked_ignored.txt\ngenerated.out\n",
        )
        .unwrap();
        std::fs::write(wt.path.join("generated.out"), "v2\n").unwrap();

        let t2_shadow = mgr
            .snapshot_tree_with_shadow("thread-main", &wt.path, 1)
            .await
            .unwrap();
        let t2_fresh = mgr.snapshot_tree(&wt.path).await.unwrap();
        assert_eq!(
            t2_shadow, t2_fresh,
            "persistent shadow index must prune newly-ignored formerly-untracked files"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn canonical_tree_reconciles_parallel_slices_df_transitions_and_revalidated_rollback() {
        let root = std::env::temp_dir().join(format!("args0-wt-canon-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let worktrees_dir = root.join("worktrees");
        std::fs::create_dir_all(repo.join("crates")).unwrap();
        std::fs::create_dir_all(repo.join("web")).unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join("crates/core.rs"), "pub fn v() -> i32 { 0 }\n").unwrap();
        std::fs::write(repo.join("web/app.ts"), "export const v = 0;\n").unwrap();
        std::fs::write(repo.join("foo"), "file-at-foo\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let mgr = WorktreeManager::new(&repo, &worktrees_dir);
        let wt = mgr
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();

        let base_tree = mgr
            .snapshot_tree_with_shadow("thread-main", &wt.path, 1)
            .await
            .unwrap();

        // Both Slice A (crates/**) and Slice B (web/**) edit concurrently in-place.
        std::fs::write(wt.path.join("crates/core.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
        std::fs::write(wt.path.join("web/app.ts"), "export const v = 1;\n").unwrap();
        let disk_both = mgr
            .snapshot_tree_with_shadow("thread-main", &wt.path, 1)
            .await
            .unwrap();

        // Slice A finishes first: gets pure crates/** diff and advances canonical_tree for crates/** only.
        let owned_a = vec!["crates/core.rs".to_string()];
        let diff_a = mgr
            .diff_trees_for_paths(&wt.path, &base_tree, &disk_both, None, &owned_a, &[])
            .await
            .unwrap();
        assert_eq!(diff_a.files.len(), 1);
        assert_eq!(diff_a.files[0].path, "crates/core.rs");
        assert!(!diff_a.unified_diff.contains("web/app.ts"));

        let adv_a = mgr
            .advance_canonical_tree(&wt.path, &base_tree, &disk_both, &owned_a)
            .await
            .unwrap();
        assert!(adv_a.df_conflicts.is_empty());

        // Scratch overlay for Slice B overlays ONLY web/app.ts onto adv_a.new_tree (or excludes another live writer).
        let scratch = mgr
            .prepare_scratch_from_tree(".scratch-1122334455667788", "thread-main", &adv_a.new_tree)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(scratch.path.join("crates/core.rs")).unwrap(),
            "pub fn v() -> i32 { 1 }\n"
        );
        // Uncommitted Slice B edit is excluded from adv_a.new_tree until Slice B commits or overlays it:
        assert_eq!(
            std::fs::read_to_string(scratch.path.join("web/app.ts")).unwrap(),
            "export const v = 0;\n"
        );
        mgr.cleanup_worktree(&scratch.path).await.unwrap();

        // Cross-lease D/F conflict: trying to add `foo/bar.txt` when `foo` is NOT in `owned_paths`
        std::fs::remove_file(wt.path.join("foo")).unwrap();
        std::fs::create_dir_all(wt.path.join("foo")).unwrap();
        std::fs::write(wt.path.join("foo/bar.txt"), "nested\n").unwrap();
        let disk_df = mgr
            .snapshot_tree_with_shadow("thread-main", &wt.path, 1)
            .await
            .unwrap();
        let cross_df = mgr
            .advance_canonical_tree(
                &wt.path,
                &adv_a.new_tree,
                &disk_df,
                &["foo/bar.txt".to_string()],
            )
            .await
            .unwrap();
        assert_eq!(cross_df.df_conflicts, vec!["foo/bar.txt".to_string()]);

        // Same-lease D/F transition (`foo` AND `foo/bar.txt` both owned) succeeds cleanly!
        let same_df = mgr
            .advance_canonical_tree(
                &wt.path,
                &adv_a.new_tree,
                &disk_df,
                &["foo".to_string(), "foo/bar.txt".to_string()],
            )
            .await
            .unwrap();
        assert!(same_df.df_conflicts.is_empty());

        // Revalidated rollback: if human edits `web/app.ts` after Slice B's recorded SHA-256, rollback skips clobbering it!
        let agent_sha = WorktreeManager::sha256_worktree_file(&wt.path, "web/app.ts");
        std::fs::write(wt.path.join("web/app.ts"), "export const v = 999; // human IDE edit\n")
            .unwrap();
        let mut expected = HashMap::new();
        expected.insert("web/app.ts".to_string(), agent_sha);
        let skipped = mgr
            .restore_attributed_paths(
                &wt.path,
                &adv_a.new_tree,
                &["web/app.ts".to_string()],
                &expected,
                |_path, _bytes| Some("blob-1".to_string()),
            )
            .await
            .unwrap();
        assert_eq!(skipped.skipped_external_edits, vec!["web/app.ts".to_string()]);
        assert_eq!(
            std::fs::read_to_string(wt.path.join("web/app.ts")).unwrap(),
            "export const v = 999; // human IDE edit\n"
        );

        // Fail-closed when a path has no recorded entry in `expected_sha256`, and never silently
        // drop a directory in `to_delete`!
        let empty_expected: HashMap<String, Option<String>> = HashMap::new();
        let unattributed = mgr
            .restore_attributed_paths(
                &wt.path,
                &adv_a.new_tree,
                &["web/app.ts".to_string()],
                &empty_expected,
                |_path, _bytes| None,
            )
            .await
            .unwrap();
        assert_eq!(
            unattributed.skipped_external_edits,
            vec!["web/app.ts".to_string()]
        );
        std::fs::create_dir_all(wt.path.join("web/new_dir")).unwrap();
        let mut dir_expected = HashMap::new();
        dir_expected.insert("web/new_dir".to_string(), None);
        let dir_skip = mgr
            .restore_attributed_paths(
                &wt.path,
                &adv_a.new_tree,
                &["web/new_dir".to_string()],
                &dir_expected,
                |_path, _bytes| None,
            )
            .await
            .unwrap();
        assert_eq!(
            dir_skip.skipped_external_edits,
            vec!["web/new_dir".to_string()]
        );
        let _ = std::fs::remove_dir_all(wt.path.join("web/new_dir"));

        // Matching SHA-256 restores cleanly while recording backup blob!
        let current_sha = WorktreeManager::sha256_worktree_file(&wt.path, "web/app.ts");
        expected.insert("web/app.ts".to_string(), current_sha);
        let restored = mgr
            .restore_attributed_paths(
                &wt.path,
                &adv_a.new_tree,
                &["web/app.ts".to_string()],
                &expected,
                |_path, _bytes| Some("blob-2".to_string()),
            )
            .await
            .unwrap();
        assert_eq!(restored.restored_paths, vec!["web/app.ts".to_string()]);
        assert_eq!(
            restored.backed_up_blobs.get("web/app.ts").map(String::as_str),
            Some("blob-2")
        );
        assert_eq!(
            std::fs::read_to_string(wt.path.join("web/app.ts")).unwrap(),
            "export const v = 0;\n"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn push_origin_main_tracks_status_and_refuses_non_fast_forward() {
        let root = std::env::temp_dir().join(format!("args0-push-{}", Uuid::new_v4()));
        let remote = root.join("origin.git");
        let repo = root.join("repo");
        let other = root.join("other");
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(&repo).unwrap();

        let commit = |dir: &Path, file: &str, contents: &str, msg: &str| {
            std::fs::write(dir.join(file), contents).unwrap();
            run_git(dir, &["add", file]);
            run_git(
                dir,
                &[
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "-m",
                    msg,
                ],
            );
        };

        run_git(&repo, &["init", "-b", "trunk"]);
        commit(&repo, "README.md", "v1\n", "init");

        let mgr = WorktreeManager::new(&repo, &worktrees);

        // Missing origin remote.
        let st = mgr.repo_status().await.unwrap();
        assert!(st.is_git);
        assert!(!st.has_origin);
        assert!(!st.has_main_branch);
        assert!(mgr.push_origin_main().await.is_err());

        // Add bare origin, still missing local main branch.
        std::fs::create_dir_all(&remote).unwrap();
        run_git(&remote, &["init", "--bare", "-b", "main"]);
        run_git(&repo, &["remote", "add", "origin", remote.to_str().unwrap()]);
        let st = mgr.repo_status().await.unwrap();
        assert!(st.has_origin);
        assert!(!st.has_main_branch);
        assert!(mgr.push_origin_main().await.is_err());

        // Rename trunk -> main and perform initial push.
        run_git(&repo, &["branch", "-M", "main"]);
        let st = mgr.repo_status().await.unwrap();
        assert!(st.has_origin && st.has_main_branch);
        assert_eq!(st.origin_main_ahead, None);
        assert_eq!(st.origin_main_behind, None);

        let first = mgr.push_origin_main().await.unwrap();
        assert_eq!(first.remote, "origin");
        assert_eq!(first.branch, "main");
        assert!(!first.up_to_date);
        assert_eq!(git_ref_sha(&remote, "refs/heads/main").await, Some(first.commit_sha.clone()));

        let st = mgr.repo_status().await.unwrap();
        assert_eq!(st.origin_main_ahead, Some(0));
        assert_eq!(st.origin_main_behind, Some(0));

        // Second push with no new commits is up-to-date.
        let second = mgr.push_origin_main().await.unwrap();
        assert!(second.up_to_date);
        assert_eq!(second.commit_sha, first.commit_sha);

        // New commit shows ahead=1; push advances origin and clears ahead count.
        commit(&repo, "README.md", "v2\n", "second");
        let st = mgr.repo_status().await.unwrap();
        assert_eq!(st.origin_main_ahead, Some(1));
        assert_eq!(st.origin_main_behind, Some(0));

        let third = mgr.push_origin_main().await.unwrap();
        assert!(!third.up_to_date);
        assert_eq!(git_ref_sha(&remote, "refs/heads/main").await, Some(third.commit_sha.clone()));
        let st = mgr.repo_status().await.unwrap();
        assert_eq!(st.origin_main_ahead, Some(0));
        assert_eq!(st.origin_main_behind, Some(0));

        // Diverged origin/main from another clone is rejected with CONFLICT without overwriting remote.
        run_git(&root, &["clone", remote.to_str().unwrap(), other.to_str().unwrap()]);
        commit(&other, "other.txt", "remote\n", "remote advance");
        run_git(&other, &["push", "origin", "main"]);
        let remote_sha_before = git_ref_sha(&remote, "refs/heads/main").await.unwrap();

        commit(&repo, "local.txt", "local\n", "local diverge");
        let err = mgr.push_origin_main().await.unwrap_err().to_string();
        assert!(err.starts_with("CONFLICT:"), "expected CONFLICT error, got: {err}");
        assert_eq!(git_ref_sha(&remote, "refs/heads/main").await, Some(remote_sha_before));

        let _ = std::fs::remove_dir_all(&root);
    }
}

async fn ls_tree_map(
    worktree_path: &Path,
    tree_sha: &str,
) -> Result<HashMap<String, (String, String)>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(worktree_path)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["ls-tree", "-r", "-z", tree_sha])
        .output()
        .await
        .context("failed running git ls-tree")?;
    if !out.status.success() {
        bail!(
            "git ls-tree failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let mut map = HashMap::new();
    for entry in out.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let raw = String::from_utf8_lossy(entry);
        let Some((meta, path)) = raw.split_once('\t') else {
            continue;
        };
        let mut parts = meta.split_whitespace();
        let Some(mode) = parts.next() else {
            continue;
        };
        let _kind = parts.next();
        let Some(oid) = parts.next() else {
            continue;
        };
        let norm = normalize_rel_path(path);
        if !norm.is_empty() {
            map.insert(norm, (mode.to_string(), oid.to_string()));
        }
    }
    Ok(map)
}

async fn run_git_stdin_z(
    worktree_path: &Path,
    index_file: Option<&Path>,
    args: &[&str],
    payload: &[u8],
) -> Result<()> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(worktree_path)
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(idx) = index_file {
        cmd.env("GIT_INDEX_FILE", idx);
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed spawning git {}", args.join(" ")))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload).await?;
        stdin.shutdown().await?;
    }
    let out = child.wait_with_output().await?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn copy_path_recursive(src: &Path, dest: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(src)
        .with_context(|| format!("failed reading metadata for {}", src.display()))?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(src)?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, dest)?;
        }
        #[cfg(not(unix))]
        {
            let resolved = if target.is_relative() {
                src.parent().unwrap_or(Path::new(".")).join(target)
            } else {
                target
            };
            copy_path_recursive(&resolved, dest)?;
        }
        return Ok(());
    }
    if meta.is_dir() {
        std::fs::create_dir_all(dest)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            copy_path_recursive(&entry.path(), &dest.join(name))?;
        }
        return Ok(());
    }
    std::fs::copy(src, dest)
        .with_context(|| format!("failed copying {} -> {}", src.display(), dest.display()))?;
    Ok(())
}

fn sanitize_single_path_component(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        bail!("invalid path component: {raw:?}");
    }
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod staged_attachment_tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn make_temp_manager(name: &str) -> (PathBuf, WorktreeManager) {
        let root = std::env::temp_dir().join(format!(
            "args0-wt-staged-{}-{}-{}",
            name,
            std::process::id(),
            Uuid::new_v4()
        ));
        let repo = root.join("repo");
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&worktrees).unwrap();
        let mgr = WorktreeManager::new(repo, worktrees);
        (root, mgr)
    }

    #[test]
    fn cleanup_staged_attachments_for_conversation_is_isolated() {
        let (root, mgr) = make_temp_manager("isolated");
        let wt = mgr.repo_root.clone();
        let f1 = mgr.stage_attachment_bytes(&wt, "conv-a", "1-doc.txt", b"hello a").unwrap();
        let f2 = mgr.stage_attachment_bytes(&wt, "conv-b", "2-doc.txt", b"hello b").unwrap();
        assert!(f1.is_file());
        assert!(f2.is_file());

        let removed = mgr.cleanup_staged_attachments_for_conversation(&wt, "conv-a").unwrap();
        assert_eq!(removed, 1);
        assert!(!f1.exists());
        assert!(f2.is_file());

        let removed_b = mgr.cleanup_staged_attachments_for_conversation(&wt, "conv-b").unwrap();
        assert_eq!(removed_b, 1);
        assert!(!mgr.staged_attachments_dir(&wt).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sweep_staged_attachments_enforces_ttl_lru_active_skip_and_symlink_safety() {
        let (root, mgr) = make_temp_manager("sweep");
        let wt_active = mgr.worktrees_dir.join("thread-active");
        let wt_idle = mgr.worktrees_dir.join("thread-idle");
        std::fs::create_dir_all(&wt_active).unwrap();
        std::fs::create_dir_all(&wt_idle).unwrap();

        let active_file = mgr
            .stage_attachment_bytes(&wt_active, "conv-1", "a.txt", b"1234567890")
            .unwrap();
        let idle_1 = mgr
            .stage_attachment_bytes(&wt_idle, "conv-2", "1.txt", b"aaaaaaaaaa")
            .unwrap();
        let idle_2 = mgr
            .stage_attachment_bytes(&wt_idle, "conv-2", "2.txt", b"bbbbbbbbbb")
            .unwrap();

        // Symlink inside idle conversation dir should never be followed or deleted.
        #[cfg(unix)]
        let symlink_target = root.join("outside.txt");
        #[cfg(unix)]
        {
            std::fs::write(&symlink_target, b"keep-me").unwrap();
            let link_path = mgr
                .staged_attachments_for_conversation(&wt_idle, "conv-2")
                .unwrap()
                .join("link.txt");
            std::os::unix::fs::symlink(&symlink_target, &link_path).unwrap();
        }

        let mut active = HashSet::new();
        active.insert("thread-active".to_string());

        // Enforce 12-byte cap: one of the two 10-byte idle files must be evicted by LRU.
        let r1 = mgr
            .sweep_staged_attachments_at(Duration::from_secs(3600), 12, &active, SystemTime::now())
            .unwrap();
        assert_eq!(r1.skipped_active_worktrees, 1);
        assert_eq!(r1.deleted_lru_files, 1);
        assert!(active_file.is_file());
        assert_eq!(idle_1.exists() as u8 + idle_2.exists() as u8, 1);

        // Advance clock past TTL: remaining idle file is evicted by TTL, active still skipped.
        let future = SystemTime::now() + Duration::from_secs(7200);
        let r2 = mgr
            .sweep_staged_attachments_at(Duration::from_secs(3600), 1024, &active, future)
            .unwrap();
        assert_eq!(r2.skipped_active_worktrees, 1);
        assert_eq!(r2.deleted_ttl_files, 1);
        assert!(active_file.is_file());
        assert!(!idle_1.exists() && !idle_2.exists());
        #[cfg(unix)]
        assert!(symlink_target.is_file());

        let _ = std::fs::remove_dir_all(&root);
    }
}
