use crate::runner::protocol::{
    read_frame, write_frame, Hello, HelloAck, HubStreamFrame, RunnerDispatchOutcome,
    RunnerDispatchRequest, RunnerKernelOp, RunnerKernelReply, RunnerNodeStatus, RunnerRequest,
    RunnerResponse, RunnerStreamEvent, RunnerStreamFrame, RUNNER_CAP_TOOL_ISOLATION,
    RUNNER_PROTOCOL_VERSION,
};
use crate::runner::{
    BoxFuture, McpToolCallback, PermissionCallback, QuestionCallback, RunnerNode,
};
use anyhow::{bail, Context, Result};
use args0_acp::worktree::{WorktreeInfo, WorktreeStatusDetail};
use args0_core::config::{RunnerNodeConfig, RunnerTransport};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex};

struct PersistentProcConn {
    _child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

pub struct RemoteRunnerNode {
    config: RunnerNodeConfig,
    hub_project: String,
    persistent_rpc: AsyncMutex<Option<PersistentProcConn>>,
}

impl RemoteRunnerNode {
    pub fn new(config: RunnerNodeConfig, hub_project: String) -> Self {
        Self {
            config,
            hub_project,
            persistent_rpc: AsyncMutex::new(None),
        }
    }

    pub fn config(&self) -> &RunnerNodeConfig {
        &self.config
    }

    fn timeout_duration(&self) -> Duration {
        Duration::from_secs(self.config.timeout_secs.max(3))
    }

    async fn connect_tcp(&self, address: &str) -> Result<(TcpStream, HelloAck)> {
        let dur = self.timeout_duration();
        let mut stream = tokio::time::timeout(dur, TcpStream::connect(address))
            .await
            .with_context(|| format!("timed out connecting to runner `{address}`"))?
            .with_context(|| format!("failed connecting to runner `{address}`"))?;
        let _ = stream.set_nodelay(true);
        let ack = {
            let (mut r, mut w) = stream.split();
            self.perform_handshake(&mut r, &mut w).await?
        };
        Ok((stream, ack))
    }

    async fn spawn_stdio_proc(&self) -> Result<(Child, ChildStdin, ChildStdout, HelloAck)> {
        let mut cmd = match &self.config.transport {
            RunnerTransport::Ssh {
                destination,
                port,
                project_path,
                binary,
            } => {
                let mut c = Command::new("ssh");
                c.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"]);
                if let Some(p) = port {
                    c.arg("-p").arg(p.to_string());
                }
                let bin = binary
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("args0");
                let remote_cmd = format!(
                    "{} runner --stdio --project {}",
                    shell_quote(bin),
                    shell_quote_remote_path(project_path)
                );
                c.arg(destination).arg(remote_cmd);
                c
            }
            RunnerTransport::Stdio { program, args } => {
                let mut c = Command::new(program);
                c.args(args);
                c
            }
            RunnerTransport::Tcp { .. } => {
                bail!("internal error: spawn_stdio_proc called for tcp transport")
            }
        };

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed spawning runner transport for `{}`", self.config.id))?;
        let mut stdin = child.stdin.take().context("missing runner child stdin")?;
        let mut stdout = child.stdout.take().context("missing runner child stdout")?;

        let ack = match self.perform_handshake(&mut stdout, &mut stdin).await {
            Ok(ack) => ack,
            Err(err) => {
                let _ = child.kill().await;
                return Err(err);
            }
        };
        Ok((child, stdin, stdout, ack))
    }

    async fn perform_handshake<R, W>(&self, reader: &mut R, writer: &mut W) -> Result<HelloAck>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let dur = self.timeout_duration();
        let hello = Hello {
            protocol_version: RUNNER_PROTOCOL_VERSION.to_string(),
            auth_token: self.config.resolve_auth_token(),
            hub_project: self.hub_project.clone(),
        };
        tokio::time::timeout(dur, write_frame(writer, &hello))
            .await
            .context("runner handshake write timed out")??;
        let ack: HelloAck = tokio::time::timeout(dur, read_frame(reader))
            .await
            .context("runner handshake read timed out")??
            .context("runner closed connection during handshake")?;
        if !ack.ok {
            bail!(
                "{}",
                ack.error
                    .unwrap_or_else(|| "runner rejected handshake".to_string())
            );
        }
        Ok(ack)
    }

