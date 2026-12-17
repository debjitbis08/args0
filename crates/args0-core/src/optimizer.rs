use crate::config::OptimizerConfig;
use crate::models::stable_thread_window;
use crate::packet::ContextPacket;
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

pub const OPTIMIZER_PROTOCOL_VERSION: &str = "1.0";
const MAX_PLUGIN_STDOUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_PLUGIN_STDERR_BYTES: usize = 4096;

pub fn estimate_tokens(chars: usize) -> u64 {
    ((chars + 3) / 4) as u64
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StageMetric {
    pub name: String,
    pub chars_before: usize,
    pub chars_after: usize,
    pub chars_saved: usize,
    pub duration_ms: u64,
    #[serde(default)]
    pub external: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OptimizationReport {
    pub chars_before: usize,
    pub chars_after: usize,
    #[serde(default)]
    pub estimated_tokens_before: u64,
    #[serde(default)]
    pub estimated_tokens_after: u64,
    #[serde(default)]
    pub saved_tokens_estimate: u64,
    #[serde(default)]
    pub history_turns_before: usize,
    #[serde(default)]
    pub history_turns_after: usize,
    #[serde(default)]
    pub cache_prefix_hash: Option<String>,
    #[serde(default)]
    pub cache_prefix_reused: bool,
    pub stages_applied: Vec<String>,
    #[serde(default)]
    pub stage_metrics: Vec<StageMetric>,
    #[serde(default)]
    pub external_plugin_used: bool,
    #[serde(default)]
    pub external_plugin_fallback: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExternalPluginInfo {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub protocol_version: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub legacy: bool,
}

/// Pluggable token-optimization stage.
/// Open-source core ships built-in stages (ref dedup, diff compaction, tool
/// compaction, stepped thread windowing, head/tail bounds).
/// Private/proprietary optimization logic plugs in via `ExternalStdioOptimizer`
/// or by implementing this trait in a private workspace crate.
#[async_trait]
pub trait PacketOptimizer: Send + Sync {
    fn name(&self) -> &str;
    fn is_external(&self) -> bool {
        false
    }
    async fn optimize(&self, packet: ContextPacket) -> Result<ContextPacket>;
    async fn optimize_with_notes(
        &self,
        packet: ContextPacket,
    ) -> Result<(ContextPacket, Option<String>)> {
        let out = self.optimize(packet).await?;
        Ok((out, None))
    }
}

/// Deduplicates repeated `#ID` blocks in the same packet and replaces unchanged
/// `#ID` blocks already present in a live `Continue` session with a short stub.
pub struct RefDeduplicator {
    pub dedup_same_packet: bool,
    pub dedup_session_refs: bool,
}

#[async_trait]
impl PacketOptimizer for RefDeduplicator {
    fn name(&self) -> &str {
        "builtin:ref-deduplicator"
    }

    async fn optimize(&self, mut packet: ContextPacket) -> Result<ContextPacket> {
        // Deduplicate referenced_ids while preserving order.
        if self.dedup_same_packet && packet.referenced_ids.len() > 1 {
            let mut seen_ids = HashSet::new();
            packet.referenced_ids.retain(|id| seen_ids.insert(*id));
        }

        if let Some((prefix, sections, suffix)) = split_referenced_sections(&packet.user_prompt) {
            let mut out = String::with_capacity(packet.user_prompt.len());
            out.push_str(prefix);

            let mut seen_sections = HashSet::new();
            for (id, body) in sections {
                if self.dedup_same_packet && !seen_sections.insert(id) {
                    continue;
                }
                let unchanged_in_session = self.dedup_session_refs
                    && !packet.include_system
                    && matches!(
                        (
                            packet.context.already_sent_refs.get(&id),
                            packet.context.ref_fingerprints.get(&id)
                        ),
                        (Some(prev), Some(curr)) if prev == curr
                    );
                if unchanged_in_session {
                    out.push_str(&format!(
                        "### #{id} [unchanged — already in active session context]\n\n"
                    ));
                } else {
                    out.push_str(body);
                }
            }

            out.push_str(suffix);
            packet.user_prompt = out;
            packet.estimated_input_chars = packet.total_estimated_chars();
        }

        Ok(packet)
    }
}

/// Compacts unified diffs in `ContextPacket`:
/// - Strips `index <sha>..<sha>` lines
/// - Trims long unchanged context runs inside hunks down to `context_lines`
/// - Suppresses redundant full-file fenced dumps when a diff for the same file is present
/// - Bounds oversized diffs hunk-aware to `max_diff_chars`
pub struct DiffOnlyCompactor {
    pub max_diff_chars: usize,
    pub context_lines: usize,
}

#[async_trait]
impl PacketOptimizer for DiffOnlyCompactor {
    fn name(&self) -> &str {
        "builtin:diff-only-compactor"
    }

    async fn optimize(&self, mut packet: ContextPacket) -> Result<ContextPacket> {
        let compacted = compact_diffs_in_markdown(
            &packet.user_prompt,
            self.max_diff_chars,
            self.context_lines,
        );
        packet.user_prompt = compacted;
        packet.estimated_input_chars = packet.total_estimated_chars();
        Ok(packet)
    }
}

/// Strips ANSI color/control codes, collapses excessive blank lines, and
/// bounds oversized tool/code fences and item blocks with head+tail compaction.
pub struct ToolOutputCompactor {
    pub max_tool_output_chars: usize,
}

#[async_trait]
impl PacketOptimizer for ToolOutputCompactor {
    fn name(&self) -> &str {
        "builtin:tool-output-compactor"
    }

    async fn optimize(&self, mut packet: ContextPacket) -> Result<ContextPacket> {
        let cleaned_user = strip_ansi_and_collapse_blanks(&packet.user_prompt);
        let fenced_compacted =
            compact_non_diff_fences(&cleaned_user, self.max_tool_output_chars);
        packet.user_prompt =
            compact_oversized_ref_sections(&fenced_compacted, self.max_tool_output_chars);

        for turn in &mut packet.history_turns {
            turn.content = strip_ansi_and_collapse_blanks(&turn.content);
        }

        packet.estimated_input_chars = packet.total_estimated_chars();
        Ok(packet)
    }
}

/// Applies stepped cache-stable thread windowing to `history_turns` so
/// prompt prefixes remain byte-identical across turns until the window advances.
pub struct SteppedWindowCompactor {
    pub max_thread_turns: usize,
    pub thread_step: usize,
    pub max_turn_chars: usize,
}

#[async_trait]
impl PacketOptimizer for SteppedWindowCompactor {
    fn name(&self) -> &str {
        "builtin:stepped-window"
    }

    async fn optimize(&self, mut packet: ContextPacket) -> Result<ContextPacket> {
        if self.max_thread_turns > 0 && packet.history_turns.len() > self.max_thread_turns {
            let windowed =
                stable_thread_window(&packet.history_turns, self.max_thread_turns, self.thread_step)
                    .to_vec();
            packet.history_turns = windowed;
        }
        if self.max_turn_chars > 0 {
            for turn in &mut packet.history_turns {
                if turn.content.len() > self.max_turn_chars {
                    turn.content = compact_head_tail(
                        &turn.content,
                        self.max_turn_chars,
                        "args0 compacted history turn",
                    );
                }
            }
        }
        packet.estimated_input_chars = packet.total_estimated_chars();
        Ok(packet)
    }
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
            packet.user_prompt = compact_head_tail(
                &packet.user_prompt,
                self.max_chars,
                "args0 compacted",
            );
            packet.estimated_input_chars = packet.total_estimated_chars();
        }
        Ok(packet)
    }
}

/// Attach an already bounded worktree diff after prompt optimization so its completeness
/// footer stays accurate even when referenced diffs or the instruction are compacted.
struct WorktreePrepackStage {
    markdown: String,
    max_packet_chars: usize,
}

#[async_trait]
impl PacketOptimizer for WorktreePrepackStage {
    fn name(&self) -> &str {
        "builtin:worktree-prepack"
    }

    async fn optimize(&self, mut packet: ContextPacket) -> Result<ContextPacket> {
        if self.max_packet_chars > 0 {
            let remaining = self
                .max_packet_chars
                .saturating_sub(self.markdown.len() + 1);
            if remaining == 0 {
                return Ok(packet);
            }
            packet.user_prompt =
                compact_head_tail(&packet.user_prompt, remaining, "args0 compacted");
        }

        packet.user_prompt = format!("{}\n{}", self.markdown, packet.user_prompt);
        packet.estimated_input_chars = packet.total_estimated_chars();
        Ok(packet)
    }
}

/// External/proprietary optimizer hook speaking single-line JSON-RPC 2.0 over stdio
/// (with backwards compatibility for legacy `{"packet": <ContextPacket>}` plugins):
/// - `optimizer/info`     -> `{"name":..., "version":..., "protocol_version":"1.0", "capabilities":[...]}`
/// - `optimizer/optimize` -> `{"packet": <ContextPacket>, "notes": "..."}`
pub struct ExternalStdioOptimizer {
    pub cmd: Vec<String>,
    pub timeout_ms: u64,
    pub env: HashMap<String, String>,
}

impl ExternalStdioOptimizer {
    pub fn new(cmd: Vec<String>, timeout_ms: u64, env: HashMap<String, String>) -> Self {
        Self {
            cmd,
            timeout_ms,
            env,
        }
    }

    pub async fn probe(&self) -> Result<ExternalPluginInfo> {
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "optimizer/info",
            "params": {
                "protocol_version": OPTIMIZER_PROTOCOL_VERSION,
            }
        });
        let raw_line = self.invoke_stdio(&req).await?;
        let val: Value = serde_json::from_str(&raw_line)
            .context("invalid JSON returned by external optimizer during probe")?;

        if let Some(err) = val.get("error") {
            let code = err.get("code").and_then(Value::as_i64);
            if code == Some(-32601) {
                return Ok(ExternalPluginInfo {
                    name: Some("legacy-stdio-plugin".into()),
                    legacy: true,
                    description: Some("Plugin speaks legacy single-shot {\"packet\": ...} format".into()),
                    ..Default::default()
                });
            }
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown JSON-RPC error");
            bail!("external optimizer probe error: {msg}");
        }

        if let Some(result) = val.get("result") {
            let info: ExternalPluginInfo = serde_json::from_value(result.clone())
                .context("invalid optimizer/info result schema")?;
            return Ok(info);
        }

        if val.get("packet").is_some() {
            return Ok(ExternalPluginInfo {
                name: Some("legacy-stdio-plugin".into()),
                legacy: true,
                description: Some("Plugin speaks legacy {\"packet\": ...} format".into()),
                ..Default::default()
            });
        }

        serde_json::from_value::<ExternalPluginInfo>(val)
            .context("unrecognized probe response from external optimizer")
    }

    async fn invoke_stdio(&self, request: &Value) -> Result<String> {
        let Some((program, args)) = self.cmd.split_first() else {
            bail!("external optimizer command is empty");
        };
        let mut cmd = Command::new(program);
        cmd.args(args)
            .envs(&self.env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed spawning external optimizer `{program}`"))?;

        let stderr_handle = child.stderr.take().map(|err| {
            tokio::spawn(async move { read_bounded_stderr(err, MAX_PLUGIN_STDERR_BYTES).await })
        });
        let mut stdin = child.stdin.take().context("missing optimizer stdin")?;
        let stdout = child.stdout.take().context("missing optimizer stdout")?;

        let payload = serde_json::to_string(request)?;
        let timeout_dur = Duration::from_millis(self.timeout_ms.max(50));

        let io_fut = async {
            stdin.write_all(payload.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            stdin.flush().await?;
            drop(stdin);

            let line = read_bounded_line(stdout, MAX_PLUGIN_STDOUT_BYTES).await?;
            let status = child.wait().await?;
            Ok::<(String, std::process::ExitStatus), anyhow::Error>((line, status))
        };

        let result = match tokio::time::timeout(timeout_dur, io_fut).await {
            Ok(inner) => inner,
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                let stderr_msg = collect_stderr(stderr_handle).await;
                if stderr_msg.is_empty() {
                    bail!(
                        "external optimizer `{program}` timed out after {} ms",
                        timeout_dur.as_millis()
                    );
                }
                bail!(
                    "external optimizer `{program}` timed out after {} ms (stderr: {stderr_msg})",
                    timeout_dur.as_millis()
                );
            }
        };

        let stderr_msg = collect_stderr(stderr_handle).await;
        let (line, status) = match result {
            Ok(pair) => pair,
            Err(err) => {
                if stderr_msg.is_empty() {
                    return Err(err);
                }
                bail!("{err} (stderr: {stderr_msg})");
            }
        };

        if !status.success() {
            if stderr_msg.is_empty() {
                bail!("external optimizer `{program}` exited with status {status}");
            }
            bail!("external optimizer `{program}` exited with status {status}: {stderr_msg}");
        }
        if line.trim().is_empty() {
            if stderr_msg.is_empty() {
                bail!("external optimizer `{program}` returned empty stdout");
            }
            bail!("external optimizer `{program}` returned empty stdout (stderr: {stderr_msg})");
        }
        Ok(line)
    }
}

