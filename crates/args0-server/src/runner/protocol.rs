use crate::kernel::{KernelExecResponse, KernelStatusResponse};
use anyhow::{bail, Context, Result};
use args0_acp::client::{AcpAvailability, AcpEvent, PermissionDecision, PermissionRequest};
use args0_acp::worktree::{TurnDiff, WorktreeInfo, WorktreeStatusDetail};
use args0_core::config::AcpCommandSpec;
use args0_core::interaction::{QuestionPrompt, QuestionResponse};
use args0_core::models::{McpTransport, Role, SessionMode, TokenUsage, ToolIsolationConfig};
use args0_core::packet::ContextPacket;
use args0_kernel::{BindingDetail, ForkInfo, PromoteBindingsResult};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::Command;

pub const RUNNER_PROTOCOL_VERSION: &str = "1.0";
pub const RUNNER_CAP_TOOL_ISOLATION: &str = "tool_isolation";
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

pub async fn write_frame<W, T>(writer: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = serde_json::to_vec(msg)?;
    if payload.len() > MAX_FRAME_BYTES {
        bail!("runner frame exceeds max size ({} bytes)", payload.len());
    }
    let len = (payload.len() as u32).to_be_bytes();
    writer.write_all(&len).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a single length-prefixed JSON frame. Returns `Ok(None)` on clean EOF
/// before the 4-byte length prefix.
pub async fn read_frame<R, T>(reader: &mut R) -> Result<Option<T>>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        bail!("invalid runner frame length {len}");
    }
    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .await
        .context("truncated runner frame payload")?;
    let val = serde_json::from_slice(&payload).context("invalid runner JSON frame")?;
    Ok(Some(val))
}

pub fn verify_auth_token(expected: Option<&str>, provided: Option<&str>) -> bool {
    args0_core::config::verify_runner_token(expected, provided)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RunnerHardwareInfo {
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub cpu_cores: usize,
    #[serde(default)]
    pub gpus: Vec<String>,
}

pub async fn detect_hardware_info() -> RunnerHardwareInfo {
    let hostname = std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "unknown-host".to_string());
    let cpu_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let gpus = detect_gpus().await;
    RunnerHardwareInfo {
        hostname,
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        cpu_cores,
        gpus,
    }
}