    async fn rpc(&self, req: RunnerRequest) -> Result<RunnerResponse> {
        if !self.config.enabled {
            bail!("runner node `{}` is disabled", self.config.id);
        }
        let dur = self.timeout_duration();
        match &self.config.transport {
            RunnerTransport::Tcp { address } => {
                let (mut stream, _ack) = self.connect_tcp(address).await?;
                tokio::time::timeout(dur, write_frame(&mut stream, &req))
                    .await
                    .context("runner RPC write timed out")??;
                let resp: RunnerResponse = tokio::time::timeout(dur, read_frame(&mut stream))
                    .await
                    .context("runner RPC read timed out")??
                    .context("runner closed connection before responding")?;
                Ok(resp)
            }
            RunnerTransport::Ssh { .. } | RunnerTransport::Stdio { .. } => {
                let mut guard = self.persistent_rpc.lock().await;
                let had_cached = guard.is_some();
                if guard.is_none() {
                    let (child, stdin, stdout, _ack) = self.spawn_stdio_proc().await?;
                    *guard = Some(PersistentProcConn {
                        _child: child,
                        stdin,
                        stdout,
                    });
                }

                let attempt = {
                    let conn = guard.as_mut().unwrap();
                    Self::send_recv_proc(conn, &req, dur).await
                };
                match attempt {
                    Ok(resp) => Ok(resp),
                    Err(first_err) if had_cached => {
                        // Cached persistent SSH/stdio connection died; reconnect once cleanly.
                        *guard = None;
                        let (child, stdin, stdout, _ack) = self.spawn_stdio_proc().await?;
                        *guard = Some(PersistentProcConn {
                            _child: child,
                            stdin,
                            stdout,
                        });
                        let conn = guard.as_mut().unwrap();
                        Self::send_recv_proc(conn, &req, dur)
                            .await
                            .with_context(|| format!("retry failed after: {first_err}"))
                    }
                    Err(err) => {
                        *guard = None;
                        Err(err)
                    }
                }
            }
        }
    }

    async fn send_recv_proc(
        conn: &mut PersistentProcConn,
        req: &RunnerRequest,
        dur: Duration,
    ) -> Result<RunnerResponse> {
        tokio::time::timeout(dur, write_frame(&mut conn.stdin, req))
            .await
            .context("runner stdio RPC write timed out")??;
        let resp: RunnerResponse = tokio::time::timeout(dur, read_frame(&mut conn.stdout))
            .await
            .context("runner stdio RPC read timed out")??
            .context("runner stdio process closed before responding")?;
        Ok(resp)
    }

    async fn drive_dispatch_stream<R, W>(
        &self,
        mut reader: R,
        writer: W,
        req: RunnerDispatchRequest,
        mut cancel_rx: watch::Receiver<bool>,
        event_tx: mpsc::UnboundedSender<RunnerStreamEvent>,
        perm_handler: PermissionCallback,
        question_handler: QuestionCallback,
        mcp_handler: McpToolCallback,
    ) -> Result<RunnerDispatchOutcome>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let writer_arc = Arc::new(AsyncMutex::new(writer));
        {
            let mut w = writer_arc.lock().await;
            write_frame(&mut *w, &RunnerRequest::Dispatch(req)).await?;
        }

        let (frame_tx, mut frame_rx) =
            mpsc::unbounded_channel::<Result<Option<RunnerStreamFrame>>>();
        let reader_task = tokio::spawn(async move {
            loop {
                match read_frame::<_, RunnerStreamFrame>(&mut reader).await {
                    Ok(Some(frame)) => {
                        let is_terminal = matches!(
                            frame,
                            RunnerStreamFrame::Finished(_) | RunnerStreamFrame::Error { .. }
                        );
                        if frame_tx.send(Ok(Some(frame))).is_err() || is_terminal {
                            break;
                        }
                    }
                    Ok(None) => {
                        let _ = frame_tx.send(Ok(None));
                        break;
                    }
                    Err(err) => {
                        let _ = frame_tx.send(Err(err));
                        break;
                    }
                }
            }
        });