#[derive(Deserialize)]
struct LegacyEnvelope {
    packet: ContextPacket,
    #[serde(default)]
    notes: Option<String>,
}

#[async_trait]
impl PacketOptimizer for ExternalStdioOptimizer {
    fn name(&self) -> &str {
        "external:stdio-plugin"
    }

    fn is_external(&self) -> bool {
        true
    }

    async fn optimize(&self, packet: ContextPacket) -> Result<ContextPacket> {
        let (out, _) = self.optimize_with_notes(packet).await?;
        Ok(out)
    }

    async fn optimize_with_notes(
        &self,
        packet: ContextPacket,
    ) -> Result<(ContextPacket, Option<String>)> {
        if self.cmd.is_empty() {
            return Ok((packet, None));
        }

        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "optimizer/optimize",
            "params": {
                "protocol_version": OPTIMIZER_PROTOCOL_VERSION,
                "context": &packet.context,
                "packet": &packet,
            },
            // Backwards compatibility for legacy scripts reading top-level `packet`.
            "packet": &packet,
        });

        let line = self.invoke_stdio(&req).await?;
        let val: Value =
            serde_json::from_str(&line).context("invalid JSON from external optimizer")?;

        if let Some(err) = val.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown JSON-RPC error");
            bail!("external optimizer returned error: {msg}");
        }

        let (mut out_packet, notes) = if let Some(result) = val.get("result") {
            if result.get("packet").is_some() {
                let env: LegacyEnvelope = serde_json::from_value(result.clone())
                    .context("invalid result.packet from external optimizer")?;
                (env.packet, env.notes)
            } else {
                let pkt: ContextPacket = serde_json::from_value(result.clone())
                    .context("invalid result ContextPacket from external optimizer")?;
                (pkt, None)
            }
        } else {
            let env: LegacyEnvelope = serde_json::from_value(val)
                .context("invalid JSON envelope from external optimizer")?;
            (env.packet, env.notes)
        };

        out_packet.estimated_input_chars = out_packet.total_estimated_chars();
        Ok((out_packet, notes))
    }
}

