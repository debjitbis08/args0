use anyhow::{Context, Result};
use args0_core::config::{AcpCommandSpec, AcpConfig};
use args0_core::models::AcpProvider;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpAvailability {
    pub agy: bool,
    pub claude_code: bool,
    pub codex: bool,
}

pub fn probe_availability(cfg: &AcpConfig) -> AcpAvailability {
    AcpAvailability {
        agy: binary_exists(&cfg.agy.program),
        claude_code: binary_exists(&cfg.claude_code.program),
        codex: binary_exists(&cfg.codex.program),
    }
}

fn binary_exists(program: &str) -> bool {
    if Path::new(program).is_file() {
        return true;
    }
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| dir.join(program).is_file())
        })
        .unwrap_or(false)
}

pub fn resolve_command<'a>(cfg: &'a AcpConfig, provider: &AcpProvider) -> Option<&'a AcpCommandSpec> {
    match provider {
        AcpProvider::Agy => Some(&cfg.agy),
        AcpProvider::ClaudeCode => Some(&cfg.claude_code),
        AcpProvider::Codex => Some(&cfg.codex),
        AcpProvider::Custom(_) => None,
    }
}

/// JSON-RPC 2.0 over stdio client for ACP-compliant coding agents
/// (`agy acp`, `claude-acp`, `codex-acp`), using the user's own CLI subscription.
pub struct AcpSession {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AcpEvent {
    TextDelta { text: String },
    ThinkingDelta { text: String },
    ToolCall { name: String, input: Value },
    ToolResult { name: String, output: Value },
    Completed { full_text: String },
    RawNotification { method: String, params: Value },
}

impl AcpSession {
    pub async fn spawn(spec: &AcpCommandSpec, cwd: &Path) -> Result<Self> {
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .current_dir(cwd)
            .envs(&spec.env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit());

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed spawning ACP agent `{}`", spec.program))?;
        let stdin = child.stdin.take().context("missing ACP stdin")?;
        let stdout = BufReader::new(child.stdout.take().context("missing ACP stdout")?);

        Ok(Self {
            child,
            stdin,
            stdout,
            next_id: 1,
            session_id: None,
        })
    }

    pub async fn initialize(&mut self) -> Result<Value> {
        self.rpc_call(
            "initialize",
            serde_json::json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": { "readTextFile": true, "writeTextFile": true },
                    "terminal": true
                },
                "clientInfo": {
                    "name": "args0",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )
        .await
    }

    pub async fn new_session(&mut self, cwd: &Path) -> Result<String> {
        let res = self
            .rpc_call(
                "session/new",
                serde_json::json!({
                    "cwd": cwd.to_string_lossy(),
                    "mcpServers": []
                }),
            )
            .await?;
        let sid = res
            .get("sessionId")
            .and_then(Value::as_str)
            .context("ACP session/new missing sessionId")?
            .to_string();
        self.session_id = Some(sid.clone());
        Ok(sid)
    }

    /// Sends a prompt turn and streams `AcpEvent` updates through `on_event`.
    pub async fn prompt<F>(&mut self, text: &str, mut on_event: F) -> Result<String>
    where
        F: FnMut(AcpEvent),
    {
        let sid = self
            .session_id
            .clone()
            .context("ACP session not initialized (call new_session first)")?;
        let id = self.next_id;
        self.next_id += 1;

        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": text }]
            }
        });
        self.write_json(&req).await?;

        let mut full_text = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.stdout.read_line(&mut line).await?;
            if n == 0 {
                anyhow::bail!("ACP agent exited before completing prompt");
            }
            let msg: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };

            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = msg.get("error") {
                    anyhow::bail!("ACP error: {err}");
                }
                on_event(AcpEvent::Completed {
                    full_text: full_text.clone(),
                });
                return Ok(full_text);
            }

            if let Some(method) = msg.get("method").and_then(Value::as_str) {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                if method == "session/update" {
                    if let Some(update) = params.get("update") {
                        let kind = update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
                        match kind {
                            "agent_message_chunk" => {
                                if let Some(t) = update
                                    .pointer("/content/text")
                                    .and_then(Value::as_str)
                                {
                                    full_text.push_str(t);
                                    on_event(AcpEvent::TextDelta {
                                        text: t.to_string(),
                                    });
                                }
                            }
                            "agent_thought_chunk" => {
                                if let Some(t) = update
                                    .pointer("/content/text")
                                    .and_then(Value::as_str)
                                {
                                    on_event(AcpEvent::ThinkingDelta {
                                        text: t.to_string(),
                                    });
                                }
                            }
                            _ => {
                                on_event(AcpEvent::RawNotification {
                                    method: method.to_string(),
                                    params,
                                });
                            }
                        }
                    }
                } else {
                    on_event(AcpEvent::RawNotification {
                        method: method.to_string(),
                        params,
                    });
                }
            }
        }
    }

    async fn rpc_call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        self.write_json(&req).await?;

        let mut line = String::new();
        loop {
            line.clear();
            let n = self.stdout.read_line(&mut line).await?;
            if n == 0 {
                anyhow::bail!("ACP process closed stdout during `{method}`");
            }
            let msg: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = msg.get("error") {
                    anyhow::bail!("ACP `{method}` error: {err}");
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    async fn write_json(&mut self, val: &Value) -> Result<()> {
        let raw = serde_json::to_string(val)?;
        self.stdin.write_all(raw.as_bytes()).await?;
        self.stdin.write_all(b"\n").await?;
        self.stdin.flush().await?;
        Ok(())
    }

    pub async fn shutdown(mut self) -> Result<()> {
        let _ = self.child.kill().await;
        Ok(())
    }
}
