use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// Manages isolated git worktrees and captures unified diffs per agent turn.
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

    /// Creates or reuses an isolated detached git worktree for a thread/role.
    pub async fn ensure_worktree(&self, slug: &str) -> Result<PathBuf> {
        std::fs::create_dir_all(&self.worktrees_dir)?;
        let wt_path = self.worktrees_dir.join(slug);
        if wt_path.exists() {
            return Ok(wt_path);
        }

        let status = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "add", "--detach"])
            .arg(&wt_path)
            .arg("HEAD")
            .status()
            .await
            .context("failed running git worktree add")?;

        if !status.success() {
            anyhow::bail!("git worktree add failed with {status}");
        }
        Ok(wt_path)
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
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["rev-parse", "HEAD"])
            .output()
            .await
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }
}