pub struct OptimizationPipeline {
    stages: Vec<Box<dyn PacketOptimizer>>,
    fail_open: bool,
}

impl OptimizationPipeline {
    pub fn from_config(cfg: &OptimizerConfig) -> Self {
        let mut stages: Vec<Box<dyn PacketOptimizer>> = Vec::new();
        if cfg.enable_ref_dedup || cfg.enable_session_ref_dedup {
            stages.push(Box::new(RefDeduplicator {
                dedup_same_packet: cfg.enable_ref_dedup,
                dedup_session_refs: cfg.enable_session_ref_dedup,
            }));
        }
        if cfg.enable_diff_compaction {
            stages.push(Box::new(DiffOnlyCompactor {
                max_diff_chars: cfg.max_tool_output_chars,
                context_lines: cfg.diff_context_lines,
            }));
        }
        if cfg.enable_tool_compaction {
            stages.push(Box::new(ToolOutputCompactor {
                max_tool_output_chars: cfg.max_tool_output_chars,
            }));
        }
        if cfg.max_thread_turns > 0 || cfg.max_tool_output_chars > 0 {
            stages.push(Box::new(SteppedWindowCompactor {
                max_thread_turns: cfg.max_thread_turns,
                thread_step: cfg.thread_step,
                max_turn_chars: cfg.max_tool_output_chars.saturating_mul(2),
            }));
        }
        let max_packet_chars = cfg.effective_max_packet_chars();
        if max_packet_chars > 0 {
            stages.push(Box::new(HeadTailCompactor {
                max_chars: max_packet_chars,
            }));
        }
        if let Some(cmd) = &cfg.external_plugin_cmd {
            let clean: Vec<String> = cmd
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if !clean.is_empty() {
                stages.push(Box::new(ExternalStdioOptimizer::new(
                    clean,
                    cfg.external_plugin_timeout_ms,
                    cfg.external_plugin_env.clone(),
                )));
            }
        }
        Self {
            stages,
            fail_open: cfg.external_plugin_fail_open,
        }
    }

    pub fn with_worktree_prepack(mut self, markdown: String, max_packet_chars: usize) -> Self {
        if !markdown.is_empty() {
            self.stages.push(Box::new(WorktreePrepackStage {
                markdown,
                max_packet_chars,
            }));
        }
        self
    }

