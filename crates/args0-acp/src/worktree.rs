use anyhow::{bail, Context, Result};
use args0_core::models::GitPolicy;
use args0_core::policy::{classify_path, normalize_rel_path, PathPolicyStatus};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::process::Command;
use uuid::Uuid;

const EMPTY_TREE_SHA: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffFileStat {
    pub path: String,
    pub additions: u64,
    pub deletions: u64,
    pub binary: bool,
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub slug: String,
    pub path: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub dirty_files: usize,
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
    pub total_additions: u64,
    pub total_deletions: u64,
    pub ahead_of_repo_head: usize,
    pub committed_diff: String,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromoteResult {
    pub mode: PromoteMode,
    pub worktree: String,
    pub target_branch: String,
    pub commit_sha: String,
    pub commit_short: String,
    pub files: Vec<String>,
}

/// Manages isolated git worktrees and captures per-turn unified diffs
/// (including modified, deleted, and untracked files without mutating `.git/index`).
#[derive(Debug, Clone)]
pub struct WorktreeManager {
    repo_root: PathBuf,
    worktrees_dir: PathBuf,
}

impl WorktreeManager {
    pub fn new(repo_root: impl AsRef<Path>, worktrees_dir: impl AsRef<Path>) -> Self {
        Self {
            repo_root: repo_root.as_ref().to_path_buf(),
            worktrees_dir: worktrees_dir.as_ref().to_path_buf(),
        }
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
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
        let safe_slug = sanitize_slug(slug);
        std::fs::create_dir_all(&self.worktrees_dir)?;

        if matches!(policy, GitPolicy::WorkspaceRepo) {
            return self.prepare_workspace_repo().await;
        }

        if !self.has_valid_head().await {
            if matches!(policy, GitPolicy::Scratch) {
                let scratch_dir = self.worktrees_dir.join(&safe_slug);
                if scratch_dir.exists() {
                    let _ = std::fs::remove_dir_all(&scratch_dir);
                }
                std::fs::create_dir_all(&scratch_dir)?;
                return Ok(WorktreeHandle {
                    slug: safe_slug,
                    path: scratch_dir,
                    base_commit: None,
                    is_git: false,
                    ephemeral: true,
                });
            }
            return Ok(WorktreeHandle {
                slug: safe_slug,
                path: self.repo_root.clone(),
                base_commit: None,
                is_git: false,
                ephemeral: false,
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
                if !wt_path.join(".git").exists() {
                    if wt_path.exists() {
                        let _ = std::fs::remove_dir_all(&wt_path);
                    }
                    self.git_worktree_add_detached(&wt_path).await?;
                }
                Ok(WorktreeHandle {
                    slug: safe_slug,
                    path: wt_path,
                    base_commit,
                    is_git: true,
                    ephemeral: false,
                })
            }
            GitPolicy::BranchAuto => {
                let branch = format!("args0/{safe_slug}");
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
                }
                Ok(WorktreeHandle {
                    slug: safe_slug,
                    path: wt_path,
                    base_commit,
                    is_git: true,
                    ephemeral: false,
                })
            }
            GitPolicy::Scratch => {
                if wt_path.exists() {
                    let _ = self.cleanup_worktree(&wt_path).await;
                }
                self.git_worktree_add_detached(&wt_path).await?;
                Ok(WorktreeHandle {
                    slug: safe_slug,
                    path: wt_path,
                    base_commit,
                    is_git: true,
                    ephemeral: true,
                })
            }
            GitPolicy::WorkspaceRepo => unreachable!(),
        }
    }

    async fn prepare_workspace_repo(&self) -> Result<WorktreeHandle> {
        let ws_path = self.worktrees_dir.join("workspace-repo");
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
        })
    }

    async fn git_worktree_add_detached(&self, wt_path: &Path) -> Result<()> {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "add", "--detach"])
            .arg(wt_path)
            .arg("HEAD")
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
        std::fs::create_dir_all(&self.worktrees_dir)?;
        let tmp_idx = self.worktrees_dir.join(format!(".tmp-idx-{}", Uuid::new_v4()));
        let res = self.snapshot_tree_inner(worktree_path, &tmp_idx).await;
        let _ = std::fs::remove_file(&tmp_idx);
        res
    }

    async fn snapshot_tree_inner(&self, worktree_path: &Path, tmp_idx: &Path) -> Result<String> {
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

        let add = Command::new("git")
            .arg("-C")
            .arg(worktree_path)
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

        let diff_out = Command::new("git")
            .arg("-C")
            .arg(worktree_path)
            .args(["diff", "--no-color", "--no-ext-diff", from_tree, to_tree])
            .output()
            .await
            .context("failed running git diff")?;
        if !diff_out.status.success() {
            anyhow::bail!(
                "git diff failed: {}",
                String::from_utf8_lossy(&diff_out.stderr)
            );
        }
        let unified_diff = String::from_utf8_lossy(&diff_out.stdout).into_owned();

        let numstat_out = Command::new("git")
            .arg("-C")
            .arg(worktree_path)
            .args(["diff", "--numstat", "--no-ext-diff", from_tree, to_tree])
            .output()
            .await
            .context("failed running git diff --numstat")?;
        let numstat_raw = String::from_utf8_lossy(&numstat_out.stdout);

        let mut files = Vec::new();
        let mut total_additions = 0u64;
        let mut total_deletions = 0u64;
        for line in numstat_raw.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 3 {
                continue;
            }
            let binary = parts[0] == "-" || parts[1] == "-";
            let additions = if binary {
                0
            } else {
                parts[0].parse::<u64>().unwrap_or(0)
            };
            let deletions = if binary {
                0
            } else {
                parts[1].parse::<u64>().unwrap_or(0)
            };
            total_additions += additions;
            total_deletions += deletions;
            files.push(DiffFileStat {
                path: parts[2..].join("\t"),
                additions,
                deletions,
                binary,
            });
        }

        Ok(TurnDiff {
            unified_diff,
            files,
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

    pub async fn list_worktrees(&self) -> Result<Vec<WorktreeInfo>> {
        let mut out = Vec::new();
        if !self.worktrees_dir.is_dir() {
            return Ok(out);
        }
        let Ok(entries) = std::fs::read_dir(&self.worktrees_dir) else {
            return Ok(out);
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let slug = entry.file_name().to_string_lossy().into_owned();
            if slug.starts_with('.') || !path.is_dir() || !path.join(".git").exists() {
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

            let branch = Command::new("git")
                .arg("-C")
                .arg(&path)
                .args(["rev-parse", "--abbrev-ref", "HEAD"])
                .output()
                .await
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());

            let dirty_files = porcelain_status(&path)
                .await
                .map(|v| v.len())
                .unwrap_or(0);

            out.push(WorktreeInfo {
                slug,
                path: path.to_string_lossy().into_owned(),
                branch,
                head,
                dirty_files,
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
            });
        }
        let branch = git_branch_in(&self.repo_root).await;
        let is_detached = branch.as_deref() == Some("HEAD");
        let head = head_commit_in(&self.repo_root).await;
        let head_short = head.as_deref().map(|h| h.chars().take(8).collect());
        let dirty_files = porcelain_status(&self.repo_root)
            .await
            .map(|v| v.len())
            .unwrap_or(0);
        Ok(RepoStatusInfo {
            is_git: true,
            branch,
            head,
            head_short,
            is_detached,
            is_clean: dirty_files == 0,
            dirty_files,
        })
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
                total_additions: 0,
                total_deletions: 0,
                ahead_of_repo_head: 0,
                committed_diff: String::new(),
                repo_status,
            });
        }

        let branch = git_branch_in(&wt_path).await;
        let is_detached = branch.as_deref() == Some("HEAD");
        let head = head_commit_in(&wt_path).await;
        let head_short = head.as_deref().map(|h| h.chars().take(8).collect());
        let status_entries = porcelain_status(&wt_path).await?;

        let (unified_diff, stat_map, total_additions, total_deletions) = if !status_entries.is_empty()
        {
            let cur_tree = self.snapshot_tree(&wt_path).await?;
            let base_ref = head.as_deref().unwrap_or(EMPTY_TREE_SHA);
            let turn_diff = self
                .diff_trees(&wt_path, base_ref, &cur_tree, head.clone())
                .await?;
            let mut map = HashMap::new();
            for f in turn_diff.files {
                map.insert(normalize_rel_path(&f.path), f);
            }
            (
                turn_diff.unified_diff,
                map,
                turn_diff.total_additions,
                turn_diff.total_deletions,
            )
        } else {
            (String::new(), HashMap::new(), 0, 0)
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
        let mut committed_diff = String::new();
        if slug != "workspace-repo" {
            if let (Some(ref repo_head), Some(ref wt_head)) = (&repo_status.head, &head) {
                if repo_head != wt_head {
                    let count_out = Command::new("git")
                        .arg("-C")
                        .arg(&wt_path)
                        .args(["rev-list", "--count", &format!("{repo_head}..HEAD")])
                        .output()
                        .await;
                    if let Ok(out) = count_out {
                        if out.status.success() {
                            ahead_of_repo_head = String::from_utf8_lossy(&out.stdout)
                                .trim()
                                .parse::<usize>()
                                .unwrap_or(0);
                        }
                    }
                    if ahead_of_repo_head > 0 {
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
                                committed_diff =
                                    String::from_utf8_lossy(&diff_out.stdout).into_owned();
                            }
                        }
                    }
                }
            }
        }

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
            total_additions,
            total_deletions,
            ahead_of_repo_head,
            committed_diff,
            repo_status,
        })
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

        let approved_files = validate_and_select_files(
            &wt_path,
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
        let wt_path = self.resolve_worktree_path(slug)?;
        if !wt_path.join(".git").exists() {
            bail!("worktree `{slug}` is not a git repository");
        }

        match mode {
            PromoteMode::Branch => {
                let status_entries = porcelain_status(&wt_path).await?;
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

                let status_entries = porcelain_status(&wt_path).await?;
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
                    let cp_out = Command::new("git")
                        .arg("-C")
                        .arg(&self.repo_root)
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

                let new_head = head_commit_in(&self.repo_root)
                    .await
                    .context("missing repo HEAD after promote")?;
                let commit_short = new_head.chars().take(8).collect();
                Ok(PromoteResult {
                    mode: PromoteMode::Head,
                    worktree: slug.to_string(),
                    target_branch: repo_branch,
                    commit_sha: new_head,
                    commit_short,
                    files: promoted_files,
                })
            }
        }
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
        Ok(())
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

async fn porcelain_status(dir: &Path) -> Result<Vec<(String, String)>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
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
    selected_files: &[String],
    allowed_paths: &[String],
    ignore_paths: &[String],
    allow_outside_allowed: bool,
) -> Result<Vec<String>> {
    let dirty = porcelain_status(wt_path).await?;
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

async fn git_commit_with_identity_fallback(dir: &Path, message: &str) -> Result<()> {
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

fn sanitize_slug(slug: &str) -> String {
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
}
