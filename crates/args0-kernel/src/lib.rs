use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// Embedded COW-forking Python kernel worker source so single-binary deployments
/// never require a separate `kernels/` directory on disk.
pub const PYTHON_WORKER_SOURCE: &str = include_str!("../../../kernels/python/worker.py");

/// Writes the embedded Python kernel worker into `runtime_dir/python_worker.py`
/// atomically if missing or stale, returning its path.
pub fn ensure_embedded_worker(runtime_dir: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(runtime_dir).with_context(|| {
        format!(
            "failed creating kernel runtime dir {}",
            runtime_dir.display()
        )
    })?;
    let worker_path = runtime_dir.join("python_worker.py");
    let needs_write = match std::fs::read_to_string(&worker_path) {
        Ok(existing) => existing != PYTHON_WORKER_SOURCE,
        Err(_) => true,
    };
    if needs_write {
        let tmp_path = runtime_dir.join(format!("python_worker.{}.tmp", std::process::id()));
        std::fs::write(&tmp_path, PYTHON_WORKER_SOURCE)?;
        std::fs::rename(&tmp_path, &worker_path)?;
    }
    Ok(worker_path)
}

/// Resolves the Python executable for a project:
/// 1. Explicit `configured` path (resolving relative paths under `project_root` if present).
/// 2. Project virtualenvs (`.venv/bin/python3`, `.venv/bin/python`, `venv/bin/python3`, `venv/bin/python`).
/// 3. Fallback to `python3` in `PATH`.
pub fn resolve_python_bin(project_root: &Path, configured: Option<&str>) -> String {
    if let Some(raw) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        let p = Path::new(raw);
        if p.is_relative() {
            let candidate = project_root.join(p);
            if candidate.is_file() {
                return candidate.to_string_lossy().into_owned();
            }
        }
        return raw.to_string();
    }

    for rel in [
        ".venv/bin/python3",
        ".venv/bin/python",
        "venv/bin/python3",
        "venv/bin/python",
    ] {
        let candidate = project_root.join(rel);
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }

    "python3".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BindingInfo {
    pub name: String,
    pub kind: String,
    pub summary: String,
    #[serde(default)]
    pub size_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecResult {
    pub stdout: String,
    pub stderr: String,
    #[serde(default)]
    pub value: Option<String>,
    pub error: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub bindings: Vec<BindingInfo>,
    #[serde(default)]
    pub fork_terminated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForkInfo {
    pub fork_id: String,
    pub pid: u32,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub exec_count: u64,
    #[serde(default)]
    pub bindings: Vec<BindingInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KernelInfo {
    pub pid: u32,
    pub python_version: String,
    pub executable: String,
    pub cwd: String,
    #[serde(default)]
    pub bindings: Vec<BindingInfo>,
    #[serde(default)]
    pub forks: Vec<ForkInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PromoteFailure {
    pub name: String,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromoteBindingsResult {
    pub fork_id: String,
    #[serde(default)]
    pub promoted: Vec<String>,
    #[serde(default)]
    pub failed: Vec<PromoteFailure>,
    #[serde(default)]
    pub main_bindings: Vec<BindingInfo>,
    #[serde(default)]
    pub fork_bindings: Vec<BindingInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BindingDetail {
    pub found: bool,
    pub name: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub module: Option<String>,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub repr: String,
    #[serde(default)]
    pub size_hint: Option<String>,
    #[serde(default)]
    pub length: Option<usize>,
    #[serde(default)]
    pub shape: Option<Vec<usize>>,
    #[serde(default)]
    pub dtype: Option<String>,
    #[serde(default)]
    pub doc: Option<String>,
    #[serde(default)]
    pub attributes: Vec<String>,
}

/// Kernel-agnostic interface. Any runtime (Python COW-fork, Julia, R, remote GPU
/// worker) plugs in by implementing this trait over the 4-byte length-prefixed
/// JSON wire protocol.
#[async_trait]
pub trait KernelDriver: Send + Sync {
    async fn exec_main(&mut self, code: &str) -> Result<ExecResult>;
    async fn exec_main_with_timeout(
        &mut self,
        code: &str,
        timeout_secs: Option<u64>,
    ) -> Result<ExecResult>;
    async fn create_fork(&mut self) -> Result<String>;
    async fn create_fork_labeled(&mut self, label: Option<&str>) -> Result<ForkInfo>;
    async fn exec_fork(&mut self, fork_id: &str, code: &str) -> Result<ExecResult>;
    async fn exec_fork_with_timeout(
        &mut self,
        fork_id: &str,
        code: &str,
        timeout_secs: Option<u64>,
    ) -> Result<ExecResult>;
    async fn close_fork(&mut self, fork_id: &str) -> Result<()>;
    async fn promote_bindings(
        &mut self,
        fork_id: &str,
        names: &[String],
    ) -> Result<PromoteBindingsResult>;
    async fn inspect_binding(
        &mut self,
        fork_id: Option<&str>,
        name: &str,
    ) -> Result<BindingDetail>;
    async fn status(&mut self) -> Result<KernelInfo>;
    async fn list_forks(&mut self) -> Result<Vec<ForkInfo>>;
    async fn reset_main(&mut self) -> Result<()>;
}

/// Manages a length-prefixed JSON subprocess kernel (e.g., `kernels/python/worker.py`).
pub struct StdioKernel {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    default_timeout_secs: u64,
}

impl StdioKernel {
    pub async fn spawn_python(
        python_bin: &str,
        worker_script: &Path,
        cwd: &Path,
    ) -> Result<Self> {
        Self::spawn_python_with_timeout(python_bin, worker_script, cwd, 60).await
    }

    pub async fn spawn_python_with_timeout(
        python_bin: &str,
        worker_script: &Path,
        cwd: &Path,
        default_timeout_secs: u64,
    ) -> Result<Self> {
        let mut child = Command::new(python_bin)
            .arg("-u")
            .arg(worker_script)
            .current_dir(cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("failed spawning python kernel `{python_bin}`"))?;

        let stdin = child.stdin.take().context("missing kernel stdin")?;
        let stdout = child.stdout.take().context("missing kernel stdout")?;
        Ok(Self {
            child,
            stdin,
            stdout,
            default_timeout_secs,
        })
    }

    pub async fn spawn_embedded_python(
        python_bin: &str,
        runtime_dir: &Path,
        cwd: &Path,
        default_timeout_secs: u64,
    ) -> Result<Self> {
        let worker_script = ensure_embedded_worker(runtime_dir)?;
        Self::spawn_python_with_timeout(python_bin, &worker_script, cwd, default_timeout_secs).await
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    async fn roundtrip_raw(&mut self, req: &serde_json::Value) -> Result<serde_json::Value> {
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

    async fn roundtrip(&mut self, req: &serde_json::Value) -> Result<serde_json::Value> {
        let timeout_secs = self.default_timeout_secs.max(5) + 5;
        self.roundtrip_with_timeout(req, Duration::from_secs(timeout_secs))
            .await
    }

    pub async fn roundtrip_with_timeout(
        &mut self,
        req: &serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value> {
        tokio::time::timeout(timeout, self.roundtrip_raw(req))
            .await
            .with_context(|| format!("kernel roundtrip timed out after {}s", timeout.as_secs()))?
    }

    pub async fn shutdown(mut self) -> Result<()> {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        Ok(())
    }
}

fn check_op_error(val: &serde_json::Value) -> Result<()> {
    if let Some(err) = val.get("error").and_then(|v| v.as_str()) {
        if !err.is_empty() {
            bail!("{err}");
        }
    }
    Ok(())
}

#[async_trait]
impl KernelDriver for StdioKernel {
    async fn exec_main(&mut self, code: &str) -> Result<ExecResult> {
        self.exec_main_with_timeout(code, None).await
    }

    async fn exec_main_with_timeout(
        &mut self,
        code: &str,
        timeout_secs: Option<u64>,
    ) -> Result<ExecResult> {
        let effective = timeout_secs.or(Some(self.default_timeout_secs));
        let outer = Duration::from_secs(effective.unwrap_or(60).max(1) + 5);
        let resp = self
            .roundtrip_with_timeout(
                &serde_json::json!({
                    "op": "exec_main",
                    "code": code,
                    "timeout_secs": effective,
                }),
                outer,
            )
            .await?;
        Ok(serde_json::from_value(resp)?)
    }

    async fn create_fork(&mut self) -> Result<String> {
        Ok(self.create_fork_labeled(None).await?.fork_id)
    }

    async fn create_fork_labeled(&mut self, label: Option<&str>) -> Result<ForkInfo> {
        let resp = self
            .roundtrip(&serde_json::json!({ "op": "fork", "label": label }))
            .await?;
        check_op_error(&resp)?;
        serde_json::from_value(resp).context("invalid kernel fork response")
    }

    async fn exec_fork(&mut self, fork_id: &str, code: &str) -> Result<ExecResult> {
        self.exec_fork_with_timeout(fork_id, code, None).await
    }

    async fn exec_fork_with_timeout(
        &mut self,
        fork_id: &str,
        code: &str,
        timeout_secs: Option<u64>,
    ) -> Result<ExecResult> {
        let effective = timeout_secs.or(Some(self.default_timeout_secs));
        let outer = Duration::from_secs(effective.unwrap_or(60).max(1) + 5);
        let resp = self
            .roundtrip_with_timeout(
                &serde_json::json!({
                    "op": "exec_fork",
                    "fork_id": fork_id,
                    "code": code,
                    "timeout_secs": effective,
                }),
                outer,
            )
            .await?;
        Ok(serde_json::from_value(resp)?)
    }

    async fn close_fork(&mut self, fork_id: &str) -> Result<()> {
        let resp = self
            .roundtrip(&serde_json::json!({
                "op": "close_fork",
                "fork_id": fork_id
            }))
            .await?;
        check_op_error(&resp)?;
        Ok(())
    }

    async fn promote_bindings(
        &mut self,
        fork_id: &str,
        names: &[String],
    ) -> Result<PromoteBindingsResult> {
        let resp = self
            .roundtrip(&serde_json::json!({
                "op": "promote",
                "fork_id": fork_id,
                "names": names,
            }))
            .await?;
        check_op_error(&resp)?;
        serde_json::from_value(resp).context("invalid kernel promote response")
    }

    async fn inspect_binding(
        &mut self,
        fork_id: Option<&str>,
        name: &str,
    ) -> Result<BindingDetail> {
        let resp = self
            .roundtrip(&serde_json::json!({
                "op": "inspect",
                "fork_id": fork_id,
                "name": name,
            }))
            .await?;
        check_op_error(&resp)?;
        serde_json::from_value(resp).context("invalid kernel inspect response")
    }

    async fn status(&mut self) -> Result<KernelInfo> {
        let resp = self
            .roundtrip(&serde_json::json!({ "op": "status" }))
            .await?;
        check_op_error(&resp)?;
        serde_json::from_value(resp).context("invalid kernel status response")
    }

    async fn list_forks(&mut self) -> Result<Vec<ForkInfo>> {
        let resp = self
            .roundtrip(&serde_json::json!({ "op": "list_forks" }))
            .await?;
        check_op_error(&resp)?;
        #[derive(Deserialize)]
        struct Resp {
            forks: Vec<ForkInfo>,
        }
        let parsed: Resp = serde_json::from_value(resp)?;
        Ok(parsed.forks)
    }

    async fn reset_main(&mut self) -> Result<()> {
        let resp = self
            .roundtrip(&serde_json::json!({ "op": "reset_main" }))
            .await?;
        check_op_error(&resp)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "args0-kernel-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resolves_project_venv_and_explicit_python_bin() {
        let root = temp_dir("resolve-py");
        assert_eq!(resolve_python_bin(&root, None), "python3");

        let venv_py = root.join(".venv/bin/python3");
        std::fs::create_dir_all(venv_py.parent().unwrap()).unwrap();
        std::fs::write(&venv_py, "#!/bin/sh\n").unwrap();
        assert_eq!(
            resolve_python_bin(&root, None),
            venv_py.to_string_lossy().as_ref()
        );

        let custom_rel = root.join("custom/py");
        std::fs::create_dir_all(custom_rel.parent().unwrap()).unwrap();
        std::fs::write(&custom_rel, "#!/bin/sh\n").unwrap();
        assert_eq!(
            resolve_python_bin(&root, Some("custom/py")),
            custom_rel.to_string_lossy().as_ref()
        );
        assert_eq!(
            resolve_python_bin(&root, Some("/usr/bin/python3.12")),
            "/usr/bin/python3.12"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn embedded_worker_executes_imports_cwd_and_isolates_forks() {
        let root = temp_dir("cow-exec");
        let project_dir = root.join("proj");
        let runtime_dir = root.join("runtime");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(project_dir.join("local_mod.py"), "FACTOR = 7\n").unwrap();

        let mut kernel = StdioKernel::spawn_embedded_python("python3", &runtime_dir, &project_dir, 30)
            .await
            .unwrap();
        assert!(kernel.is_alive());

        let info = kernel.status().await.unwrap();
        assert!(info.pid > 0);
        assert!(info.bindings.is_empty());

        let r1 = kernel
            .exec_main("import local_mod\nx = local_mod.FACTOR * 2\nx + 1")
            .await
            .unwrap();
        assert_eq!(r1.error, None);
        assert_eq!(r1.value.as_deref(), Some("15"));
        assert!(r1.bindings.iter().any(|b| b.name == "x" && b.summary == "14"));

        let f1 = kernel.create_fork_labeled(Some("referee-null")).await.unwrap();
        let f2 = kernel.create_fork_labeled(Some("ablation")).await.unwrap();
        assert_eq!(f1.label.as_deref(), Some("referee-null"));

        // Mutate x in fork 1; main and fork 2 must stay isolated.
        let rf1 = kernel
            .exec_fork(&f1.fork_id, "x = 999\nsummary = {'gain': 0.42}\nbad_fn = lambda v: v\nprint('hi from fork')")
            .await
            .unwrap();
        assert_eq!(rf1.error, None);
        assert!(rf1.stdout.contains("hi from fork"));

        // Closing fork 1 must not break fork 2 (tests FD hygiene).
        let f1_id = f1.fork_id.clone();
        // First test promote from f1 before closing it.
        let prom = kernel
            .promote_bindings(&f1_id, &["summary".into(), "bad_fn".into(), "missing_var".into()])
            .await
            .unwrap();
        assert_eq!(prom.promoted, vec!["summary".to_string()]);
        assert_eq!(prom.failed.len(), 2);
        assert!(prom.main_bindings.iter().any(|b| b.name == "summary"));

        kernel.close_fork(&f1_id).await.unwrap();

        let rf2 = kernel.exec_fork(&f2.fork_id, "x").await.unwrap();
        assert_eq!(rf2.error, None);
        assert_eq!(rf2.value.as_deref(), Some("14"));

        // Main x is still 14, while promoted summary is available in main.
        let main_check = kernel.exec_main("(x, summary['gain'])").await.unwrap();
        assert_eq!(main_check.value.as_deref(), Some("(14, 0.42)"));

        // Inspect binding in main and in fork 2.
        let det = kernel.inspect_binding(None, "summary").await.unwrap();
        assert!(det.found);
        assert_eq!(det.kind, "dict");
        assert_eq!(det.length, Some(1));

        let det_fork = kernel.inspect_binding(Some(&f2.fork_id), "x").await.unwrap();
        assert!(det_fork.found);
        assert_eq!(det_fork.repr, "14");

        let forks_now = kernel.list_forks().await.unwrap();
        assert_eq!(forks_now.len(), 1);
        assert_eq!(forks_now[0].fork_id, f2.fork_id);

        kernel.reset_main().await.unwrap();
        let after_reset = kernel.status().await.unwrap();
        assert!(after_reset.bindings.is_empty());
        assert!(after_reset.forks.is_empty());

        kernel.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn recovers_from_timeout_in_main_and_fork() {
        let root = temp_dir("timeout");
        let runtime_dir = root.join("runtime");
        let mut kernel = StdioKernel::spawn_embedded_python("python3", &runtime_dir, &root, 10)
            .await
            .unwrap();

        let f = kernel.create_fork_labeled(Some("hang")).await.unwrap();
        let res = kernel
            .exec_fork_with_timeout(&f.fork_id, "while True:\n    pass", Some(1))
            .await
            .unwrap();
        assert!(res.error.as_deref().unwrap_or("").contains("timed out"));

        // Main kernel remains healthy after fork timeout.
        let main_res = kernel.exec_main("1 + 2").await.unwrap();
        assert_eq!(main_res.error, None);
        assert_eq!(main_res.value.as_deref(), Some("3"));

        let main_timeout = kernel
            .exec_main_with_timeout("while True:\n    pass", Some(1))
            .await
            .unwrap();
        assert!(main_timeout
            .error
            .as_deref()
            .unwrap_or("")
            .contains("timed out"));

        let still_ok = kernel.exec_main("'alive'").await.unwrap();
        assert_eq!(still_ok.value.as_deref(), Some("'alive'"));

        kernel.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}
