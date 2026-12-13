use anyhow::{Context, Result};
use args0_core::models::GitPolicy;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::process::Command;
use uuid::Uuid;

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

            let dirty_files = Command::new("git")
                .arg("-C")
                .arg(&path)
                .args(["status", "--porcelain"])
                .output()
                .await
                .ok()
                .filter(|o| o.status.success())
                .map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .count()
                })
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
}
