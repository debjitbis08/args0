use crate::models::{
    GitPolicy, Message, Role, RoleClass, SessionMode, Turn, Verdict, VerdictSchema,
    WorkspaceProfile, WorktreeScope,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PacketContextMeta {
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub session_mode: Option<SessionMode>,
    #[serde(default)]
    pub ref_fingerprints: HashMap<i64, String>,
    #[serde(default)]
    pub already_sent_refs: HashMap<i64, String>,
    #[serde(default)]
    pub prev_cache_prefix_hash: Option<String>,
}

/// Away-mode guidance, shared by the per-turn prompt body and the mid-turn toggle notice.
pub const AWAY_MODE_GUIDANCE: &str = "The user may be unavailable. Decide routine, reversible \
tradeoffs yourself using project conventions and safe defaults. Continue through verification \
without stopping for preferences or optional follow-up choices. Report significant assumptions \
in your summary. Finish independent work before asking. Use ask_user only when essential \
information or a consequential decision genuinely requires the user. Respect all permission and \
approval requirements.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketAssembleOptions<'a> {
    pub profile: Option<WorkspaceProfile>,
    pub kernel_enabled: bool,
    pub artifacts_enabled: bool,
    pub away_mode: bool,
    pub include_system: bool,
    /// Snapshot orientation selected using the project entry-point settings.
    pub repo_orientation: Option<&'a str>,
    /// Resolved instruction packs for this role, rendered after the role discipline.
    pub packs: &'a [crate::packs::LoadedPack],
}

impl Default for PacketAssembleOptions<'_> {
    fn default() -> Self {
        Self {
            profile: None,
            kernel_enabled: true,
            artifacts_enabled: true,
            away_mode: false,
            include_system: true,
            repo_orientation: None,
            packs: &[],
        }
    }
}
/// Describes the active worktree lease boundary rendered into the agent's prompt packet.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum WorktreeLeasePromptMode {
    #[default]
    Default,
    ReadOnly,
    ScopedWrite {
        #[serde(default)]
        write_paths: Vec<String>,
        #[serde(default)]
        sibling_scopes: Vec<String>,
    },
    ExclusiveCarved {
        #[serde(default)]
        carved_paths: Vec<String>,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorktreeContext {
    pub slug: String,
    pub scope: WorktreeScope,
    pub git_policy: GitPolicy,
    #[serde(default)]
    pub repo_branch: Option<String>,
    #[serde(default)]
    pub snapshot_from_worktree: Option<String>,
    #[serde(default)]
    pub lease_mode: WorktreeLeasePromptMode,
}

/// A self-contained, minimal packet sent to an ACP agent for a single invocation.
/// Only explicitly cited `#ID` items are attached—never the whole room transcript.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextPacket {
    pub system_prompt: String,
    pub user_prompt: String,
    #[serde(default)]
    pub referenced_ids: Vec<i64>,
    #[serde(default)]
    pub estimated_input_chars: usize,
    #[serde(default)]
    pub history_turns: Vec<Turn>,
    #[serde(default = "default_true")]
    pub include_system: bool,
    #[serde(default)]
    pub context: PacketContextMeta,
}

const VERDICT_INSTRUCTION: &str = "\n\nOutput discipline: end your response with a structured verdict in a fenced `args0-verdict` JSON block:\n```args0-verdict\n{\"verdict\": \"confirmed | artifact | needs-this-null | inconclusive\", \"null_test\": \"...\", \"null_result\": \"...\", \"evidence\": \"...\", \"reasoning\": \"...\"}\n```\nKeep your human-readable analysis above the block.";

const CODE_REVIEW_VERDICT_INSTRUCTION: &str = "\n\nOutput discipline: end your response with a structured code-review verdict in a fenced `args0-verdict` JSON block:\n```args0-verdict\n{\"schema\": \"code-review\", \"verdict\": \"approve | request-changes | needs-tests | comment\", \"summary\": \"...\", \"checks_run\": [{\"name\": \"...\", \"status\": \"pass | fail | skipped\", \"detail\": \"...\"}], \"findings\": [{\"severity\": \"blocking | major | minor | nit\", \"file\": \"...\", \"line\": 1, \"message\": \"...\"}], \"risks\": \"...\"}\n```\nKeep your human-readable analysis above the block.";

const RECORD_INSTRUCTION: &str = "\n\nOptional research ledger recording: to persist durable findings, emit fenced `args0-record`, `args0-citation`, or `args0-knowledge` JSON blocks with `{\"title\": \"...\", \"content\": \"...\", \"tags\": [...], \"refs\": [...]}`.";

const DEV_RECORD_INSTRUCTION: &str = "\n\nOptional engineering ledger recording: to persist durable decisions, ADRs, specs, or references, emit fenced `args0-record`, `args0-citation`, or `args0-knowledge` JSON blocks with `{\"title\": \"...\", \"content\": \"...\", \"tags\": [...], \"refs\": [...]}`.";

const QUESTION_BLOCK_INSTRUCTION: &str = "\nInteractive user choices: when asking the user to pick between options mid-turn, call MCP `ask_user`; for turn-end follow-up choices, emit a fenced `args0-question` JSON block (`{\"question\": \"...\", \"options\": [{\"id\": \"...\", \"label\": \"...\", \"recommended\": true}], \"multi_select\": false}`). Do not repeat the same question or option list in plain text when using `ask_user` or `args0-question`, because the workbench renders them interactively.";

const DELEGATION_INSTRUCTION: &str = "\nRole delegation: to hand off work to another `@Role`, call MCP `delegate_to_role` or emit a fenced `args0-delegate` JSON block (`{\"target_role\": \"...\", \"instruction\": \"...\", \"refs\": [...], \"write_paths\": [...]}`). Cold reviewer roles only receive explicitly cited `#ID` references. Delegate only when it gains something (a cheaper tier for a mechanical slice, a stronger tier, parallel disjoint `write_paths` slices, or an isolated review); a same-tier worker handoff is rejected, so implement in-thread instead.";

fn build_mcp_workbench_instruction(role: &Role, opts: PacketAssembleOptions<'_>) -> String {
    let mut tools = Vec::new();
    if role.kernel_access && opts.kernel_enabled {
        tools.push("Kernel (`kernel_status`, `kernel_start`, `kernel_fork`, `kernel_exec`, `kernel_inspect`, `kernel_promote`, `kernel_close_fork`)");
    }
    if role.can_search_records {
        tools.push("Ledger read (`ledger_search`, `ledger_get`)");
    }
    if role.can_record {
        tools.push("Ledger write (`ledger_record`)");
    }
    if opts.artifacts_enabled {
        tools.push("Artifacts (`artifact_list`, `artifact_verify`, `artifact_link`)");
    }
    tools.push("Q&A (`ask_user`)");
    if role.can_delegate {
        tools.push("Delegation (`delegate_to_role`)");
    }
    if role.may_git_commit() {
        tools.push("Git (`git_commit`)");
    }
    tools.push("Inbox (`check_user_messages`)");
    format!(
        "\n\n## Workbench Tools (MCP)\n@{}: {}.\nTreat `[args0 user message]` blocks in tool results as updated instructions; call `check_user_messages` between major steps.",
        role.name,
        tools.join("; ")
    )
}