        let mut cancel_sent = false;
        let mut cancel_deadline = Instant::now() + Duration::from_secs(86400);

        let result = loop {
            tokio::select! {
                maybe_msg = frame_rx.recv() => {
                    match maybe_msg {
                        Some(Ok(Some(RunnerStreamFrame::Event { event }))) => {
                            let _ = event_tx.send(event);
                        }
                        Some(Ok(Some(RunnerStreamFrame::PermissionRequest { request_id, request }))) => {
                            let w_arc = Arc::clone(&writer_arc);
                            let handler = Arc::clone(&perm_handler);
                            tokio::spawn(async move {
                                let decision = handler(request).await;
                                let mut w = w_arc.lock().await;
                                let _ = write_frame(
                                    &mut *w,
                                    &HubStreamFrame::PermissionResponse {
                                        request_id,
                                        decision,
                                    },
                                )
                                .await;
                            });
                        }
                        Some(Ok(Some(RunnerStreamFrame::QuestionRequest { request_id, prompt }))) => {
                            let w_arc = Arc::clone(&writer_arc);
                            let handler = Arc::clone(&question_handler);
                            tokio::spawn(async move {
                                let response = handler(prompt).await;
                                let mut w = w_arc.lock().await;
                                let _ = write_frame(
                                    &mut *w,
                                    &HubStreamFrame::QuestionResponse {
                                        request_id,
                                        response,
                                    },
                                )
                                .await;
                            });
                        }
                        Some(Ok(Some(RunnerStreamFrame::McpToolCall {
                            call_id,
                            tool_name,
                            arguments,
                            worktree_path,
                        }))) => {
                            let w_arc = Arc::clone(&writer_arc);
                            let handler = Arc::clone(&mcp_handler);
                            tokio::spawn(async move {
                                let reply = handler(tool_name, arguments, worktree_path).await;
                                let mut w = w_arc.lock().await;
                                // Decide with the writer held, right before writing, so a
                                // delivery released meanwhile is never transmitted.
                                let (result, delivery) = reply.into_sendable();
                                let sent = write_frame(
                                    &mut *w,
                                    &HubStreamFrame::McpToolResult { call_id, result },
                                )
                                .await;
                                if let Err(err) = &sent {
                                    tracing::warn!(error = %err, "Failed sending MCP tool result to remote runner");
                                }
                                if let Some(d) = delivery {
                                    d.settle(sent.is_ok());
                                }
                            });
                        }
                        Some(Ok(Some(RunnerStreamFrame::Finished(outcome)))) => {
                            break Ok(outcome);
                        }
                        Some(Ok(Some(RunnerStreamFrame::Error { message }))) => {
                            break Err(anyhow::anyhow!("remote runner `{}` error: {message}", self.config.id));
                        }
                        Some(Ok(None)) | None => {
                            break Err(anyhow::anyhow!("remote runner `{}` closed stream unexpectedly", self.config.id));
                        }
                        Some(Err(err)) => {
                            break Err(err);
                        }
                    }
                }
                changed = cancel_rx.changed(), if !cancel_sent => {
                    if changed.is_ok() && *cancel_rx.borrow() {
                        cancel_sent = true;
                        cancel_deadline = Instant::now() + Duration::from_secs(5);
                        let mut w = writer_arc.lock().await;
                        let _ = write_frame(&mut *w, &HubStreamFrame::Cancel).await;
                    } else if changed.is_err() {
                        cancel_sent = true;
                        cancel_deadline = Instant::now() + Duration::from_secs(86400);
                    }
                }
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(cancel_deadline)), if cancel_sent => {
                    break Err(anyhow::anyhow!("timed out waiting for remote runner `{}` to finish after cancel", self.config.id));
                }
            }
        };

        reader_task.abort();
        result
    }
}

impl RunnerNode for RemoteRunnerNode {
    fn id(&self) -> &str {
        &self.config.id
    }

