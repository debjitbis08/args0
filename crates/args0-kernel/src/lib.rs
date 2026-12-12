use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecResult {
    pub stdout: String,
    pub stderr: String,
    pub error: Option<String>,
    #[serde(default)]
    pub bindings: Vec<BindingInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BindingInfo {
    pub name: String,
    pub kind: String,
    pub summary: String,
}

/// Kernel-agnostic interface. Any runtime (Python COW-fork, Julia, R, remote GPU
/// worker) plugs in by implementing this trait over the 4-byte length-prefixed
/// JSON wire protocol.
#[async_trait]
pub trait KernelDriver: Send + Sync {
    async fn exec_main(&mut self, code: &str) -> Result<ExecResult>;
    async fn create_fork(&mut self) -> Result<String>;
    async fn exec_fork(&mut self, fork_id: &str, code: &str) -> Result<ExecResult>;
    async fn close_fork(&mut self, fork_id: &str) -> Result<()>;
}

/// Manages a length-prefixed JSON subprocess kernel (e.g., `kernels/python/worker.py`).
pub struct StdioKernel {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl StdioKernel {
    pub async fn spawn_python(
        python_bin: &str,
        worker_script: &Path,
        cwd: &Path,
    ) -> Result<Self> {
        let mut child = Command::new(python_bin)
            .arg("-u")
            .arg(worker_script)
            .current_dir(cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .with_context(|| format!("failed spawning python kernel `{python_bin}`"))?;

        let stdin = child.stdin.take().context("missing kernel stdin")?;
        let stdout = child.stdout.take().context("missing kernel stdout")?;
        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    async fn roundtrip(&mut self, req: &serde_json::Value) -> Result<serde_json::Value> {
        let bytes = serde_json::to_vec(req)?;
        let len = (bytes.len() as u32).to_be_bytes();
        self.stdin.write_all(&len).await?;
        self.stdin.write_all(&bytes).await?;
        self.stdin.flush().await?;

        let mut header = [0u8; 4];
        self.stdout.read_exact(&mut header).await?;
        let resp_len = u32::from_be_bytes(header) as usize;
        let mut buf = vec![0u8; resp_len];
        self.stdout.read_exact(&mut buf).await?;
        let val: serde_json::Value = serde_json::from_slice(&buf)?;
        Ok(val)
    }

    pub async fn shutdown(mut self) -> Result<()> {
        let _ = self.child.kill().await;
        Ok(())
    }
}

#[async_trait]
impl KernelDriver for StdioKernel {
    async fn exec_main(&mut self, code: &str) -> Result<ExecResult> {
        let resp = self
            .roundtrip(&serde_json::json!({ "op": "exec_main", "code": code }))
            .await?;
        Ok(serde_json::from_value(resp)?)
    }

    async fn create_fork(&mut self) -> Result<String> {
        let resp = self
            .roundtrip(&serde_json::json!({ "op": "fork" }))
            .await?;
        resp.get("fork_id")
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            .context("kernel fork response missing fork_id")
    }

    async fn exec_fork(&mut self, fork_id: &str, code: &str) -> Result<ExecResult> {
        let resp = self
            .roundtrip(&serde_json::json!({
                "op": "exec_fork",
                "fork_id": fork_id,
                "code": code
            }))
            .await?;
        Ok(serde_json::from_value(resp)?)
    }

    async fn close_fork(&mut self, fork_id: &str) -> Result<()> {
        let _ = self
            .roundtrip(&serde_json::json!({
                "op": "close_fork",
                "fork_id": fork_id
            }))
            .await?;
        Ok(())
    }
}