    pub async fn run(&self, mut packet: ContextPacket) -> Result<(ContextPacket, OptimizationReport)> {
        packet.estimated_input_chars = packet.total_estimated_chars();
        let chars_before = packet.estimated_input_chars;
        let history_turns_before = packet.history_turns.len();
        let prev_cache_prefix_hash = packet.context.prev_cache_prefix_hash.clone();

        let mut stages_applied = Vec::new();
        let mut stage_metrics = Vec::new();
        let mut external_plugin_used = false;
        let mut external_plugin_fallback = false;

        for stage in &self.stages {
            let stage_before = packet.total_estimated_chars();
            let started = Instant::now();
            let is_ext = stage.is_external();
            let backup_packet = if is_ext && self.fail_open {
                Some(packet.clone())
            } else {
                None
            };

            match stage.optimize_with_notes(packet).await {
                Ok((mut next_packet, notes)) => {
                    next_packet.estimated_input_chars = next_packet.total_estimated_chars();
                    let stage_after = next_packet.estimated_input_chars;
                    let duration_ms = started.elapsed().as_millis() as u64;
                    stages_applied.push(stage.name().to_string());
                    if is_ext {
                        external_plugin_used = true;
                    }
                    stage_metrics.push(StageMetric {
                        name: stage.name().to_string(),
                        chars_before: stage_before,
                        chars_after: stage_after,
                        chars_saved: stage_before.saturating_sub(stage_after),
                        duration_ms,
                        external: is_ext,
                        error: None,
                        notes,
                    });
                    packet = next_packet;
                }
                Err(err) if is_ext && self.fail_open => {
                    let duration_ms = started.elapsed().as_millis() as u64;
                    external_plugin_fallback = true;
                    packet = backup_packet.expect("backup packet captured for fail-open");
                    stage_metrics.push(StageMetric {
                        name: stage.name().to_string(),
                        chars_before: stage_before,
                        chars_after: stage_before,
                        chars_saved: 0,
                        duration_ms,
                        external: true,
                        error: Some(err.to_string()),
                        notes: Some("fail-open fallback to pre-plugin packet".into()),
                    });
                }
                Err(err) => return Err(err),
            }
        }

        packet.estimated_input_chars = packet.total_estimated_chars();
        let chars_after = packet.estimated_input_chars;
        let history_turns_after = packet.history_turns.len();
        let estimated_tokens_before = estimate_tokens(chars_before);
        let estimated_tokens_after = estimate_tokens(chars_after);
        let saved_tokens_estimate = estimated_tokens_before.saturating_sub(estimated_tokens_after);
        let cache_prefix_hash = packet.compute_cache_prefix_hash();
        let cache_prefix_reused = !packet.include_system
            || matches!(
                (&prev_cache_prefix_hash, &cache_prefix_hash),
                (Some(prev), Some(curr)) if prev == curr
            );

        Ok((
            packet,
            OptimizationReport {
                chars_before,
                chars_after,
                estimated_tokens_before,
                estimated_tokens_after,
                saved_tokens_estimate,
                history_turns_before,
                history_turns_after,
                cache_prefix_hash,
                cache_prefix_reused,
                stages_applied,
                stage_metrics,
                external_plugin_used,
                external_plugin_fallback,
            },
        ))
    }
}

async fn read_bounded_stderr<R: AsyncRead + Unpin>(mut stderr: R, max_bytes: usize) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                let remaining = max_bytes.saturating_sub(buf.len());
                if remaining > 0 {
                    buf.extend_from_slice(&chunk[..n.min(remaining)]);
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).trim().to_string()
}

async fn collect_stderr(handle: Option<tokio::task::JoinHandle<String>>) -> String {
    match handle {
        Some(h) => h.await.unwrap_or_default(),
        None => String::new(),
    }
}