    fn label(&self) -> &str {
        &self.config.name
    }

    fn is_local(&self) -> bool {
        false
    }

    fn probe(&self) -> BoxFuture<'_, Result<RunnerNodeStatus>> {
        Box::pin(async move {
            let started = Instant::now();
            match self.rpc(RunnerRequest::Probe).await? {
                RunnerResponse::Probe(mut status) => {
                    status.latency_ms = Some(started.elapsed().as_millis() as u64);
                    Ok(status)
                }
                RunnerResponse::Error { message } => bail!("{message}"),
                other => bail!("unexpected probe response from runner: {other:?}"),
            }
        })
    }

    fn execute_dispatch(
        &self,
        req: RunnerDispatchRequest,
        cancel_rx: watch::Receiver<bool>,
        event_tx: mpsc::UnboundedSender<RunnerStreamEvent>,
        perm_handler: PermissionCallback,
        question_handler: QuestionCallback,
        mcp_handler: McpToolCallback,
    ) -> BoxFuture<'_, Result<RunnerDispatchOutcome>> {
        Box::pin(async move {
            if !self.config.enabled {
                bail!("runner node `{}` is disabled", self.config.id);
            }
            match &self.config.transport {
                RunnerTransport::Tcp { address } => {
                    let (stream, ack) = self.connect_tcp(address).await?;
                    ensure_runner_isolation_capability(&self.config.id, &ack, &req.tool_isolation)?;
                    let (reader, writer) = tokio::io::split(stream);
                    self.drive_dispatch_stream(
                        reader,
                        writer,
                        req,
                        cancel_rx,
                        event_tx,
                        perm_handler,
                        question_handler,
                        mcp_handler,
                    )
                    .await
                }
                RunnerTransport::Ssh { .. } | RunnerTransport::Stdio { .. } => {
                    let (mut child, stdin, stdout, ack) = self.spawn_stdio_proc().await?;
                    if let Err(err) =
                        ensure_runner_isolation_capability(&self.config.id, &ack, &req.tool_isolation)
                    {
                        let _ = child.kill().await;
                        return Err(err);
                    }
                    self.drive_dispatch_stream(
                        stdout,
                        stdin,
                        req,
                        cancel_rx,
                        event_tx,
                        perm_handler,
                        question_handler,
                        mcp_handler,
                    )
                    .await
                }
            }
        })
    }

    fn delete_conversation<'a>(
        &'a self,
        conversation_id: &'a str,
        conversation_incarnation: Option<&'a str>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            match self.rpc(RunnerRequest::DeleteConversation {
                conversation_id: conversation_id.to_owned(),
                conversation_incarnation: conversation_incarnation.map(str::to_owned),
            }).await? {
                RunnerResponse::Ok => Ok(()),
                RunnerResponse::Error { message } => bail!("{message}"),
                other => bail!("unexpected delete_conversation response: {other:?}"),
            }
        })
    }

    fn reset_session<'a>(
        &'a self,
        conversation_id: &'a str,
        role: &'a str,
        binding_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            match self
                .rpc(RunnerRequest::ResetSession {
                    conversation_id: conversation_id.to_string(),
                    role: role.to_string(),
                    binding_id: binding_id.map(ToString::to_string),
                })
                .await?
            {
                RunnerResponse::Ok => Ok(()),
                RunnerResponse::Error { message } => bail!("{message}"),
                other => bail!("unexpected reset_session response: {other:?}"),
            }
        })
    }

    fn list_worktrees(&self) -> BoxFuture<'_, Result<Vec<WorktreeInfo>>> {
        Box::pin(async move {
            match self.rpc(RunnerRequest::ListWorktrees).await? {
                RunnerResponse::Worktrees { worktrees } => Ok(worktrees),
                RunnerResponse::Error { message } => bail!("{message}"),
                other => bail!("unexpected list_worktrees response: {other:?}"),
            }
        })
    }

    fn worktree_status<'a>(
        &'a self,
        slug: &'a str,
        allowed_paths: &'a [String],
        ignore_paths: &'a [String],
    ) -> BoxFuture<'a, Result<WorktreeStatusDetail>> {
        Box::pin(async move {
            match self
                .rpc(RunnerRequest::WorktreeStatus {
                    slug: slug.to_string(),
                    allowed_paths: allowed_paths.to_vec(),
                    ignore_paths: ignore_paths.to_vec(),
                })
                .await?
            {
                RunnerResponse::WorktreeStatus(detail) => Ok(detail),
                RunnerResponse::Error { message } => bail!("{message}"),
                other => bail!("unexpected worktree_status response: {other:?}"),
            }
        })
    }

    fn kernel_op(&self, op: RunnerKernelOp) -> BoxFuture<'_, Result<RunnerKernelReply>> {
        Box::pin(async move {
            match self.rpc(RunnerRequest::KernelOp(op)).await? {
                RunnerResponse::KernelReply(reply) => Ok(reply),
                RunnerResponse::Error { message } => bail!("{message}"),
                other => bail!("unexpected kernel_op response: {other:?}"),
            }
        })
    }
}

