use crate::config::OptimizerConfig;
use crate::packet::ContextPacket;
use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OptimizationReport {
    pub chars_before: usize,
    pub chars_after: usize,
    pub stages_applied: Vec<String>,
}

/// Pluggable token-optimization stage.
/// Open-source core ships built-in stages (compaction, dedup, truncation).
/// Private/proprietary optimization logic plugs in via `ExternalStdioOptimizer`
/// or by implementing this trait in a private workspace crate.
#[async_trait]
pub trait PacketOptimizer: Send + Sync {
    fn name(&self) -> &str;
    async fn optimize(&self, packet: ContextPacket) -> Result<ContextPacket>;
}

/// Built-in head+tail compactor that bounds oversized blocks while keeping
/// the opening context and final error/summary intact.
pub struct HeadTailCompactor {
    pub max_chars: usize,
}

#[async_trait]
impl PacketOptimizer for HeadTailCompactor {
    fn name(&self) -> &str {
        "builtin:head-tail-compactor"
    }

    async fn optimize(&self, mut packet: ContextPacket) -> Result<ContextPacket> {
        if self.max_chars > 0 && packet.user_prompt.len() > self.max_chars {
            let head_len = (self.max_chars * 2) / 3;
            let tail_len = self.max_chars.saturating_sub(head_len);
            let omitted = packet.user_prompt.len().saturating_sub(head_len + tail_len);

            let head = safe_prefix(&packet.user_prompt, head_len);
            let tail = safe_suffix(&packet.user_prompt, tail_len);
            packet.user_prompt = format!(
                "{head}\n\n... [args0 compacted {omitted} chars to save tokens] ...\n\n{tail}"
            );
            packet.estimated_input_chars = packet.system_prompt.len() + packet.user_prompt.len();
        }
        Ok(packet)
    }
}

/// External/proprietary optimizer hook speaking single-line JSON over stdio:
/// stdin:  `{"packet": <ContextPacket>}\n`
/// stdout: `{"packet": <ContextPacket>}\n`
pub struct ExternalStdioOptimizer {
    pub cmd: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct ExternalEnvelope {
    packet: ContextPacket,
}

#[async_trait]
impl PacketOptimizer for ExternalStdioOptimizer {
    fn name(&self) -> &str {
        "external:stdio-plugin"
    }

    async fn optimize(&self, packet: ContextPacket) -> Result<ContextPacket> {
        let Some((program, args)) = self.cmd.split_first() else {
            return Ok(packet);
        };
        let mut child = Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .with_context(|| format!("failed spawning external optimizer `{program}`"))?;

        let mut stdin = child.stdin.take().context("missing optimizer stdin")?;
        let payload = serde_json::to_string(&ExternalEnvelope { packet })?;
        stdin.write_all(payload.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        drop(stdin);

        let stdout = child.stdout.take().context("missing optimizer stdout")?;
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let status = child.wait().await?;
        if !status.success() {
            anyhow::bail!("external optimizer exited with status {status}");
        }
        let resp: ExternalEnvelope =
            serde_json::from_str(&line).context("invalid JSON from external optimizer")?;
        Ok(resp.packet)
    }
}

pub struct OptimizationPipeline {
    stages: Vec<Box<dyn PacketOptimizer>>,
}

impl OptimizationPipeline {
    pub fn from_config(cfg: &OptimizerConfig) -> Self {
        let mut stages: Vec<Box<dyn PacketOptimizer>> = vec![Box::new(HeadTailCompactor {
            max_chars: cfg.max_tool_output_chars.saturating_mul(6),
        })];
        if let Some(cmd) = &cfg.external_plugin_cmd {
            if !cmd.is_empty() {
                stages.push(Box::new(ExternalStdioOptimizer { cmd: cmd.clone() }));
            }
        }
        Self { stages }
    }

    pub async fn run(&self, mut packet: ContextPacket) -> Result<(ContextPacket, OptimizationReport)> {
        let chars_before = packet.estimated_input_chars;
        let mut stages_applied = Vec::new();
        for stage in &self.stages {
            packet = stage.optimize(packet).await?;
            stages_applied.push(stage.name().to_string());
        }
        let chars_after = packet.estimated_input_chars;
        Ok((
            packet,
            OptimizationReport {
                chars_before,
                chars_after,
                stages_applied,
            },
        ))
    }
}

fn safe_prefix(s: &str, max_bytes: usize) -> &str {
    let mut idx = max_bytes.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    &s[..idx]
}

fn safe_suffix(s: &str, max_bytes: usize) -> &str {
    let mut idx = s.len().saturating_sub(max_bytes);
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    &s[idx..]
}
