use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum AcpProvider {
    Agy,
    ClaudeCode,
    Codex,
    Custom(String),
}

impl AcpProvider {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Agy => "agy",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Custom(name) => name.as_str(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SessionMode {
    Fresh,
    Continue,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RoleClass {
    Worker,
    Reviewer,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum WorktreeScope {
    /// All worker roles in the same thread share one worktree (`thread-<conv_id>`).
    #[default]
    Thread,
    /// Each worker role gets its own isolated worktree (`<conv_id>-<role>`).
    Role,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum GitPolicy {
    /// Agents edit in isolated worktrees; human approves & commits after review.
    ReviewGated,
    /// Agents may commit experiment code to isolated `args0/<thread>` branches.
    BranchAuto,
    /// Agents commit to a separate managed workspace repo (leaving target repo clean).
    WorkspaceRepo,
    /// Read-only repo view + ephemeral scratch dir (default for cold reviewers).
    Scratch,
}

impl Default for GitPolicy {
    fn default() -> Self {
        Self::ReviewGated
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DelegationPolicy {
    /// Human reviews/approves/edits proposed handoffs before dispatch.
    #[default]
    ApprovalGated,
    /// Automatically dispatches valid delegations within depth/cycle/token bounds.
    Auto,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum McpTransport {
    /// Injects an `args0 mcp-bridge` stdio command per ACP session.
    #[default]
    Stdio,
    /// Uses an authenticated loopback HTTP MCP endpoint when the agent supports it.
    Http,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum MessageKind {
    Note,
    Cell,
    Invocation,
    Result,
    Record,
    Citation,
    Knowledge,
    Artifact,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum WorkspaceProfile {
    Research,
    Dev,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum VerdictSchema {
    Research,
    CodeReview,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum VerdictKind {
    Confirmed,
    Artifact,
    NeedsThisNull,
    Inconclusive,
    Approve,
    RequestChanges,
    NeedsTests,
    Comment,
}

impl VerdictKind {
    pub fn is_passing(&self) -> bool {
        matches!(self, Self::Confirmed | Self::Approve)
    }

    pub fn is_code_review(&self) -> bool {
        matches!(
            self,
            Self::Approve | Self::RequestChanges | Self::NeedsTests | Self::Comment
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewFinding {
    #[serde(default = "default_finding_severity")]
    pub severity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub message: String,
}

fn default_finding_severity() -> String {
    "major".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewCheckResult {
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Verdict {
    pub verdict: VerdictKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<VerdictSchema>,
    #[serde(default)]
    pub null_test: String,
    #[serde(default)]
    pub null_result: String,
    #[serde(default)]
    pub evidence: String,
    #[serde(default)]
    pub reasoning: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks_run: Vec<ReviewCheckResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<ReviewFinding>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub risks: String,
}

impl Verdict {
    pub fn effective_schema(&self) -> VerdictSchema {
        if let Some(s) = self.schema {
            return s;
        }
        if self.verdict.is_code_review()
            || !self.summary.trim().is_empty()
            || !self.findings.is_empty()
            || !self.checks_run.is_empty()
            || !self.risks.trim().is_empty()
        {
            VerdictSchema::CodeReview
        } else {
            VerdictSchema::Research
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Role {
    pub name: String,
    pub provider: AcpProvider,
    /// Optional model ID passed to the ACP agent (`session/set_config_option` / `session/set_model`).
    #[serde(default)]
    pub model: Option<String>,
    /// Optional thinking/reasoning level value (e.g., from ACP `thought_level` config option).
    #[serde(default)]
    pub thinking_level: Option<String>,
    /// Optional ACP mode ID (e.g., from ACP `mode` config option or `session/set_mode`).
    #[serde(default)]
    pub agent_mode: Option<String>,
    /// Additional ACP `session/set_config_option` overrides keyed by `configId`.
    #[serde(default)]
    pub acp_config: HashMap<String, serde_json::Value>,
    #[serde(default = "default_role_class")]
    pub role_class: RoleClass,
    #[serde(default = "default_session_mode")]
    pub default_mode: SessionMode,
    #[serde(default)]
    pub git_policy: GitPolicy,
    /// Optional per-role override of project `worktree_scope` (`thread` vs `role`).
    #[serde(default)]
    pub worktree_scope: Option<WorktreeScope>,
    #[serde(default = "default_true")]
    pub kernel_access: bool,
    #[serde(default)]
    pub want_verdict: bool,
    #[serde(default)]
    pub verdict_schema: Option<VerdictSchema>,
    #[serde(default)]
    pub can_record: bool,
    #[serde(default)]
    pub can_search_records: bool,
    #[serde(default)]
    pub can_delegate: bool,
    /// Optional per-role override of `AcpConfig::auto_approve_permissions`.
    #[serde(default)]
    pub auto_approve_permissions: Option<bool>,
    /// Optional target RunnerNode ID (`None` or `"local"` executes on the hub).
    #[serde(default)]
    pub runner_node: Option<String>,
    #[serde(default)]
    pub standing_discipline: String,
}

impl Role {
    /// Whether the role may use the guarded MCP `git_commit` tool. Reviewers and
    /// scratch-policy roles never commit; the hub additionally checks the turn's
    /// effective policy and refuses protected branches.
    pub fn may_git_commit(&self) -> bool {
        self.role_class != RoleClass::Reviewer && self.git_policy != GitPolicy::Scratch
    }

    pub fn effective_worktree_scope(&self, project_default: WorktreeScope) -> WorktreeScope {
        self.worktree_scope.unwrap_or(project_default)
    }

    pub fn effective_verdict_schema(&self, profile: Option<WorkspaceProfile>) -> VerdictSchema {
        if let Some(schema) = self.verdict_schema {
            return schema;
        }
        match profile {
            Some(WorkspaceProfile::Dev) => VerdictSchema::CodeReview,
            Some(WorkspaceProfile::Research) | None => VerdictSchema::Research,
        }
    }
}

fn default_role_class() -> RoleClass {
    RoleClass::Worker
}

fn default_session_mode() -> SessionMode {
    SessionMode::Continue
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: i64,
    pub conversation_id: String,
    pub kind: MessageKind,
    pub role: Option<String>,
    pub content: String,
    #[serde(default)]
    pub refs: Vec<i64>,
    #[serde(default)]
    pub verdict: Option<Verdict>,
    /// Optional content-addressed blob hash of the git diff produced by this turn.
    #[serde(default)]
    pub diff_blob: Option<String>,
    /// Token / telemetry stats for this message (if produced by an agent).
    #[serde(default)]
    pub usage: Option<TokenUsage>,
    #[serde(default)]
    pub meta: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub parent_run_id: Option<String>,
    #[serde(default)]
    pub delegated_by_message_id: Option<i64>,
    #[serde(default)]
    pub delegation_depth: usize,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub saved_tokens_estimate: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Conversation {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub group_name: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Turn {
    pub role: String,
    pub content: String,
}

/// Stepped cache-stable windowing (ported from mcs_workbench):
/// Advance the start index in discrete jumps of `step` instead of sliding by 1
/// every turn, so prompt-cache prefixes remain byte-stable across `continue`s.
pub fn stable_thread_window<'a>(turns: &'a [Turn], max_turns: usize, step: usize) -> &'a [Turn] {
    if max_turns == 0 || turns.len() <= max_turns {
        return turns;
    }
    let step = step.max(1).min(max_turns);
    let overflow = turns.len() - max_turns;
    let jumps = (overflow + step - 1) / step;
    let start = (jumps * step).min(turns.len());
    &turns[start..]
}

/// Cryptographic manifest for a sealed Tier-2 experiment artifact block
/// (inspired by relweblearner's certified study blocks).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactManifest {
    pub name: String,
    pub sha256_root: String,
    pub git_commit: Option<String>,
    pub source_message_id: Option<i64>,
    pub command: Option<String>,
    pub total_bytes: u64,
    pub files: Vec<ArtifactFileEntry>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactFileEntry {
    pub rel_path: String,
    pub sha256: String,
    pub bytes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stepped_window_stays_prefix_stable() {
        let turns: Vec<Turn> = (0..10)
            .map(|i| Turn {
                role: if i % 2 == 0 { "user" } else { "assistant" }.into(),
                content: format!("t{i}"),
            })
            .collect();

        // Window 6, step 3:
        // len=7 -> overflow=1 -> jumps=1 -> start=3
        // len=8 -> overflow=2 -> jumps=1 -> start=3 (prefix byte-identical!)
        // len=9 -> overflow=3 -> jumps=1 -> start=3 (still byte-identical!)
        // len=10 -> overflow=4 -> jumps=2 -> start=6
        assert_eq!(stable_thread_window(&turns[..7], 6, 3)[0].content, "t3");
        assert_eq!(stable_thread_window(&turns[..8], 6, 3)[0].content, "t3");
        assert_eq!(stable_thread_window(&turns[..9], 6, 3)[0].content, "t3");
        assert_eq!(stable_thread_window(&turns[..10], 6, 3)[0].content, "t6");
    }
}