async fn read_bounded_line<R: AsyncRead + Unpin>(stdout: R, max_bytes: usize) -> Result<String> {
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len() + take > max_bytes {
                bail!("external optimizer output exceeded {max_bytes} bytes");
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        if buf.len() + available.len() > max_bytes {
            bail!("external optimizer output exceeded {max_bytes} bytes");
        }
        buf.extend_from_slice(available);
        let len = available.len();
        reader.consume(len);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn split_referenced_sections(prompt: &str) -> Option<(&str, Vec<(i64, &str)>, &str)> {
    const HDR: &str = "## Referenced Items\n";
    let hdr_pos = prompt.find(HDR)?;
    let prefix = &prompt[..hdr_pos + HDR.len()];
    let rest = &prompt[hdr_pos + HDR.len()..];

    let (items_region, suffix) = if let Some(inst_pos) = rest.find("\n## Instruction\n") {
        (&rest[..inst_pos + 1], &rest[inst_pos + 1..])
    } else if let Some(inst_pos) = rest.find("## Instruction\n") {
        (&rest[..inst_pos], &rest[inst_pos..])
    } else {
        (rest, "")
    };

    let mut offsets = Vec::new();
    let mut cursor = 0usize;
    for line in items_region.split_inclusive('\n') {
        if let Some(id) = parse_section_id(line) {
            offsets.push((cursor, id));
        }
        cursor += line.len();
    }

    if offsets.is_empty() {
        return None;
    }

    let mut sections = Vec::with_capacity(offsets.len());
    for (idx, (start, id)) in offsets.iter().enumerate() {
        let end = offsets
            .get(idx + 1)
            .map(|(next_start, _)| *next_start)
            .unwrap_or(items_region.len());
        sections.push((*id, &items_region[*start..end]));
    }
    Some((prefix, sections, suffix))
}

fn parse_section_id(line: &str) -> Option<i64> {
    let rest = line.strip_prefix("### #")?;
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    let after = rest.as_bytes().get(digits_len).copied();
    if !matches!(after, Some(b' ' | b'\n' | b'\r') | None) {
        return None;
    }
    rest[..digits_len].parse::<i64>().ok()
}

fn compact_diffs_in_markdown(input: &str, max_diff_chars: usize, context_lines: usize) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut diff_paths_in_current_section: Vec<String> = Vec::new();

    // First pass: identify diff paths per `### #` / `## ` section so we can
    // suppress redundant full-file dumps when a diff already covers that file.
    let diff_paths_by_offset = collect_diff_paths_near_blocks(input);

    while cursor < input.len() {
        let rest = &input[cursor..];
        let Some(fence_rel) = rest.find("```") else {
            out.push_str(rest);
            break;
        };
        let fence_start = cursor + fence_rel;
        let before = &input[cursor..fence_start];
        if before.contains("\n### #") || before.starts_with("### #") || before.contains("\n## Instruction") {
            diff_paths_in_current_section.clear();
        }
        out.push_str(before);

        let after_ticks = &input[fence_start + 3..];
        let Some(newline_rel) = after_ticks.find('\n') else {
            out.push_str(&input[fence_start..]);
            break;
        };
        let info = after_ticks[..newline_rel].trim();
        let body_start = fence_start + 3 + newline_rel + 1;
        let Some(close_rel) = find_closing_fence(&input[body_start..]) else {
            out.push_str(&input[fence_start..]);
            break;
        };
        let body_end = body_start + close_rel;
        let body = &input[body_start..body_end];

        if info.eq_ignore_ascii_case("diff") {
            for p in extract_diff_file_paths(body) {
                if !diff_paths_in_current_section.contains(&p) {
                    diff_paths_in_current_section.push(p);
                }
            }
            let compacted = compact_unified_diff(body, max_diff_chars, context_lines);
            out.push_str("```");
            out.push_str(info);
            out.push('\n');
            out.push_str(&compacted);
            if !compacted.ends_with('\n') && !compacted.is_empty() {
                out.push('\n');
            }
            out.push_str("```");
        } else {
            let matching_diff_path = if !is_protected_fence(info) && body.len() > 256 {
                let candidate_paths = diff_paths_by_offset
                    .iter()
                    .find(|(range_start, range_end, _)| {
                        fence_start >= *range_start && fence_start < *range_end
                    })
                    .map(|(_, _, paths)| paths);
                candidate_paths.and_then(|paths| {
                    let header_snippet: String = body.lines().take(2).collect::<Vec<_>>().join(" ");
                    let context_window = &input[fence_start.saturating_sub(120)..fence_start];
                    paths.iter().find(|p| {
                        header_snippet.contains(p.as_str()) || context_window.contains(p.as_str())
                    })
                })
            } else {
                None
            };

            if let Some(path) = matching_diff_path {
                out.push_str("```");
                out.push_str(info);
                out.push('\n');
                out.push_str(&format!(
                    "[args0 diff-only compactor: omitted {} byte full-file block for `{path}` — unified diff included]\n",
                    body.len()
                ));
                out.push_str("```");
            } else {
                out.push_str("```");
                out.push_str(info);
                out.push('\n');
                out.push_str(body);
                out.push_str("```");
            }
        }

        cursor = body_end + 3;
    }

    out
}

fn collect_diff_paths_near_blocks(input: &str) -> Vec<(usize, usize, Vec<String>)> {
    let mut sections = Vec::new();
    let mut section_starts = Vec::new();
    let mut pos = 0usize;
    for line in input.split_inclusive('\n') {
        if line.starts_with("### #") || line.starts_with("## ") {
            section_starts.push(pos);
        }
        pos += line.len();
    }
    if section_starts.is_empty() {
        section_starts.push(0);
    }
    for (idx, &start) in section_starts.iter().enumerate() {
        let end = section_starts.get(idx + 1).copied().unwrap_or(input.len());
        let slice = &input[start..end];
        let mut paths = Vec::new();
        let mut cur = 0usize;
        while let Some(rel) = slice[cur..].find("```diff\n") {
            let b_start = cur + rel + "```diff\n".len();
            if let Some(close) = find_closing_fence(&slice[b_start..]) {
                for p in extract_diff_file_paths(&slice[b_start..b_start + close]) {
                    if !paths.contains(&p) {
                        paths.push(p);
                    }
                }
                cur = b_start + close + 3;
            } else {
                break;
            }
        }
        if !paths.is_empty() {
            sections.push((start, end, paths));
        }
    }
    sections
}

fn extract_diff_file_paths(diff: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git a/") {
            if let Some((_, b_part)) = rest.split_once(" b/") {
                let p = b_part.trim().to_string();
                if !p.is_empty() && !paths.contains(&p) {
                    paths.push(p);
                }
            }
        } else if let Some(rest) = line.strip_prefix("+++ b/") {
            let p = rest.trim().to_string();
            if !p.is_empty() && p != "/dev/null" && !paths.contains(&p) {
                paths.push(p);
            }
        }
    }
    paths
}

fn compact_unified_diff(diff: &str, max_diff_chars: usize, context_lines: usize) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for line in diff.lines() {
        // Strip noisy git blob index lines (`index a1b2c3d..d4e5f6a 100644`).
        if line.starts_with("index ") && line.contains("..") {
            continue;
        }
        lines.push(line);
    }

    // Trim long runs of unchanged context lines inside hunks.
    let mut trimmed_lines: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    let mut in_hunk = false;
    while i < lines.len() {
        let line = lines[i];
        if line.starts_with("diff --git ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
        {
            in_hunk = false;
            trimmed_lines.push(line.to_string());
            i += 1;
            continue;
        }
        if line.starts_with("@@ ") {
            in_hunk = true;
            trimmed_lines.push(line.to_string());
            i += 1;
            continue;
        }
        if in_hunk && line.starts_with(' ') {
            let run_start = i;
            while i < lines.len() && lines[i].starts_with(' ') {
                i += 1;
            }
            let run = &lines[run_start..i];
            if run.len() > context_lines.saturating_mul(2).saturating_add(1) {
                for l in &run[..context_lines] {
                    trimmed_lines.push((*l).to_string());
                }
                let omitted = run.len() - context_lines.saturating_mul(2);
                trimmed_lines.push(format!(" ... ({omitted} unchanged context lines omitted)"));
                for l in &run[run.len() - context_lines..] {
                    trimmed_lines.push((*l).to_string());
                }
            } else {
                for l in run {
                    trimmed_lines.push((*l).to_string());
                }
            }
            continue;
        }
        trimmed_lines.push(line.to_string());
        i += 1;
    }

    let joined = trimmed_lines.join("\n");
    if max_diff_chars == 0 || joined.len() <= max_diff_chars {
        return joined;
    }

    compact_head_tail(&joined, max_diff_chars, "args0 compacted diff")
}