fn ensure_runner_isolation_capability(
    runner_id: &str,
    ack: &HelloAck,
    policy: &args0_core::models::ToolIsolationConfig,
) -> Result<()> {
    let needs_isolation = policy.mode != args0_core::models::ToolIsolationMode::Inherit
        || !policy.disallowed_tools.is_empty();
    if needs_isolation && !ack.supports_capability(RUNNER_CAP_TOOL_ISOLATION) {
        bail!(
            "remote runner `{runner_id}` does not advertise `{RUNNER_CAP_TOOL_ISOLATION}` capability; upgrade the runner binary or set `tool_isolation.mode = \"inherit\"` for this role"
        );
    }
    Ok(())
}

fn shell_quote(s: &str) -> String {
    let escaped = s.replace('\'', "'\\''");
    format!("'{escaped}'")
}

fn shell_quote_remote_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed == "~" {
        return "\"$HOME\"".to_string();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return format!("\"$HOME\"/{}", shell_quote(rest));
    }
    shell_quote(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use args0_core::models::{ToolIsolationConfig, ToolIsolationMode};

    fn ack_with_caps(caps: Vec<&str>) -> HelloAck {
        HelloAck {
            protocol_version: "1".into(),
            node_name: Some("gpu-1".into()),
            ok: true,
            error: None,
            capabilities: caps.into_iter().map(String::from).collect(),
        }
    }

    #[test]
    fn mixed_version_runner_gating_fails_closed_when_isolation_requested() {
        let old_runner = ack_with_caps(vec![]);
        let new_runner = ack_with_caps(vec![RUNNER_CAP_TOOL_ISOLATION]);

        // Legacy runner rejects project-only, strict, and inherit+disallowed_tools.
        assert!(ensure_runner_isolation_capability(
            "gpu-1",
            &old_runner,
            &ToolIsolationConfig {
                mode: ToolIsolationMode::ProjectOnly,
                ..Default::default()
            }
        )
        .is_err());
        assert!(ensure_runner_isolation_capability(
            "gpu-1",
            &old_runner,
            &ToolIsolationConfig {
                mode: ToolIsolationMode::Strict,
                ..Default::default()
            }
        )
        .is_err());
        assert!(ensure_runner_isolation_capability(
            "gpu-1",
            &old_runner,
            &ToolIsolationConfig {
                mode: ToolIsolationMode::Inherit,
                disallowed_tools: vec!["WebFetch".into()],
                ..Default::default()
            }
        )
        .is_err());

        // Legacy runner still permits explicit `inherit` with no disallowed tools.
        assert!(ensure_runner_isolation_capability(
            "gpu-1",
            &old_runner,
            &ToolIsolationConfig {
                mode: ToolIsolationMode::Inherit,
                ..Default::default()
            }
        )
        .is_ok());

        // Upgraded runner advertising `tool_isolation` permits all isolation policies.
        assert!(ensure_runner_isolation_capability(
            "gpu-1",
            &new_runner,
            &ToolIsolationConfig {
                mode: ToolIsolationMode::Strict,
                ..Default::default()
            }
        )
        .is_ok());
    }
}