async fn detect_gpus() -> Vec<String> {
    let mut cmd = Command::new("nvidia-smi");
    cmd.args([
        "--query-gpu=name,memory.total",
        "--format=csv,noheader",
    ])
    .kill_on_drop(true);
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(2), cmd.output()).await else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToString::to_string)
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerNodeStatus {
    pub id: String,
    pub name: String,
    pub online: bool,
    pub is_local: bool,
    pub latency_ms: Option<u64>,
    pub project_root: Option<String>,
    pub hardware: Option<RunnerHardwareInfo>,
    pub acp: Option<AcpAvailability>,
    pub worktree_count: usize,
    pub kernel_running: bool,
    pub kernel_forks: usize,
    pub active_runs: usize,
    /// Optional explicit set of live `run_id`s currently executing on this runner node,
    /// allowing Hub `RemoteFencing` leases to clear immediately once a disconnected/cancelled
    /// run is confirmed absent (`None` on older runner protocol peers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_run_ids: Option<Vec<String>>,
    pub error: Option<String>,
    pub checked_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: String,
    #[serde(default)]
    pub auth_token: Option<String>,
    pub hub_project: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloAck {
    pub ok: bool,
    pub protocol_version: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub node_name: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

impl HelloAck {
    pub fn supports_capability(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerDispatchRequest {
    #[serde(default)]
    pub conversation_incarnation: Option<String>,
    #[serde(default)]
    pub scratch_generation: Option<u64>,
    pub run_id: String,
    pub conversation_id: String,
    pub role: Role,
    #[serde(default)]
    pub binding_id: Option<String>,
    pub effective_mode: SessionMode,
    pub wt_slug: String,
    pub packet: ContextPacket,
    #[serde(default)]
    pub command_fallback: Option<AcpCommandSpec>,
    pub auto_approve: bool,
    #[serde(default)]
    pub mcp_enabled: bool,
    #[serde(default)]
    pub mcp_transport: McpTransport,
    #[serde(default)]
    pub kernel_enabled: bool,
    #[serde(default = "default_true")]
    pub artifacts_enabled: bool,
    #[serde(default)]
    pub parent_run_id: Option<String>,
    #[serde(default)]
    pub scratch_source_worktree: Option<String>,
    #[serde(default)]
    pub tool_isolation: ToolIsolationConfig,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunnerStreamEvent {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    ToolCall {
        tool_call_id: String,
        title: String,
        kind: Option<String>,
        status: String,
        input: Value,
    },
    ToolCallUpdate {
        tool_call_id: String,
        status: Option<String>,
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
        output: Value,
    },
    Usage {
        usage: TokenUsage,
    },
}

impl RunnerStreamEvent {
    pub fn from_acp_event(evt: AcpEvent) -> Option<Self> {
        match evt {
            AcpEvent::TextDelta { text } => Some(Self::TextDelta { text }),
            AcpEvent::ThinkingDelta { text } => Some(Self::ThinkingDelta { text }),
            AcpEvent::ToolCall {
                tool_call_id,
                title,
                kind,
                status,
                input,
            } => Some(Self::ToolCall {
                tool_call_id,
                title,
                kind,
                status,
                input,
            }),
            AcpEvent::ToolCallUpdate {
                tool_call_id,
                status,
                title,
                input,
                output,
            } => Some(Self::ToolCallUpdate {
                tool_call_id,
                status,
                title,
                input,
                output,
            }),
            AcpEvent::Usage { usage } => Some(Self::Usage { usage }),
            AcpEvent::Completed { .. }
            | AcpEvent::RawNotification { .. }
            | AcpEvent::QuotaStatusUpdate { .. } => None,
        }
    }

    pub fn into_acp_event(self) -> AcpEvent {
        match self {
            Self::TextDelta { text } => AcpEvent::TextDelta { text },
            Self::ThinkingDelta { text } => AcpEvent::ThinkingDelta { text },
            Self::ToolCall {
                tool_call_id,
                title,
                kind,
                status,
                input,
            } => AcpEvent::ToolCall {
                tool_call_id,
                title,
                kind,
                status,
                input,
            },
            Self::ToolCallUpdate {
                tool_call_id,
                status,
                title,
                input,
                output,
            } => AcpEvent::ToolCallUpdate {
                tool_call_id,
                status,
                title,
                input,
                output,
            },
            Self::Usage { usage } => AcpEvent::Usage { usage },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerDispatchOutcome {
    pub full_text: String,
    pub stop_reason: String,
    #[serde(default)]
    pub usage: Option<TokenUsage>,
    #[serde(default)]
    pub turn_diff: Option<TurnDiff>,
    pub worktree_slug: String,
    #[serde(default)]
    pub base_commit: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub reused_live_session: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RunnerKernelOp {
    Status,
    Start {
        #[serde(default)]
        python_bin: Option<String>,
        #[serde(default)]
        worktree: Option<String>,
    },
    Restart {
        #[serde(default)]
        python_bin: Option<String>,
        #[serde(default)]
        worktree: Option<String>,
    },
    Stop,
    Exec {
        #[serde(default)]
        fork_id: Option<String>,
        code: String,
        #[serde(default)]
        timeout_secs: Option<u64>,
    },
    CreateFork {
        #[serde(default)]
        label: Option<String>,
    },
    CloseFork {
        fork_id: String,
    },
    PromoteBindings {
        fork_id: String,
        names: Vec<String>,
    },
    InspectBinding {
        #[serde(default)]
        fork_id: Option<String>,
        name: String,
    },
    MarkCellRecorded {
        cell_id: String,
        message_id: i64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum RunnerKernelReply {
    Status(KernelStatusResponse),
    Exec(KernelExecResponse),
    Fork(ForkInfo),
    Promote(PromoteBindingsResult),
    Inspect(BindingDetail),
    Ok,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunnerRequest {
    Probe,
    Dispatch(RunnerDispatchRequest),
    DeleteConversation {
        conversation_id: String,
        #[serde(default)]
        conversation_incarnation: Option<String>,
    },
    ResetSession {
        conversation_id: String,
        role: String,
        #[serde(default)]
        binding_id: Option<String>,
    },
    ListWorktrees,
    WorktreeStatus {
        slug: String,
        allowed_paths: Vec<String>,
        ignore_paths: Vec<String>,
    },
    KernelOp(RunnerKernelOp),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunnerResponse {
    Probe(RunnerNodeStatus),
    Worktrees {
        worktrees: Vec<WorktreeInfo>,
    },
    WorktreeStatus(WorktreeStatusDetail),
    KernelReply(RunnerKernelReply),
    Ok,
    Error { message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunnerStreamFrame {
    Event {
        event: RunnerStreamEvent,
    },
    PermissionRequest {
        request_id: String,
        request: PermissionRequest,
    },
    QuestionRequest {
        request_id: String,
        prompt: QuestionPrompt,
    },
    McpToolCall {
        call_id: String,
        tool_name: String,
        arguments: Value,
        worktree_path: String,
    },
    Finished(RunnerDispatchOutcome),
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubStreamFrame {
    PermissionResponse {
        request_id: String,
        decision: PermissionDecision,
    },
    QuestionResponse {
        request_id: String,
        response: QuestionResponse,
    },
    McpToolResult {
        call_id: String,
        result: Value,
    },
    Cancel,
}