const READ_ONLY_TURN: &str = "\nFor this turn only, you hold a **READ-ONLY** lease on this shared worktree. Inspect files and run read-only commands freely, but do NOT edit, create, delete, or stage files in the working tree.";

fn read_only_turn_note(wt: &WorktreeContext, is_reviewer: bool) -> &'static str {
    if !is_reviewer
        && wt.git_policy != GitPolicy::Scratch
        && matches!(wt.lease_mode, WorktreeLeasePromptMode::ReadOnly)
    {
        READ_ONLY_TURN
    } else {
        ""
    }
}

fn build_worktree_workflow_instruction(wt: &WorktreeContext, is_reviewer: bool) -> String {
    let branch = wt
        .repo_branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("main");
    let detail = match wt.git_policy {
        GitPolicy::ReviewGated => match wt.scope {
            WorktreeScope::Thread if is_reviewer => format!(
                "You are reviewing in the shared thread worktree `{slug}` (`{branch}`). Inspect files and run checks read-only; do not modify tracked files or create commits unless explicitly asked.",
                slug = wt.slug
            ),
            WorktreeScope::Thread => format!(
                "You are working in the shared thread worktree `{}`. All worker roles in this thread edit the same working tree directly, so no cross-worktree merging is needed. Edit files without creating commits; the human reviews diffs and merges to `{branch}` via the Review Console. If asked to commit, use the MCP `git_commit` tool (commits land on the worktree branch, `args0/{slug}` when detached). Never checkout or modify `{branch}` directly and never run `git push`.",
                wt.slug,
                slug = wt.slug
            ),
            WorktreeScope::Role => format!(
                "You are working in your role-isolated worktree `{}`. Edit files without creating commits; the human reviews diffs and merges to `{branch}` via the Review Console. If asked to commit, use the MCP `git_commit` tool (commits land on the worktree branch, `args0/{slug}` when detached). Never checkout or modify `{branch}` directly and never run `git push`.",
                wt.slug,
                slug = wt.slug
            ),
        },
        GitPolicy::BranchAuto => {
            let scope_label = match wt.scope {
                WorktreeScope::Thread => "shared thread",
                WorktreeScope::Role => "role-isolated",
            };
            format!(
                "You are working in the {scope_label} worktree `{slug}` on branch `args0/{slug}`. You may commit checkpoints on `args0/{slug}` with the MCP `git_commit` tool; the human merges into `{branch}` via the Review Console. Never commit to or modify `{branch}` directly and never run `git push`.",
                slug = wt.slug
            )
        }
        GitPolicy::Scratch => match wt.snapshot_from_worktree.as_deref() {
            Some(src) if !src.trim().is_empty() => format!(
                "You are running in an ephemeral scratch snapshot `{}` copied from worktree `{src}` (including uncommitted edits). Tests and inspections reflect current thread changes, and any scratch edits are discarded when this turn ends. Do not create commits, never modify `{branch}`, and never run `git push`.",
                wt.slug
            ),
            _ => format!(
                "You are running in an ephemeral scratch checkout `{}` of `{branch}`. Any edits are discarded when this turn ends. Do not create commits, never modify `{branch}`, and never run `git push`.",
                wt.slug
            ),
        },
        GitPolicy::WorkspaceRepo => format!(
            "You are working in the separate managed workspace repository `{}`, isolated from the target repository `{branch}`.",
            wt.slug
        ),
    };
    let lease_note = match &wt.lease_mode {
        WorktreeLeasePromptMode::Default => String::new(),
        WorktreeLeasePromptMode::ReadOnly => read_only_turn_note(wt, is_reviewer).to_string(),
        WorktreeLeasePromptMode::ScopedWrite {
            write_paths,
            sibling_scopes,
        } => {
            let owned = write_paths
                .iter()
                .map(|p| format!("`{p}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let sibs = if sibling_scopes.is_empty() {
                String::new()
            } else {
                format!(
                    " Concurrent sibling runs hold leases on: {}.",
                    sibling_scopes
                        .iter()
                        .map(|p| format!("`{p}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            format!(
                "\nLease boundary: You hold a **SCOPED WRITE LEASE** restricted strictly to [{owned}].{sibs} Do NOT modify, format, or delete any file outside your leased paths, and do NOT run mutating `git` commands (`git add`, `git checkout`, `git reset`, `git clean`, `git stash`)."
            )
        }
        WorktreeLeasePromptMode::ExclusiveCarved { carved_paths } => {
            if carved_paths.is_empty() {
                String::new()
            } else {
                let carved = carved_paths
                    .iter()
                    .map(|p| format!("`{p}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "\nLease boundary: Background child slices currently own [{carved}]; do NOT modify files matching those paths while children are active."
                )
            }
        }
    };
    format!("\n\n## Workspace & Git Workflow\n{detail}{lease_note}")
}

impl ContextPacket {
    /// Renders the final prompt text sent to an ACP `session/prompt` turn.
    ///
    /// When continuing a live ACP session that already holds prior context,
    /// callers pass `include_system = false` and `prior_turns = &[]` to avoid
    /// duplicating system prompts and to preserve prompt-cache stability.
    pub fn render_prompt(&self, include_system: bool, prior_turns: &[Turn]) -> String {
        let has_system = include_system && !self.system_prompt.trim().is_empty();
        if !has_system && prior_turns.is_empty() {
            return self.user_prompt.clone();
        }

        let mut out = String::new();
        if has_system {
            out.push_str(self.system_prompt.trim());
            out.push_str("\n\n");
        }
        if !prior_turns.is_empty() {
            out.push_str("## Prior Thread Context\n");
            for turn in prior_turns {
                out.push_str(&format!("### {}\n{}\n\n", turn.role, turn.content.trim()));
            }
        }
        out.push_str(self.user_prompt.trim());
        out
    }

    pub fn total_estimated_chars(&self) -> usize {
        let sys_chars = if self.include_system {
            self.system_prompt.len()
        } else {
            0
        };
        let hist_chars: usize = self
            .history_turns
            .iter()
            .map(|t| t.role.len() + t.content.len() + 6)
            .sum();
        sys_chars + hist_chars + self.user_prompt.len()
    }

    pub fn render_effective_prompt(&self) -> String {
        self.render_prompt(self.include_system, &self.history_turns)
    }

    /// Computes a short deterministic hash representing the cacheable prefix
    /// of this turn so stepped-window turns keep an identical hash across
    /// steps until the window boundary advances.
    pub fn compute_cache_prefix_hash(&self) -> Option<String> {
        if !self.include_system {
            return self
                .context
                .prev_cache_prefix_hash
                .clone()
                .or_else(|| Some(short_sha256("live-session", &self.system_prompt)));
        }
        if let Some(first) = self.history_turns.first() {
            return Some(short_sha256(
                &self.system_prompt,
                &format!("{}\0{}", first.role, first.content),
            ));
        }
        if !self.system_prompt.trim().is_empty() {
            return Some(short_sha256("sys", &self.system_prompt));
        }
        None
    }
}

pub fn short_sha256(a: &str, b: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(a.as_bytes());
    hasher.update(b"\0");
    hasher.update(b.as_bytes());
    let hex_str = hex::encode(hasher.finalize());
    hex_str[..16].to_string()
}

pub fn assemble_packet(
    role: &Role,
    project_memory: Option<&str>,
    user_instruction: &str,
    referenced_messages: &[Message],
) -> ContextPacket {
    assemble_packet_with_diffs(
        role,
        project_memory,
        user_instruction,
        referenced_messages,
        &HashMap::new(),
        0,
    )
}

pub fn assemble_packet_with_diffs(
    role: &Role,
    project_memory: Option<&str>,
    user_instruction: &str,
    referenced_messages: &[Message],
    ref_diffs: &HashMap<i64, String>,
    max_diff_chars: usize,
) -> ContextPacket {
    assemble_packet_with_context(
        role,
        project_memory,
        user_instruction,
        referenced_messages,
        ref_diffs,
        max_diff_chars,
        None,
    )
}

pub fn assemble_packet_with_context(
    role: &Role,
    project_memory: Option<&str>,
    user_instruction: &str,
    referenced_messages: &[Message],
    ref_diffs: &HashMap<i64, String>,
    max_diff_chars: usize,
    worktree: Option<&WorktreeContext>,
) -> ContextPacket {
    assemble_packet_with_options(
        role,
        project_memory,
        user_instruction,
        referenced_messages,
        ref_diffs,
        max_diff_chars,
        worktree,
        PacketAssembleOptions::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn assemble_packet_with_options(
    role: &Role,
    project_memory: Option<&str>,
    user_instruction: &str,
    referenced_messages: &[Message],
    ref_diffs: &HashMap<i64, String>,
    max_diff_chars: usize,
    worktree: Option<&WorktreeContext>,
    opts: PacketAssembleOptions<'_>,
) -> ContextPacket {
    let mut sys = String::new();
    if let Some(mem) = project_memory {
        if !mem.trim().is_empty() {
            sys.push_str("## Project Context\n");
            sys.push_str(mem.trim());
            sys.push_str("\n\n");
        }
    }
    if !role.standing_discipline.trim().is_empty() {
        sys.push_str("## Role Discipline (@");
        sys.push_str(&role.name);
        sys.push_str(")\n");
        sys.push_str(role.standing_discipline.trim());
    }
    sys.push_str(&crate::packs::render_packs(opts.packs));
    if role.want_verdict {
        match role.effective_verdict_schema(opts.profile) {
            VerdictSchema::CodeReview => sys.push_str(CODE_REVIEW_VERDICT_INSTRUCTION),
            VerdictSchema::Research => sys.push_str(VERDICT_INSTRUCTION),
        }
    }
    if role.can_record {
        match opts.profile {
            Some(WorkspaceProfile::Dev) => sys.push_str(DEV_RECORD_INSTRUCTION),
            Some(WorkspaceProfile::Research) | None => sys.push_str(RECORD_INSTRUCTION),
        }
    }
    sys.push_str(&build_mcp_workbench_instruction(role, opts));
    if let Some(wt) = worktree {
        sys.push_str(&build_worktree_workflow_instruction(
            wt,
            role.role_class == RoleClass::Reviewer,
        ));
    }
    sys.push_str(
        "\nPresent plans, walkthroughs, and review material directly in the args0 conversation. \
         Never require the user to run provider-specific commands or open an external agent interface.",
    );
    if role.can_record {
        sys.push_str(
            " For longer documents, save the full text in the ledger and include a summary and the resulting #ID in chat.",
        );
    }
    sys.push_str(QUESTION_BLOCK_INSTRUCTION);
    if role.can_delegate {
        sys.push_str(DELEGATION_INSTRUCTION);
    }
    if let Some(orientation) = opts.repo_orientation.filter(|_| opts.include_system) {
        if let Some(line) = orientation
            .lines()
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            sys.push_str("\n\n");
            sys.push_str(line);
        }
    }

    let mut body = String::new();
    // Keep this in the per-turn body so toggling also works on reused sessions.
    if opts.away_mode {
        body.push_str("## Away mode (this turn only)\n");
        body.push_str(AWAY_MODE_GUIDANCE);
        body.push_str("\n\n");
    }
    // A reused session skips the system prompt, but its lease can change each turn.
    if let Some(wt) = worktree.filter(|_| !opts.include_system) {
        let note = read_only_turn_note(wt, role.role_class == RoleClass::Reviewer);
        if !note.is_empty() {
            body.push_str(note.trim());
            body.push_str("\n\n");
        }
    }
    let mut ref_ids = Vec::with_capacity(referenced_messages.len());
    let mut ref_fingerprints = HashMap::new();
    if !referenced_messages.is_empty() {
        body.push_str("## Referenced Items\n");
        for m in referenced_messages {
            ref_ids.push(m.id);
            ref_fingerprints.insert(
                m.id,
                compute_ref_fingerprint(m, ref_diffs.get(&m.id).map(String::as_str)),
            );
            let title_suffix = m
                .meta
                .get("title")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|t| format!(" — {t}"))
                .unwrap_or_default();
            let header = format!(
                "### #{} [{:?}{}]{}\n",
                m.id,
                m.kind,
                m.role
                    .as_deref()
                    .map(|r| format!(" / @{r}"))
                    .unwrap_or_default(),
                title_suffix,
            );
            body.push_str(&header);
            // Compact handoff: when a structured verdict carries the findings,
            // omit the (often verbose) prose + fenced verdict JSON it duplicates.
            let compact = m.verdict.as_ref().is_some_and(has_structured_verdict);
            if !compact {
                body.push_str(m.content.trim());
                body.push_str("\n\n");
            }
            if let Some(ref v) = m.verdict {
                match v.effective_schema() {
                    VerdictSchema::CodeReview => {
                        body.push_str(&format!(
                            "#### Verdict for #{}\n- Verdict: {:?}\n",
                            m.id, v.verdict
                        ));
                        if !v.summary.trim().is_empty() {
                            body.push_str(&format!("- Summary: {}\n", v.summary.trim()));
                        }
                        if !v.checks_run.is_empty() {
                            let checks = v
                                .checks_run
                                .iter()
                                .map(|c| {
                                    let passed = c.status.trim().eq_ignore_ascii_case("pass");
                                    if c.detail.trim().is_empty() || (compact && passed) {
                                        format!("{} [{}]", c.name, c.status)
                                    } else {
                                        format!("{} [{}] ({})", c.name, c.status, c.detail.trim())
                                    }
                                })
                                .collect::<Vec<_>>()
                                .join("; ");
                            body.push_str(&format!("- Checks run: {checks}\n"));
                        }
                        if !v.findings.is_empty() {
                            body.push_str("- Findings:\n");
                            for f in &v.findings {
                                let loc = match (f.file.as_deref(), f.line) {
                                    (Some(file), Some(line)) => format!(" ({file}:{line})"),
                                    (Some(file), None) => format!(" ({file})"),
                                    _ => String::new(),
                                };
                                body.push_str(&format!(
                                    "  - [{}]{loc} {}\n",
                                    f.severity,
                                    f.message.trim()
                                ));
                            }
                        }
                        if !v.risks.trim().is_empty() {
                            body.push_str(&format!("- Risks: {}\n", v.risks.trim()));
                        }
                        if !v.reasoning.trim().is_empty() {
                            body.push_str(&format!("- Reasoning: {}\n", v.reasoning.trim()));
                        }
                        body.push('\n');
                    }
                    VerdictSchema::Research => {
                        body.push_str(&format!(
                            "#### Verdict for #{}\n- Verdict: {:?}\n- Null test: {}\n- Null result: {}\n- Evidence: {}\n- Reasoning: {}\n\n",
                            m.id,
                            v.verdict,
                            v.null_test.trim(),
                            v.null_result.trim(),
                            v.evidence.trim(),
                            v.reasoning.trim()
                        ));
                    }
                }
            }
            if compact {
                body.push_str(&format!(
                    "_Full review prose omitted to save context; call ledger_get(id: {}) if needed._\n\n",
                    m.id
                ));
            }
            if let Some(diff) = ref_diffs.get(&m.id) {
                let trimmed = diff.trim();
                if !trimmed.is_empty() {
                    let bounded = truncate_utf8_with_marker(trimmed, max_diff_chars);
                    body.push_str(&format!(
                        "#### Captured Diff for #{}\n```diff\n{}\n```\n\n",
                        m.id, bounded
                    ));
                }
            }
        }
    }

    body.push_str("## Instruction\n");
    body.push_str(user_instruction.trim());

    let estimated_input_chars = sys.len() + body.len();
    ContextPacket {
        system_prompt: sys,
        user_prompt: body,
        referenced_ids: ref_ids,
        estimated_input_chars,
        history_turns: Vec::new(),
        include_system: opts.include_system,
        context: PacketContextMeta {
            role: Some(role.name.clone()),
            provider: Some(role.provider.as_str().to_string()),
            model: role.model.clone(),
            ref_fingerprints,
            ..Default::default()
        },
    }
}

/// True when a verdict carries enough structured content to stand in for the
/// message's raw prose in downstream context packets.
pub fn has_structured_verdict(v: &Verdict) -> bool {
    match v.effective_schema() {
        VerdictSchema::CodeReview => {
            !v.summary.trim().is_empty()
                || !v.findings.is_empty()
                || !v.checks_run.is_empty()
                || !v.risks.trim().is_empty()
                || !v.reasoning.trim().is_empty()
        }
        VerdictSchema::Research => {
            !v.null_test.trim().is_empty()
                || !v.null_result.trim().is_empty()
                || !v.evidence.trim().is_empty()
                || !v.reasoning.trim().is_empty()
        }
    }
}

fn compute_ref_fingerprint(m: &Message, diff: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(m.id.to_le_bytes());
    hasher.update(m.content.as_bytes());
    if let Some(d) = diff {
        hasher.update(b"\0diff\0");
        hasher.update(d.as_bytes());
    }
    if let Some(ref v) = m.verdict {
        if let Ok(vj) = serde_json::to_vec(v) {
            hasher.update(b"\0verdict\0");
            hasher.update(&vj);
        }
    }
    let digest = hex::encode(hasher.finalize());
    digest[..16].to_string()
}

fn truncate_utf8_with_marker(text: &str, max_chars: usize) -> String {
    if max_chars == 0 || text.len() <= max_chars {
        return text.to_string();
    }
    let end = utf8_prefix_end(text, max_chars);
    let omitted = text.len().saturating_sub(end);
    format!(
        "{}\n... [diff truncated: {omitted} bytes omitted]",
        &text[..end]
    )
}

fn utf8_prefix_end(text: &str, max_bytes: usize) -> usize {
    let mut end = max_bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

#[derive(Debug, Clone, Default)]
pub struct ReviewerPrepack {
    pub diff_stat: Option<String>,
    pub unified_diff: Option<String>,
    pub checks_summary: Option<String>,
}

/// Formats pre-packed diff, stat, and check results for cold `@Reviewer` turns so
/// routine reviews avoid exploratory `git status` / `git diff` round trips.
pub fn format_reviewer_prepack(prepack: &ReviewerPrepack, max_diff_chars: usize) -> String {
    format_worktree_prepack(prepack, max_diff_chars, "Pre-Packed Review Context")
}

/// Formats pre-packed worktree state under `heading`. Shared by reviewer turns and worker
/// turns (cold: stat + checks + bounded diff; continue: stat + checks only), so agents can
/// skip their opening `git status` / `git diff`.
pub fn format_worktree_prepack(
    prepack: &ReviewerPrepack,
    max_diff_chars: usize,
    heading: &str,
) -> String {
    let mut sections = Vec::new();
    if let Some(stat) = prepack.diff_stat.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        sections.push(format!("### Diff Summary\n{stat}"));
    }
    if let Some(checks) = prepack
        .checks_summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sections.push(format!("### Latest Checks\n{checks}"));
    }
    if let Some(diff) = prepack
        .unified_diff
        .as_deref()
        .filter(|diff| !diff.trim().is_empty())
    {
        let budget = if max_diff_chars == 0 {
            diff.len()
        } else {
            max_diff_chars
        };
        let end = utf8_prefix_end(diff, budget);
        let bounded = truncate_utf8_with_marker(diff, budget);
        let file_sections = crate::git_diff::split_unified_diff_sections(diff);
        let footer = if end < diff.len() {
            let mut files = Vec::new();
            let mut unresolved = false;
            let mut named_bytes = 0;
            for (path, section) in &file_sections {
                let section_end = section.as_ptr() as usize - diff.as_ptr() as usize + section.len();
                if section_end > end {
                    match path {
                        Some(path) if files.len() < 12 && named_bytes + path.len() <= 400 => {
                            let name = crate::entry_points::inline_code(path);
                            named_bytes += name.len();
                            files.push(name);
                        }
                        Some(_) => unresolved = true,
                        None => unresolved = true,
                    }
                }
            }
            let omitted = diff.len() - end;
            if files.is_empty() || unresolved {
                format!("_Diff truncated ({omitted} bytes omitted; use `git diff -- <file>` for files whose diff is unshown or incomplete)._")
            } else {
                format!("_Diff truncated ({omitted} bytes omitted; run git diff -- <file> only for unshown files: {})._",
                    files.join(", "))
            }
        } else if file_sections.iter().all(|(path, _)| path.is_some()) {
            format!("_Complete worktree diff attached (all {} changed file(s)); skip git status / git diff --stat._",
                file_sections.len())
        } else {
            "_Complete worktree diff attached; skip git status / git diff --stat._".to_owned()
        };
        sections.push(format!(
            "### Worktree Diff\n```diff\n{}\n```\n\n{footer}",
            bounded.trim_end_matches('\n')
        ));
    }
    if sections.is_empty() {
        return String::new();
    }
    format!("## {heading}\n{}\n", sections.join("\n\n"))
}

/// Returns `true` when `diff` touches only documentation/text files and has at most
/// `max_lines` added/removed lines.
pub fn is_trivial_docs_diff(diff: &str, max_lines: usize) -> bool {
    let mut files = Vec::new();
    let mut changed_lines = 0usize;
    for line in diff.lines() {
        if let Some(path) = line.strip_prefix("+++ b/") {
            files.push(path.trim());
        } else if (line.starts_with('+') && !line.starts_with("+++"))
            || (line.starts_with('-') && !line.starts_with("---"))
        {
            changed_lines += 1;
        }
    }
    if files.is_empty() || changed_lines > max_lines {
        return false;
    }
    files.into_iter().all(|f| {
        let lower = f.to_ascii_lowercase();
        let name = lower.rsplit('/').next().unwrap_or(&lower);
        lower.ends_with(".md")
            || lower.ends_with(".txt")
            || name == "license"
            || name.starts_with("changelog")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AcpProvider, GitPolicy, MessageKind, RoleClass, RoleRoutingPolicy, SessionMode};

    fn test_role() -> Role {
        Role {
            name: "Referee".into(),
            provider: AcpProvider::ClaudeCode,
            model: None,
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: RoleClass::Reviewer,
            default_mode: SessionMode::Fresh,
            git_policy: GitPolicy::Scratch,
            worktree_scope: None,
            default_lease: None,
            kernel_access: true,
            want_verdict: true,
            verdict_schema: None,
            can_record: false,
            can_search_records: false,
            can_delegate: false,
            auto_approve_permissions: None,
            runner_node: None,
            standing_discipline: "Verify independently.".into(),
            packs: Vec::new(),
            tool_isolation: None,
            models: Vec::new(),
            review_strategy: None,
            routing: RoleRoutingPolicy::default(),
        }
    }

    fn test_message(id: i64, content: &str) -> Message {
        Message {
            id,
            conversation_id: "main".into(),
            kind: MessageKind::Result,
            role: Some("Runner".into()),
            content: content.into(),
            refs: vec![],
            verdict: None,
            diff_blob: Some("deadbeef".into()),
            usage: None,
            meta: HashMap::new(),
            parent_run_id: None,
            delegated_by_message_id: None,
            delegation_depth: 0,
            created_at: 0,
        }
    }

    #[test]
    fn away_mode_applies_to_cold_and_reused_turns_without_changing_system_prompt() {
        let role = test_role();
        for include_system in [true, false] {
            let assemble = |away_mode| {
                assemble_packet_with_options(
                    &role,
                    None,
                    "Check this",
                    &[],
                    &HashMap::new(),
                    0,
                    None,
                    PacketAssembleOptions {
                        include_system,
                        away_mode,
                        ..Default::default()
                    },
                )
            };
            let normal = assemble(false);
            let away = assemble(true);
            assert_eq!(normal.system_prompt, away.system_prompt);
            assert!(!normal.render_effective_prompt().contains("Away mode"));
            let prompt = away.render_effective_prompt();
            assert!(prompt.contains("Away mode (this turn only)"));
            assert!(prompt.contains("Use ask_user only"));
            assert!(prompt.ends_with("Check this"));
        }
    }

    #[test]
    fn orientation_only_changes_the_cold_system_prompt() {
        let role = test_role();
        let snapshot = crate::entry_points::RepoAnalysisSnapshot {
            repo_orientation: "Repo layout: crates, web | Instruction files: AGENTS.md=none".into(),
            ..Default::default()
        };
        let mut cfg = crate::config::EntryPointsConfig::default();
        let assemble = |instruction, include_system, repo_orientation| {
            assemble_packet_with_options(
                &role,
                None,
                instruction,
                &[],
                &HashMap::new(),
                0,
                None,
                PacketAssembleOptions {
                    include_system,
                    repo_orientation,
                    ..Default::default()
                },
            )
        };
        let orientation = snapshot.orientation(&cfg);
        let first = assemble("First instruction", true, orientation);
        let second = assemble("New instruction", true, orientation);
        assert!(first.system_prompt.ends_with(&snapshot.repo_orientation));
        assert_eq!(first.system_prompt, second.system_prompt);
        assert!(!first.user_prompt.contains("Repo layout"));
        let warm = assemble("New instruction", false, orientation);
        assert!(!warm.include_system);
        assert!(!warm.system_prompt.contains("Repo layout"));
        cfg.include_repo_orientation = false;
        assert!(snapshot.orientation(&cfg).is_none());
    }

    #[test]
    fn packs_follow_role_discipline() {
        let role = test_role();
        let packs = vec![crate::packs::LoadedPack {
            manifest: crate::packs::PackManifest {
                name: "ponytail".into(),
                rev: Some("2a1fe842d078".into()),
                ..Default::default()
            },
            body: "Write the least code.".into(),
        }];
        let pkt = assemble_packet_with_options(
            &role,
            None,
            "Do it",
            &[],
            &HashMap::new(),
            0,
            None,
            PacketAssembleOptions {
                packs: &packs,
                ..Default::default()
            },
        );
        let discipline = pkt.system_prompt.find("Verify independently.").unwrap();
        let pack = pkt.system_prompt.find("### Pack: ponytail@2a1fe84\nWrite the least code.").unwrap();
        assert!(discipline < pack);
        let plain = assemble_packet(&role, None, "Do it", &[]);
        assert!(!plain.system_prompt.contains("Instruction Packs"));
    }

    #[test]
    fn shared_reviewer_gets_read_only_worktree_guidance() {
        let mut reviewer = test_role();
        reviewer.git_policy = GitPolicy::ReviewGated;
        let worktree = WorktreeContext {
            slug: "thread-shared".into(),
            scope: WorktreeScope::Thread,
            git_policy: GitPolicy::ReviewGated,
            repo_branch: Some("develop".into()),
            ..Default::default()
        };
        let packet = assemble_packet_with_options(
            &reviewer,
            None,
            "Review",
            &[],
            &HashMap::new(),
            0,
            Some(&worktree),
            PacketAssembleOptions::default(),
        );
        assert!(packet
            .system_prompt
            .contains("reviewing in the shared thread worktree `thread-shared` (`develop`)"));
        assert!(packet
            .system_prompt
            .contains("Inspect files and run checks read-only"));
        assert!(!packet
            .system_prompt
            .contains("Edit files without creating commits"));
        assert!(!packet.system_prompt.contains("git_commit"));
    }

    #[test]
    fn prepack_accounts_for_utf8_and_reports_incomplete_or_unshown_files() {
        let first = "diff --git a/first.rs b/first.rs\n--- a/first.rs\n+++ b/first.rs\n@@ -1 +1 @@\n-a\n+b\n";
        let second = "diff --git a/second file.rs b/second file.rs\n--- a/second file.rs\t\n+++ b/second file.rs\t\n@@ -1 +1 @@\n-a\n+日本語\n";
        let third = "diff --git \"a/\\303\\251.txt\" \"b/\\303\\251.txt\"\nold mode 100644\nnew mode 100755\n";
        let diff = [first, second, third].concat();
        let prepack = ReviewerPrepack {
            unified_diff: Some(diff.clone()),
            ..Default::default()
        };
        let full = format_reviewer_prepack(&prepack, diff.len());
        assert!(full.contains("Complete worktree diff attached (all 3 changed file(s))"));
        let second_unicode = first.len() + second.find('日').unwrap();
        let cut = format_reviewer_prepack(&prepack, second_unicode + 1);
        let omitted = diff.len() - second_unicode;
        assert!(cut.contains(&format!("Diff truncated ({omitted} bytes omitted")));
        assert!(cut.contains("unshown files: `second file.rs`, `é.txt`"));
        assert!(!cut.contains("unshown files: `first.rs`"));
        assert!(!cut.contains('日'));
        assert!(!cut.contains("Complete worktree diff"));
    }

    #[test]
    fn assembles_packet_with_bounded_diffs() {
        let role = test_role();
        let msg = test_message(7, "Implemented fast path");
        let mut diffs = HashMap::new();
        // Include multibyte UTF-8 characters near boundary to verify boundary safety.
        diffs.insert(
            7,
            format!(
                "--- a/lib.rs\n+++ b/lib.rs\n+// café — {}\n",
                "x".repeat(40)
            ),
        );

        let pkt =
            assemble_packet_with_diffs(&role, Some("Repo rules"), "Check #7", &[msg], &diffs, 36);
        assert_eq!(pkt.referenced_ids, vec![7]);
        assert!(pkt.system_prompt.contains("Repo rules"));
        assert!(pkt.system_prompt.contains("structured verdict"));
        assert!(pkt.user_prompt.contains("#### Captured Diff for #7"));
        assert!(pkt.user_prompt.contains("```diff"));
        assert!(pkt.user_prompt.contains("diff truncated:"));
        assert!(pkt.user_prompt.contains("## Instruction\nCheck #7"));
    }

    #[test]
    fn includes_title_verdict_and_record_instruction() {
        use crate::models::{Verdict, VerdictKind};

        let mut role = test_role();
        role.want_verdict = false;
        role.can_record = true;

        let mut msg = test_message(9, "Verified null test.");
        msg.role = Some("Referee".into());
        msg.meta
            .insert("title".into(), serde_json::json!("Gate Check"));
        msg.verdict = Some(Verdict {
            verdict: VerdictKind::Confirmed,
            schema: None,
            null_test: "label shuffle".into(),
            null_result: "chance accuracy".into(),
            evidence: "3 seeds".into(),
            reasoning: "passes cleanly".into(),
            summary: String::new(),
            checks_run: Vec::new(),
            findings: Vec::new(),
            risks: String::new(),
        });

        let pkt = assemble_packet(&role, None, "Summarize #9", &[msg]);
        assert!(pkt.system_prompt.contains("args0-record"));
        assert!(pkt
            .user_prompt
            .contains("### #9 [Result / @Referee] — Gate Check"));
        assert!(pkt.user_prompt.contains("#### Verdict for #9"));
        assert!(pkt.user_prompt.contains("label shuffle"));
    }

    #[test]
    fn renders_prompt_for_continue_and_fallback() {
        let role = test_role();
        let pkt = assemble_packet(&role, None, "Run check", &[]);

        // Live continue turn: only user_prompt is sent.
        assert_eq!(pkt.render_prompt(false, &[]), pkt.user_prompt);

        // Respawned continue turn: includes system prompt and prior turns.
        let turns = vec![
            Turn {
                role: "user".into(),
                content: "Step 1".into(),
            },
            Turn {
                role: "assistant".into(),
                content: "Done 1".into(),
            },
        ];
        let full = pkt.render_prompt(true, &turns);
        assert!(full.contains("## Role Discipline (@Referee)"));
        assert!(full.contains("## Prior Thread Context"));
        assert!(full.contains("### user\nStep 1"));
        assert!(full.contains("### assistant\nDone 1"));
        assert!(full.ends_with("## Instruction\nRun check"));
    }

    #[test]
    fn includes_role_gated_mcp_and_delegation_instructions() {
        let referee = test_role();
        let ref_pkt = assemble_packet(&referee, None, "Check #1", &[]);
        assert!(ref_pkt.system_prompt.contains("kernel_fork"));
        assert!(ref_pkt.system_prompt.contains("artifact_verify"));
        assert!(ref_pkt.system_prompt.contains("ask_user"));
        assert!(!ref_pkt.system_prompt.contains("ledger_search"));
        assert!(!ref_pkt.system_prompt.contains("ledger_record"));
        assert!(!ref_pkt.system_prompt.contains("delegate_to_role"));

        let mut proposer = test_role();
        proposer.name = "Proposer".into();
        proposer.can_search_records = true;
        proposer.can_record = true;
        proposer.can_delegate = true;
        let prop_pkt = assemble_packet(&proposer, None, "Design gate", &[]);
        assert!(prop_pkt.system_prompt.contains("ledger_search"));
        assert!(prop_pkt.system_prompt.contains("ledger_record"));
        assert!(prop_pkt.system_prompt.contains("delegate_to_role"));
        assert!(prop_pkt.system_prompt.contains("args0-question"));
        assert!(prop_pkt.system_prompt.contains("args0-delegate"));

        for packet in [&ref_pkt, &prop_pkt] {
            assert!(packet.system_prompt.contains("directly in the args0 conversation"));
            assert!(packet.system_prompt.contains("provider-specific commands"));
        }
        let ledger_guidance = "save the full text in the ledger";
        assert!(!ref_pkt.system_prompt.contains(ledger_guidance));
        assert!(prop_pkt.system_prompt.contains(ledger_guidance));
    }

    #[test]
    fn includes_cache_stable_worktree_workflow_guidance() {
        let role = Role {
            role_class: RoleClass::Worker,
            ..test_role()
        };
        let thread_wt = WorktreeContext {
            slug: "thread-main".into(),
            scope: WorktreeScope::Thread,
            git_policy: GitPolicy::ReviewGated,
            repo_branch: Some("main".into()),
            snapshot_from_worktree: None,
            ..Default::default()
        };
        let pkt = assemble_packet_with_context(
            &role,
            None,
            "Implement step 1",
            &[],
            &HashMap::new(),
            0,
            Some(&thread_wt),
        );
        assert!(pkt.system_prompt.contains("## Workspace & Git Workflow"));
        assert!(pkt
            .system_prompt
            .contains("shared thread worktree `thread-main`"));
        assert!(pkt
            .system_prompt
            .contains("merges to `main` via the Review Console"));

        let role_wt = WorktreeContext {
            slug: "main-runner".into(),
            scope: WorktreeScope::Role,
            git_policy: GitPolicy::ReviewGated,
            repo_branch: Some("develop".into()),
            snapshot_from_worktree: None,
            ..Default::default()
        };
        let role_pkt = assemble_packet_with_context(
            &role,
            None,
            "Implement",
            &[],
            &HashMap::new(),
            0,
            Some(&role_wt),
        );
        assert!(role_pkt
            .system_prompt
            .contains("role-isolated worktree `main-runner`"));
        assert!(role_pkt.system_prompt.contains("`develop`"));

        let branch_wt = WorktreeContext {
            slug: "thread-main".into(),
            scope: WorktreeScope::Thread,
            git_policy: GitPolicy::BranchAuto,
            repo_branch: Some("main".into()),
            snapshot_from_worktree: None,
            ..Default::default()
        };
        let branch_pkt = assemble_packet_with_context(
            &role,
            None,
            "Checkpoint",
            &[],
            &HashMap::new(),
            0,
            Some(&branch_wt),
        );
        assert!(branch_pkt
            .system_prompt
            .contains("branch `args0/thread-main`"));

        let scratch_wt = WorktreeContext {
            slug: "scratch-deadbeef".into(),
            scope: WorktreeScope::Thread,
            git_policy: GitPolicy::Scratch,
            repo_branch: Some("main".into()),
            snapshot_from_worktree: Some("thread-main".into()),
            ..Default::default()
        };
        let scratch_pkt = assemble_packet_with_context(
            &role,
            None,
            "Verify #1",
            &[],
            &HashMap::new(),
            0,
            Some(&scratch_wt),
        );
        assert!(scratch_pkt.system_prompt.contains(
            "ephemeral scratch snapshot `scratch-deadbeef` copied from worktree `thread-main`"
        ));

        let ws_wt = WorktreeContext {
            slug: "workspace-repo".into(),
            scope: WorktreeScope::Thread,
            git_policy: GitPolicy::WorkspaceRepo,
            repo_branch: Some("main".into()),
            snapshot_from_worktree: None,
            ..Default::default()
        };
        let ws_pkt = assemble_packet_with_context(
            &role,
            None,
            "Explore",
            &[],
            &HashMap::new(),
            0,
            Some(&ws_wt),
        );
        assert!(ws_pkt
            .system_prompt
            .contains("separate managed workspace repository `workspace-repo`"));
    }

    #[test]
    fn dev_packet_uses_code_review_verdict_and_gates_kernel_artifacts() {
        use crate::models::{ReviewCheckResult, ReviewFinding, Verdict};

        let mut reviewer = test_role();
        reviewer.name = "Reviewer".into();
        reviewer.kernel_access = false;
        reviewer.verdict_schema = Some(VerdictSchema::CodeReview);

        let mut prior = test_message(4, "Initial review");
        prior.role = Some("Reviewer".into());
        prior.verdict = Some(Verdict {
            verdict: crate::models::VerdictKind::RequestChanges,
            schema: Some(VerdictSchema::CodeReview),
            null_test: String::new(),
            null_result: String::new(),
            evidence: String::new(),
            reasoning: String::new(),
            summary: "Missing bounds check".into(),
            checks_run: vec![ReviewCheckResult {
                name: "cargo test".into(),
                status: "pass".into(),
                detail: "10 passed".into(),
            }],
            findings: vec![ReviewFinding {
                severity: "blocking".into(),
                file: Some("src/lib.rs".into()),
                line: Some(42),
                message: "Check empty slice".into(),
            }],
            risks: "Panics on empty input".into(),
        });

        let opts = PacketAssembleOptions {
            profile: Some(WorkspaceProfile::Dev),
            kernel_enabled: false,
            artifacts_enabled: false,
            ..Default::default()
        };
        let pkt = assemble_packet_with_options(
            &reviewer,
            None,
            "Re-verify after #4",
            &[prior],
            &HashMap::new(),
            0,
            None,
            opts,
        );
        assert!(pkt.system_prompt.contains("\"schema\": \"code-review\""));
        assert!(!pkt.system_prompt.contains("kernel_fork"));
        assert!(!pkt.system_prompt.contains("artifact_verify"));
        assert!(pkt.user_prompt.contains("Summary: Missing bounds check"));
        assert!(pkt
            .user_prompt
            .contains("[blocking] (src/lib.rs:42) Check empty slice"));
        assert!(pkt.user_prompt.contains("Risks: Panics on empty input"));
    }

    fn code_review_verdict() -> crate::models::Verdict {
        use crate::models::{ReviewCheckResult, ReviewFinding, Verdict, VerdictKind};
        Verdict {
            verdict: VerdictKind::RequestChanges,
            schema: Some(VerdictSchema::CodeReview),
            null_test: String::new(),
            null_result: String::new(),
            evidence: String::new(),
            reasoning: String::new(),
            summary: "Two races remain".into(),
            checks_run: vec![
                ReviewCheckResult {
                    name: "cargo test".into(),
                    status: "pass".into(),
                    detail: "running 109 tests ... ok ".repeat(50),
                },
                ReviewCheckResult {
                    name: "tsc".into(),
                    status: "fail".into(),
                    detail: "TS2345 in App.tsx".into(),
                },
            ],
            findings: vec![ReviewFinding {
                severity: "major".into(),
                file: Some("web/src/components/ReviewConsole.tsx".into()),
                line: Some(149),
                message: "Merge verification can authorize the wrong worktree".into(),
            }],
            risks: "Wrong worktree promoted".into(),
        }
    }

    #[test]
    fn reviewer_handoff_is_compact_with_structured_verdict() {
        let role = test_role();
        let prose = format!(
            "{}\n```args0-verdict\n{{\"schema\": \"code-review\"}}\n```",
            "Lengthy review narration that repeats every finding. ".repeat(200)
        );
        let mut verbose = test_message(12, &prose);
        verbose.role = Some("Reviewer".into());
        let mut compact = verbose.clone();
        compact.verdict = Some(code_review_verdict());
        let mut baseline = verbose.clone();
        baseline.verdict = None;

        let pkt = assemble_packet(&role, None, "Fix #12", &[compact]);
        let full = assemble_packet(&role, None, "Fix #12", &[baseline]);
        let p = &pkt.user_prompt;
        assert!(p.contains("### #12 [Result / @Reviewer]\n#### Verdict for #12"));
        assert!(!p.contains("Lengthy review narration"));
        assert!(!p.contains("args0-verdict"));
        assert!(p.contains("- Verdict: RequestChanges"));
        assert!(p.contains("- Summary: Two races remain"));
        assert!(p.contains(
            "[major] (web/src/components/ReviewConsole.tsx:149) Merge verification can authorize the wrong worktree"
        ));
        assert!(p.contains("- Risks: Wrong worktree promoted"));
        assert!(p.contains("- Checks run: cargo test [pass]; tsc [fail] (TS2345 in App.tsx)"));
        assert!(!p.contains("running 109 tests"));
        assert!(p.contains("call ledger_get(id: 12) if needed"));
        assert!(pkt.user_prompt.len() * 5 < full.user_prompt.len());
    }

    #[test]
    fn handoff_falls_back_to_content_without_structured_verdict() {
        use crate::models::{Verdict, VerdictKind};
        let role = test_role();

        let plain = test_message(3, "Plain reviewer prose.");
        let pkt = assemble_packet(&role, None, "Fix #3", &[plain.clone()]);
        assert!(pkt.user_prompt.contains("Plain reviewer prose."));
        assert!(!pkt.user_prompt.contains("ledger_get(id: 3)"));

        let mut empty = plain;
        empty.verdict = Some(Verdict {
            verdict: VerdictKind::Approve,
            schema: None,
            null_test: String::new(),
            null_result: String::new(),
            evidence: String::new(),
            reasoning: "  ".into(),
            summary: String::new(),
            checks_run: Vec::new(),
            findings: Vec::new(),
            risks: String::new(),
        });
        assert!(!has_structured_verdict(empty.verdict.as_ref().unwrap()));
        let pkt = assemble_packet(&role, None, "Fix #3", &[empty]);
        assert!(pkt.user_prompt.contains("Plain reviewer prose."));
        assert!(pkt.user_prompt.contains("#### Verdict for #3"));
        assert!(!pkt.user_prompt.contains("ledger_get(id: 3)"));
    }

    #[test]
    fn git_commit_tool_is_gated_by_role_class_and_policy() {
        let reviewer = test_role();
        assert_eq!(reviewer.role_class, RoleClass::Reviewer);
        let pkt = assemble_packet(&reviewer, None, "Review", &[]);
        assert!(!pkt.system_prompt.contains("git_commit"));

        let mut coder = test_role();
        coder.name = "Coder".into();
        coder.role_class = RoleClass::Worker;
        coder.git_policy = GitPolicy::ReviewGated;
        let pkt = assemble_packet(&coder, None, "Implement", &[]);
        assert!(pkt.system_prompt.contains("Git (`git_commit`)"));

        let mut scratch_coder = coder.clone();
        scratch_coder.git_policy = GitPolicy::Scratch;
        let pkt = assemble_packet(&scratch_coder, None, "Implement", &[]);
        assert!(!pkt.system_prompt.contains("git_commit"));
    }

    #[test]
    fn worktree_workflow_mentions_git_commit_except_for_scratch() {
        let mk = |git_policy, scope| WorktreeContext {
            slug: "thread-x".into(),
            scope,
            git_policy,
            repo_branch: Some("main".into()),
            snapshot_from_worktree: None,
            ..Default::default()
        };
        for scope in [WorktreeScope::Thread, WorktreeScope::Role] {
            let gated =
                build_worktree_workflow_instruction(&mk(GitPolicy::ReviewGated, scope), false);
            assert!(gated.contains("MCP `git_commit` tool"), "{gated}");
            assert!(gated.contains("`args0/thread-x`"), "{gated}");
            assert!(gated.contains("never run `git push`"), "{gated}");
        }
        let auto = build_worktree_workflow_instruction(
            &mk(GitPolicy::BranchAuto, WorktreeScope::Thread),
            false,
        );
        assert!(
            auto.contains("commit checkpoints on `args0/thread-x` with the MCP `git_commit` tool")
        );
        let scratch = build_worktree_workflow_instruction(
            &mk(GitPolicy::Scratch, WorktreeScope::Thread),
            false,
        );
        assert!(!scratch.contains("git_commit"));
        assert!(scratch.contains("Do not create commits"));
    }

    #[test]
    fn worker_prepack_uses_heading_and_omits_missing_diff() {
        let prepack = ReviewerPrepack {
            diff_stat: Some("1 file(s), +2 / -0 (src/a.rs)".into()),
            unified_diff: None,
            checks_summary: Some("test: Passed".into()),
        };
        let rendered = format_worktree_prepack(&prepack, 100, "Current Worktree State");
        assert!(rendered.starts_with("## Current Worktree State\n"));
        assert!(rendered.contains("### Diff Summary") && rendered.contains("### Latest Checks"));
        assert!(!rendered.contains("### Worktree Diff"));
        assert!(format_worktree_prepack(&ReviewerPrepack::default(), 100, "X").is_empty());
    }

    #[test]
    fn reviewer_prepack_bounds_diff_and_detects_trivial_docs_diffs() {
        let prepack = ReviewerPrepack {
            diff_stat: Some("src/lib.rs (+10/-2)".into()),
            unified_diff: Some(format!("+{}", "a".repeat(500))),
            checks_summary: Some("cargo-test: passed".into()),
        };
        let rendered = format_reviewer_prepack(&prepack, 100);
        assert!(rendered.contains("## Pre-Packed Review Context"));
        assert!(rendered.contains("src/lib.rs (+10/-2)"));
        assert!(rendered.contains("cargo-test: passed"));
        assert!(rendered.contains("diff truncated:"));

        let docs_diff = "\
diff --git a/README.md b/README.md
--- a/README.md
+++ b/README.md
@@ -1 +1,2 @@
 # args0
+New line
";
        assert!(is_trivial_docs_diff(docs_diff, 5));
        assert!(!is_trivial_docs_diff(docs_diff, 0));

        let code_diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1 +1,2 @@
 fn a() {}
+fn b() {}
";
        assert!(!is_trivial_docs_diff(code_diff, 10));
    }
}