fn find_closing_fence(slice: &str) -> Option<usize> {
    let mut offset = 0usize;
    for line in slice.split_inclusive('\n') {
        if line.trim_end_matches(&['\r', '\n'][..]) == "```" {
            return Some(offset);
        }
        offset += line.len();
    }
    None
}

fn is_protected_fence(info: &str) -> bool {
    let lower = info.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "diff"
            | "args0-verdict"
            | "args0-record"
            | "args0-citation"
            | "args0-knowledge"
            | "args0-question"
            | "args0-delegate"
    )
}

fn compact_non_diff_fences(input: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;

    while cursor < input.len() {
        let rest = &input[cursor..];
        let Some(fence_rel) = rest.find("```") else {
            out.push_str(rest);
            break;
        };
        let fence_start = cursor + fence_rel;
        out.push_str(&input[cursor..fence_start]);

        let after_ticks = &input[fence_start + 3..];
        let Some(newline_rel) = after_ticks.find('\n') else {
            out.push_str(&input[fence_start..]);
            break;
        };
        let info = after_ticks[..newline_rel].trim();
        let body_start = fence_start + 3 + newline_rel + 1;
        let Some(close_rel) = find_closing_fence(&input[body_start..]) else {
            out.push_str(&input[fence_start..]);
            break;
        };
        let body_end = body_start + close_rel;
        let body = &input[body_start..body_end];

        out.push_str("```");
        out.push_str(info);
        out.push('\n');
        if !is_protected_fence(info) && body.len() > max_chars {
            let compacted = compact_head_tail(body, max_chars, "args0 compacted block");
            out.push_str(&compacted);
            if !compacted.ends_with('\n') {
                out.push('\n');
            }
        } else {
            out.push_str(body);
        }
        out.push_str("```");

        cursor = body_end + 3;
    }

    out
}

fn compact_oversized_ref_sections(input: &str, max_tool_chars: usize) -> String {
    let section_limit = max_tool_chars.saturating_mul(2);
    if section_limit == 0 {
        return input.to_string();
    }
    let Some((prefix, sections, suffix)) = split_referenced_sections(input) else {
        return input.to_string();
    };
    let mut out = String::with_capacity(input.len());
    out.push_str(prefix);
    for (_, sec) in sections {
        if sec.len() <= section_limit {
            out.push_str(sec);
            continue;
        }
        // Keep trailing Verdict / Ledger / Captured Diff blocks intact; compact the prose/tool body before them.
        let tail_split = sec
            .find("\n#### Captured Diff for #")
            .or_else(|| sec.find("\n#### Verdict for #"))
            .or_else(|| sec.find("\n```args0-"));
        if let Some(split_pos) = tail_split {
            let head_part = &sec[..split_pos];
            let tail_part = &sec[split_pos..];
            if head_part.len() > section_limit {
                out.push_str(&compact_head_tail(
                    head_part,
                    section_limit,
                    "args0 compacted item body",
                ));
                out.push_str(tail_part);
            } else {
                out.push_str(sec);
            }
        } else {
            out.push_str(&compact_head_tail(
                sec,
                section_limit,
                "args0 compacted item body",
            ));
            if !sec.ends_with("\n\n") {
                out.push_str("\n\n");
            }
        }
    }
    out.push_str(suffix);
    out
}

pub fn strip_ansi_and_collapse_blanks(input: &str) -> String {
    let mut stripped = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                i += 2;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
                continue;
            } else if i + 1 < bytes.len() && bytes[i + 1] == b']' {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
        }
        if let Some(ch) = input[i..].chars().next() {
            stripped.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    let mut collapsed = String::with_capacity(stripped.len());
    let mut blank_run = 0usize;
    for ch in stripped.chars() {
        if ch == '\n' {
            blank_run += 1;
            if blank_run <= 2 {
                collapsed.push('\n');
            }
        } else {
            blank_run = 0;
            collapsed.push(ch);
        }
    }
    collapsed
}

pub fn compact_head_tail(text: &str, max_chars: usize, label: &str) -> String {
    if max_chars == 0 || text.len() <= max_chars {
        return text.to_string();
    }
    let head_len = (max_chars * 2) / 3;
    let tail_len = max_chars.saturating_sub(head_len);
    let omitted = text.len().saturating_sub(head_len + tail_len);
    let head = safe_prefix(text, head_len);
    let tail = safe_suffix(text, tail_len);
    format!("{head}\n\n... [{label} {omitted} chars to save tokens] ...\n\n{tail}")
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Turn;
    use crate::packet::PacketContextMeta;

    #[tokio::test]
    async fn optimization_preserves_the_bounded_worktree_diff_and_its_footer() {
        let diff = format!(
            "diff --git a/test.rs b/test.rs\nindex abc123..def456 100644\n--- a/test.rs\n+++ b/test.rs\n@@ -1,12 +1,12 @@\n{}-old\n+new\n",
            " context\n".repeat(11)
        );
        let prepack = crate::packet::ReviewerPrepack {
            unified_diff: Some(diff.clone()),
            ..Default::default()
        };
        let markdown = crate::packet::format_reviewer_prepack(&prepack, 1000);
        let cfg = OptimizerConfig {
            max_tool_output_chars: 80,
            max_packet_chars: 600,
            ..Default::default()
        };
        let (packet, _) = OptimizationPipeline::from_config(&cfg)
            .with_worktree_prepack(markdown.clone(), cfg.effective_max_packet_chars())
            .run(sample_packet(format!(
                "{}\nPlease review.",
                "notes ".repeat(150)
            )))
            .await
            .unwrap();
        assert!(packet.user_prompt.starts_with(&markdown));
        assert!(packet
            .user_prompt
            .contains("Complete worktree diff attached"));
        assert!(packet.user_prompt.contains(&diff));
        assert!(packet.user_prompt.ends_with("Please review."));
    }

    fn sample_packet(user_prompt: String) -> ContextPacket {
        let len = user_prompt.len();
        ContextPacket {
            system_prompt: "## Role Discipline\nVerify carefully.".into(),
            user_prompt,
            referenced_ids: vec![7],
            estimated_input_chars: "## Role Discipline\nVerify carefully.".len() + len,
            history_turns: Vec::new(),
            include_system: true,
            context: PacketContextMeta::default(),
        }
    }

    #[tokio::test]
    async fn ref_dedup_eliminates_same_packet_and_unchanged_session_refs() {
        let mut pkt = sample_packet(
            "## Referenced Items\n### #7 [Result / @Runner]\nFirst output\n\n### #7 [Result / @Runner]\nDuplicate output\n\n## Instruction\nCheck #7".into(),
        );
        pkt.referenced_ids = vec![7, 7];

        let stage = RefDeduplicator {
            dedup_same_packet: true,
            dedup_session_refs: true,
        };
        let out = stage.optimize(pkt).await.unwrap();
        assert_eq!(out.referenced_ids, vec![7]);
        assert!(out.user_prompt.contains("First output"));
        assert!(!out.user_prompt.contains("Duplicate output"));

        // Now test session dedup on live Continue turn (include_system = false)
        let mut live_pkt = sample_packet(
            "## Referenced Items\n### #7 [Result / @Runner]\nVery long repeated result body\n\n## Instruction\nFollow up on #7".into(),
        );
        live_pkt.include_system = false;
        live_pkt.context.ref_fingerprints.insert(7, "abc123".into());
        live_pkt.context.already_sent_refs.insert(7, "abc123".into());

        let live_out = stage.optimize(live_pkt).await.unwrap();
        assert!(live_out
            .user_prompt
            .contains("[unchanged — already in active session context]"));
        assert!(!live_out.user_prompt.contains("Very long repeated result body"));
    }

    #[tokio::test]
    async fn diff_compactor_strips_index_trims_context_and_suppresses_redundant_file() {
        let mut diff_body = String::from(
            "diff --git a/src/lib.rs b/src/lib.rs\nindex 1234567..89abcde 100644\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,20 +1,20 @@\n",
        );
        for i in 1..=12 {
            diff_body.push_str(&format!(" ctx line {i}\n"));
        }
        diff_body.push_str("-old_value()\n+new_value()\n");
        for i in 13..=24 {
            diff_body.push_str(&format!(" ctx line {i}\n"));
        }

        let big_file = format!("// src/lib.rs\n{}", "fn helper() {}\n".repeat(30));
        let prompt = format!(
            "## Referenced Items\n### #7 [Result / @Runner]\n```rust\n{big_file}```\n\n#### Captured Diff for #7\n```diff\n{diff_body}```\n\n## Instruction\nReview #7"
        );
        let pkt = sample_packet(prompt);
        let stage = DiffOnlyCompactor {
            max_diff_chars: 4000,
            context_lines: 2,
        };
        let out = stage.optimize(pkt).await.unwrap();
        assert!(!out.user_prompt.contains("index 1234567..89abcde"));
        assert!(out.user_prompt.contains("unchanged context lines omitted"));
        assert!(out.user_prompt.contains("+new_value()"));
        assert!(out
            .user_prompt
            .contains("omitted") && out.user_prompt.contains("src/lib.rs"));
    }

    #[tokio::test]
    async fn tool_compactor_strips_ansi_and_preserves_verdict_fences() {
        let noisy_log = format!("\x1b[31mERROR\x1b[0m\n\n\n\n{}\nTAIL_LINE", "x".repeat(500));
        let prompt = format!(
            "## Referenced Items\n### #1 [Result]\n```text\n{noisy_log}\n```\n\n```args0-verdict\n{{\"verdict\":\"confirmed\",\"null_test\":\"a\",\"null_result\":\"b\",\"evidence\":\"c\",\"reasoning\":\"d\"}}\n```\n\n## Instruction\nGo"
        );
        let pkt = sample_packet(prompt);
        let stage = ToolOutputCompactor {
            max_tool_output_chars: 180,
        };
        let out = stage.optimize(pkt).await.unwrap();
        assert!(!out.user_prompt.contains("\x1b[31m"));
        assert!(!out.user_prompt.contains("\n\n\n\n"));
        assert!(out.user_prompt.contains("args0 compacted block"));
        assert!(out.user_prompt.contains("TAIL_LINE"));
        assert!(out.user_prompt.contains("```args0-verdict"));
    }

    #[tokio::test]
    async fn tool_compactor_preserves_question_and_delegate_fences() {
        let padding = "x".repeat(400);
        let prompt = format!(
            "## Referenced Items\n### #1 [Result]\n```text\n{padding}\n```\n\n```args0-question\n{{\"question\":\"Continue?\",\"options\":[\"Yes\",\"No\"]}}\n```\n\n```args0-delegate\n{{\"target_role\":\"Referee\",\"instruction\":\"Verify #1\"}}\n```\n\n## Instruction\nNext"
        );
        let pkt = sample_packet(prompt);
        let stage = ToolOutputCompactor {
            max_tool_output_chars: 180,
        };
        let out = stage.optimize(pkt).await.unwrap();
        assert!(out.user_prompt.contains("```args0-question"));
        assert!(out.user_prompt.contains("```args0-delegate"));
    }

    #[tokio::test]
    async fn stepped_window_keeps_cache_prefix_hash_stable() {
        let cfg = OptimizerConfig {
            max_thread_turns: 4,
            thread_step: 2,
            max_tool_output_chars: 4000,
            ..Default::default()
        };
        let pipeline = OptimizationPipeline::from_config(&cfg);

        let mk_turns = |count: usize| -> Vec<Turn> {
            (0..count)
                .map(|i| Turn {
                    role: if i % 2 == 0 { "user" } else { "assistant" }.into(),
                    content: format!("turn-{i}"),
                })
                .collect()
        };

        let mut p5 = sample_packet("## Instruction\nNext".into());
        p5.history_turns = mk_turns(5);
        let (out5, rep5) = pipeline.run(p5).await.unwrap();
        assert_eq!(out5.history_turns[0].content, "turn-2");

        let mut p6 = sample_packet("## Instruction\nNext".into());
        p6.history_turns = mk_turns(6);
        p6.context.prev_cache_prefix_hash = rep5.cache_prefix_hash.clone();
        let (out6, rep6) = pipeline.run(p6).await.unwrap();
        assert_eq!(out6.history_turns[0].content, "turn-2");
        assert_eq!(rep5.cache_prefix_hash, rep6.cache_prefix_hash);
        assert!(rep6.cache_prefix_reused);

        let mut p7 = sample_packet("## Instruction\nNext".into());
        p7.history_turns = mk_turns(7);
        p7.context.prev_cache_prefix_hash = rep6.cache_prefix_hash.clone();
        let (out7, rep7) = pipeline.run(p7).await.unwrap();
        assert_eq!(out7.history_turns[0].content, "turn-4");
        assert_ne!(rep6.cache_prefix_hash, rep7.cache_prefix_hash);
        assert!(!rep7.cache_prefix_reused);
    }

    #[tokio::test]
    async fn external_jsonrpc_plugin_probe_optimize_timeout_and_fail_open() {
        let dir = std::env::temp_dir().join(format!("args0-opt-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. JSON-RPC 2.0 plugin supporting optimizer/info & optimizer/optimize
        let plugin_py = dir.join("plugin.py");
        std::fs::write(
            &plugin_py,
            r#"import json, os, sys
raw = sys.stdin.readline()
req = json.loads(raw)
method = req.get("method")
req_id = req.get("id")
if method == "optimizer/info":
    sys.stdout.write(json.dumps({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": {
            "name": "sri-proprietary-opt",
            "version": "0.2.0",
            "protocol_version": "1.0",
            "capabilities": ["prune", os.environ.get("TEST_CAP", "default")]
        }
    }) + "\n")
else:
    pkt = req["params"]["packet"]
    pkt["user_prompt"] = pkt["user_prompt"].replace("VERBOSE_FILLER_", "")
    sys.stdout.write(json.dumps({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": {
            "packet": pkt,
            "notes": "pruned filler tokens"
        }
    }) + "\n")
"#,
        )
        .unwrap();

        let mut env = HashMap::new();
        env.insert("TEST_CAP".into(), "env-ok".into());
        let ext = ExternalStdioOptimizer::new(
            vec!["python3".into(), plugin_py.to_string_lossy().into_owned()],
            3000,
            env.clone(),
        );
        let info = ext.probe().await.unwrap();
        assert_eq!(info.name.as_deref(), Some("sri-proprietary-opt"));
        assert_eq!(info.capabilities, vec!["prune", "env-ok"]);
        assert!(!info.legacy);

        let mut cfg = OptimizerConfig::default();
        cfg.external_plugin_cmd = Some(vec![
            "python3".into(),
            plugin_py.to_string_lossy().into_owned(),
        ]);
        cfg.external_plugin_env = env;
        let pipeline = OptimizationPipeline::from_config(&cfg);
        let pkt = sample_packet("## Instruction\nCheck VERBOSE_FILLER_signal".into());
        let (opt_pkt, report) = pipeline.run(pkt).await.unwrap();
        assert!(opt_pkt.user_prompt.contains("Check signal"));
        assert!(report.external_plugin_used);
        assert!(!report.external_plugin_fallback);
        assert!(report
            .stage_metrics
            .iter()
            .any(|s| s.external && s.notes.as_deref() == Some("pruned filler tokens")));

        // 2. Legacy plugin compatibility
        let legacy_py = dir.join("legacy.py");
        std::fs::write(
            &legacy_py,
            r#"import json, sys
req = json.loads(sys.stdin.readline())
pkt = req["packet"]
pkt["user_prompt"] = pkt["user_prompt"] + "\n[legacy]"
sys.stdout.write(json.dumps({"packet": pkt}) + "\n")
"#,
        )
        .unwrap();
        let legacy_ext = ExternalStdioOptimizer::new(
            vec!["python3".into(), legacy_py.to_string_lossy().into_owned()],
            3000,
            HashMap::new(),
        );
        let (legacy_out, _) = legacy_ext
            .optimize_with_notes(sample_packet("## Instruction\nHi".into()))
            .await
            .unwrap();
        assert!(legacy_out.user_prompt.ends_with("[legacy]"));

        // 3. Timeout & fail-open behavior
        let slow_py = dir.join("slow.py");
        std::fs::write(
            &slow_py,
            r#"import sys, time
sys.stderr.write("starting slow work\n")
sys.stderr.flush()
time.sleep(2)
"#,
        )
        .unwrap();
        cfg.external_plugin_cmd = Some(vec![
            "python3".into(),
            slow_py.to_string_lossy().into_owned(),
        ]);
        cfg.external_plugin_timeout_ms = 100;
        cfg.external_plugin_fail_open = true;
        let fail_open_pipe = OptimizationPipeline::from_config(&cfg);
        let (res_pkt, fail_rep) = fail_open_pipe
            .run(sample_packet("## Instruction\nFallback stays intact".into()))
            .await
            .unwrap();
        assert!(res_pkt.user_prompt.contains("Fallback stays intact"));
        assert!(!fail_rep.external_plugin_used);
        assert!(fail_rep.external_plugin_fallback);
        let ext_stage = fail_rep.stage_metrics.iter().find(|s| s.external).unwrap();
        assert!(ext_stage.error.as_deref().unwrap().contains("timed out"));

        // 4. Fail-closed returns error
        cfg.external_plugin_fail_open = false;
        let fail_closed_pipe = OptimizationPipeline::from_config(&cfg);
        let err = fail_closed_pipe
            .run(sample_packet("## Instruction\nFail".into()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
