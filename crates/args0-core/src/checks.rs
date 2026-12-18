//! Deterministic verification checks (`[[checks]]`).
//!
//! Checks are declarative shell commands (e.g. `cargo test --workspace`, `pnpm --dir web build`)
//! executed inside a worktree. Every run records the worktree's snapshot `tree_sha` at start so the
//! UI and agents can tell whether a passing result is still *fresh* for the current tree or has gone
//! *stale* after further edits.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Component, Path};

/// Default per-check timeout when `timeout_secs` is not configured.
pub const DEFAULT_CHECK_TIMEOUT_SECS: u64 = 600;
/// Upper bound for any configured per-check timeout.
pub const MAX_CHECK_TIMEOUT_SECS: u64 = 4 * 60 * 60;
/// Default timeout for ad-hoc `job_run` jobs.
pub const DEFAULT_JOB_TIMEOUT_SECS: u64 = 6 * 60 * 60;
/// Upper bound for any ad-hoc job timeout.
pub const MAX_JOB_TIMEOUT_SECS: u64 = 24 * 60 * 60;
/// Run-name prefix of ad-hoc jobs. `:` is not allowed in `[[checks]]` names, so job runs
/// can never collide with (or be summarized as) a configured check.
pub const JOB_NAME_PREFIX: &str = "job:";

/// True when a run name belongs to an ad-hoc `job_run` job rather than a configured check.
pub fn is_job_run_name(name: &str) -> bool {
    name.starts_with(JOB_NAME_PREFIX)
}
/// Bytes of leading output retained per run.
pub const CHECK_LOG_HEAD_BYTES: usize = 8 * 1024;
/// Bytes of trailing output retained per run.
pub const CHECK_LOG_TAIL_BYTES: usize = 56 * 1024;
/// Maximum bytes retained for a single output line.
pub const CHECK_LOG_MAX_LINE_BYTES: usize = 4 * 1024;

fn default_true() -> bool {
    true
}

fn is_true(v: &bool) -> bool {
    *v
}

/// A declarative verification command from `.args0/config.toml`:
///
/// ```toml
/// [[checks]]
/// name = "cargo-test"
/// cmd = "cargo test --workspace"
/// timeout_secs = 900
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckSpec {
    pub name: String,
    pub cmd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Required checks gate pre-merge readiness; optional checks are informational.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub required: bool,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub deterministic: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Worktree-relative working directory (defaults to the worktree root).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Extra environment variables (supports the same `${...}` templates as `[worktree].env`).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
    /// Ad-hoc `job_run` job (never part of `[[checks]]` config): longer timeouts, runs
    /// concurrently instead of in the worktree's check queue, and no tree-staleness tracking.
    #[serde(skip)]
    pub job: bool,
}

impl CheckSpec {
    pub fn new(name: impl Into<String>, cmd: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            cmd: cmd.into(),
            description: None,
            required: true,
            deterministic: true,
            timeout_secs: None,
            cwd: None,
            env: HashMap::new(),
            job: false,
        }
    }

    /// Builds an ad-hoc job spec; the run name is `job:<name>`.
    pub fn job(name: &str, cmd: impl Into<String>) -> Self {
        let mut spec = Self::new(format!("{JOB_NAME_PREFIX}{name}"), cmd);
        spec.required = false;
        spec.job = true;
        spec
    }

    pub fn effective_timeout_secs(&self) -> u64 {
        let (default, max) = if self.job {
            (DEFAULT_JOB_TIMEOUT_SECS, MAX_JOB_TIMEOUT_SECS)
        } else {
            (DEFAULT_CHECK_TIMEOUT_SECS, MAX_CHECK_TIMEOUT_SECS)
        };
        self.timeout_secs.filter(|t| *t > 0).unwrap_or(default).min(max)
    }

    /// Returns the normalized worktree-relative cwd (or `None` for the worktree root).
    pub fn safe_cwd(&self) -> Result<Option<String>> {
        normalize_worktree_cwd("check", &self.name, self.cwd.as_deref())
    }
}

/// Normalizes a configured worktree-relative working directory, rejecting absolute paths,
/// `..` components, and anything touching `.git`. Returns `None` for the worktree root.
/// `kind`/`name` only label error messages (e.g. `check` / `cargo-test`).
pub fn normalize_worktree_cwd(kind: &str, name: &str, raw: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let mut parts = Vec::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::Normal(p) => {
                let s = p.to_string_lossy();
                if s == ".git" {
                    bail!("{kind} `{name}` cwd must not touch .git");
                }
                parts.push(s.into_owned());
            }
            Component::CurDir => {}
            _ => bail!("{kind} `{name}` cwd `{raw}` must be a relative path inside the worktree"),
        }
    }
    if parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some(parts.join("/")))
    }
}

/// Selector meaning "every configured check"; reserved so it can't shadow a real check.
pub const ALL_CHECKS_SELECTOR: &str = "all";

/// Validates a check name: 1-64 chars of `[A-Za-z0-9._-]`, not the reserved `all`.
pub fn validate_check_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("check name cannot be empty");
    }
    if trimmed.eq_ignore_ascii_case(ALL_CHECKS_SELECTOR) {
        bail!("check name `{trimmed}` is reserved (it selects every check)");
    }
    if trimmed.len() > 64 {
        bail!("check name `{trimmed}` is longer than 64 characters");
    }
    if trimmed != name {
        bail!("check name `{name}` must not have surrounding whitespace");
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("check name `{trimmed}` may only contain letters, digits, '-', '_' and '.'");
    }
    Ok(())
}

/// Validates a full `[[checks]]` list (names, uniqueness, non-empty commands, safe cwd).
pub fn validate_checks(checks: &[CheckSpec]) -> Result<()> {
    let mut seen = HashSet::new();
    for spec in checks {
        validate_check_name(&spec.name)?;
        if !seen.insert(spec.name.to_ascii_lowercase()) {
            bail!("duplicate check name `{}`", spec.name);
        }
        if spec.cmd.trim().is_empty() {
            bail!("check `{}` has an empty `cmd`", spec.name);
        }
        spec.safe_cwd()?;
        for key in spec.env.keys() {
            if key.is_empty() || key.contains('=') || key.contains('\0') {
                bail!("check `{}` has an invalid env key `{key}`", spec.name);
            }
        }
    }
    Ok(())
}

/// Identity of everything that determines what a check run executes: command, cwd, the
/// check's own env, its effective timeout, and the shared `[worktree].env` templates.
/// A stored result is only fresh when its fingerprint matches the current definition.
pub fn check_fingerprint(spec: &CheckSpec, worktree_env: &HashMap<String, String>) -> String {
    let env: BTreeMap<&String, &String> = spec.env.iter().collect();
    let wt_env: BTreeMap<&String, &String> = worktree_env.iter().collect();
    let mut identity = serde_json::json!({
        "v": 1,
        "cmd": spec.cmd,
        "cwd": spec.safe_cwd().ok().flatten(),
        "env": env,
        "timeout_secs": spec.effective_timeout_secs(),
        "worktree_env": wt_env,
    });
    if !spec.deterministic {
        identity["deterministic"] = false.into();
    }
    let digest = Sha256::digest(identity.to_string().as_bytes());
    hex::encode(digest)[..16].to_string()
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum CheckStatus {
    Queued,
    Running,
    Passed,
    Failed,
    TimedOut,
    Cancelled,
    Error,
}

impl CheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckStatus::Queued => "queued",
            CheckStatus::Running => "running",
            CheckStatus::Passed => "passed",
            CheckStatus::Failed => "failed",
            CheckStatus::TimedOut => "timed-out",
            CheckStatus::Cancelled => "cancelled",
            CheckStatus::Error => "error",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw.trim() {
            "queued" => CheckStatus::Queued,
            "running" => CheckStatus::Running,
            "passed" => CheckStatus::Passed,
            "failed" => CheckStatus::Failed,
            "timed-out" => CheckStatus::TimedOut,
            "cancelled" => CheckStatus::Cancelled,
            "error" => CheckStatus::Error,
            _ => return None,
        })
    }

    pub fn is_active(self) -> bool {
        matches!(self, CheckStatus::Queued | CheckStatus::Running)
    }

    pub fn is_terminal(self) -> bool {
        !self.is_active()
    }
}

/// A single execution of a check against a worktree snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckRun {
    pub id: String,
    pub worktree: String,
    pub name: String,
    pub cmd: String,
    #[serde(default)]
    pub required: bool,
    /// Snapshot tree SHA of the worktree when the run started (staleness key).
    #[serde(default)]
    pub tree_sha: Option<String>,
    pub status: CheckStatus,
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// Unix epoch milliseconds.
    pub created_at: i64,
    #[serde(default)]
    pub started_at: Option<i64>,
    #[serde(default)]
    pub finished_at: Option<i64>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    /// Bounded head+tail of combined stdout/stderr (ANSI stripped).
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub output_truncated: bool,
    /// `user` or `@Role` that requested the run.
    #[serde(default)]
    pub triggered_by: String,
    /// `check_fingerprint` of the definition this run executed (staleness key with `tree_sha`).
    #[serde(default)]
    pub spec_fingerprint: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    /// Agent turn `run_id` that initiated this check/job, when started from an agent turn.
    #[serde(default)]
    pub source_run_id: Option<String>,
}

impl CheckRun {
    /// Returns a copy without the potentially large `output` (for list views / broadcasts).
    pub fn without_output(&self) -> Self {
        let mut out = self.clone();
        out.output = String::new();
        out
    }
}

/// Freshness-aware state of a configured check in a given worktree.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CheckState {
    NeverRun,
    Queued,
    Running,
    Passed,
    Failed,
    /// Latest terminal run happened against a different tree than the current one.
    Stale,
}

/// Why a terminal result no longer attests to the current worktree + check definition.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum StaleReason {
    /// The worktree tree differs from the one the run observed (or it changed mid-run).
    TreeChanged,
    /// The current tree could not be snapshotted, so freshness can't be established.
    TreeUnknown,
    /// The check's command/cwd/env/timeout changed since the run.
    DefinitionChanged,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckView {
    pub spec: CheckSpec,
    pub state: CheckState,
    /// Latest run (output stripped).
    #[serde(default)]
    pub latest: Option<CheckRun>,
    /// True when the latest terminal run is not fresh (see `stale_reason`).
    #[serde(default)]
    pub stale: bool,
    #[serde(default)]
    pub stale_reason: Option<StaleReason>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChecksSummary {
    pub total: usize,
    pub required: usize,
    pub passed: usize,
    pub failed: usize,
    pub stale: usize,
    pub running: usize,
    pub never_run: usize,
    /// True when every *required* check passed against the current tree (vacuously true when none).
    pub ready: bool,
    /// Names of required checks that block readiness.
    #[serde(default)]
    pub blocking: Vec<String>,
}

/// Combines configured specs with their latest runs, computing per-check freshness and a
/// pre-merge readiness summary. A terminal result is fresh only when both its `tree_sha`
/// equals `current_tree_sha` and its `spec_fingerprint` matches the current definition
/// (`check_fingerprint(spec, worktree_env)`). `current_tree_sha = None` means the tree could
/// not be snapshotted, in which case nothing terminal is fresh.
pub fn summarize_checks(
    specs: &[CheckSpec],
    latest_runs: &[CheckRun],
    current_tree_sha: Option<&str>,
    worktree_env: &HashMap<String, String>,
) -> (Vec<CheckView>, ChecksSummary) {
    let mut by_name: HashMap<&str, &CheckRun> = HashMap::new();
    for run in latest_runs {
        match by_name.get(run.name.as_str()) {
            Some(existing) if existing.created_at >= run.created_at => {}
            _ => {
                by_name.insert(run.name.as_str(), run);
            }
        }
    }

    let mut views = Vec::with_capacity(specs.len());
    let mut summary = ChecksSummary {
        total: specs.len(),
        ..Default::default()
    };

    for spec in specs {
        if spec.required {
            summary.required += 1;
        }
        let latest = by_name.get(spec.name.as_str()).map(|r| r.without_output());
        let (state, stale_reason) = match latest.as_ref() {
            None => (CheckState::NeverRun, None),
            Some(run) if run.status == CheckStatus::Queued => (CheckState::Queued, None),
            Some(run) if run.status == CheckStatus::Running => (CheckState::Running, None),
            Some(run) => {
                let fingerprint = check_fingerprint(spec, worktree_env);
                let reason = if run.spec_fingerprint.as_deref() != Some(fingerprint.as_str()) {
                    Some(StaleReason::DefinitionChanged)
                } else {
                    match (run.tree_sha.as_deref(), current_tree_sha) {
                        (_, None) => Some(StaleReason::TreeUnknown),
                        (Some(a), Some(b)) if a == b => None,
                        _ => Some(StaleReason::TreeChanged),
                    }
                };
                if reason.is_some() {
                    (CheckState::Stale, reason)
                } else if run.status == CheckStatus::Passed {
                    (CheckState::Passed, None)
                } else {
                    (CheckState::Failed, None)
                }
            }
        };

        match state {
            CheckState::NeverRun => summary.never_run += 1,
            CheckState::Queued | CheckState::Running => summary.running += 1,
            CheckState::Passed => summary.passed += 1,
            CheckState::Failed => summary.failed += 1,
            CheckState::Stale => summary.stale += 1,
        }
        if spec.required && state != CheckState::Passed {
            summary.blocking.push(spec.name.clone());
        }

        views.push(CheckView {
            spec: spec.clone(),
            state,
            latest,
            stale: stale_reason.is_some(),
            stale_reason,
        });
    }

    summary.ready = summary.blocking.is_empty();
    (views, summary)
}

/// Removes ANSI escape sequences (CSI / OSC / single-char escapes) and stray carriage returns.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    // CSI: parameters/intermediates until a final byte in 0x40..=0x7E.
                    for n in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    // OSC: terminated by BEL or ESC '\'.
                    while let Some(n) = chars.next() {
                        if n == '\u{07}' {
                            break;
                        }
                        if n == '\u{1b}' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                Some(_) => {
                    // nF escapes: intermediates 0x20..=0x2F followed by one final byte
                    // (e.g. `ESC ( B` charset selection); otherwise a two-char escape.
                    while chars.peek().is_some_and(|n| ('\u{20}'..='\u{2f}').contains(n)) {
                        chars.next();
                    }
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if c == '\r' {
            continue;
        }
        out.push(c);
    }
    out
}

fn clip_line(line: &str) -> String {
    if line.len() <= CHECK_LOG_MAX_LINE_BYTES {
        return line.to_string();
    }
    let mut end = CHECK_LOG_MAX_LINE_BYTES;
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} … (+{} bytes)", &line[..end], line.len() - end)
}

/// Bounded head+tail line buffer for check output so long-running builds never grow memory
/// or SQLite rows without limit.
#[derive(Debug, Clone)]
pub struct BoundedLog {
    head: Vec<String>,
    head_bytes: usize,
    head_max: usize,
    tail: VecDeque<String>,
    tail_bytes: usize,
    tail_max: usize,
    omitted_lines: usize,
    omitted_bytes: usize,
    head_full: bool,
}

impl Default for BoundedLog {
    fn default() -> Self {
        Self::new(CHECK_LOG_HEAD_BYTES, CHECK_LOG_TAIL_BYTES)
    }
}

impl BoundedLog {
    pub fn new(head_max: usize, tail_max: usize) -> Self {
        Self {
            head: Vec::new(),
            head_bytes: 0,
            head_max,
            tail: VecDeque::new(),
            tail_bytes: 0,
            tail_max,
            omitted_lines: 0,
            omitted_bytes: 0,
            head_full: false,
        }
    }

    /// Pushes a single (already ANSI-stripped) line and returns the clipped line that was stored.
    pub fn push_line(&mut self, raw: &str) -> String {
        let line = clip_line(raw);
        let cost = line.len() + 1;
        if !self.head_full && self.head_bytes + cost <= self.head_max {
            self.head_bytes += cost;
            self.head.push(line.clone());
            return line;
        }
        self.head_full = true;
        self.tail_bytes += cost;
        self.tail.push_back(line.clone());
        while self.tail_bytes > self.tail_max && self.tail.len() > 1 {
            if let Some(dropped) = self.tail.pop_front() {
                self.tail_bytes -= dropped.len() + 1;
                self.omitted_lines += 1;
                self.omitted_bytes += dropped.len() + 1;
            }
        }
        line
    }

    pub fn is_truncated(&self) -> bool {
        self.omitted_lines > 0
    }

    pub fn render(&self) -> String {
        let mut out = String::with_capacity(self.head_bytes + self.tail_bytes + 64);
        for l in &self.head {
            out.push_str(l);
            out.push('\n');
        }
        if self.omitted_lines > 0 {
            out.push_str(&format!(
                "… [{} lines / {} bytes omitted] …\n",
                self.omitted_lines, self.omitted_bytes
            ));
        }
        for l in &self.tail {
            out.push_str(l);
            out.push('\n');
        }
        out
    }
}

/// Splits a raw output byte stream into lines while bounding memory: a line longer than
/// `max_line_bytes` keeps only its first `max_line_bytes` bytes and records how many bytes were
/// dropped, so newline-free output (progress bars, binary noise) can't grow buffers unbounded.
#[derive(Debug)]
pub struct LineAssembler {
    current: Vec<u8>,
    dropped: usize,
    max_line_bytes: usize,
}

impl Default for LineAssembler {
    fn default() -> Self {
        Self::new(CHECK_LOG_MAX_LINE_BYTES)
    }
}

impl LineAssembler {
    pub fn new(max_line_bytes: usize) -> Self {
        Self {
            current: Vec::new(),
            dropped: 0,
            max_line_bytes: max_line_bytes.max(1),
        }
    }

    fn take_line(&mut self) -> String {
        while matches!(self.current.last(), Some(b'\r')) {
            self.current.pop();
        }
        let mut line = strip_ansi(&String::from_utf8_lossy(&self.current));
        if self.dropped > 0 {
            line.push_str(&format!(" … (+{} bytes)", self.dropped));
        }
        self.current.clear();
        self.dropped = 0;
        line
    }

    /// Feeds a chunk and returns every completed (ANSI-stripped) line.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        for segment in chunk.split_inclusive(|b| *b == b'\n') {
            let (body, ends_line) = match segment.last() {
                Some(b'\n') => (&segment[..segment.len() - 1], true),
                _ => (segment, false),
            };
            let room = self.max_line_bytes.saturating_sub(self.current.len());
            let keep = body.len().min(room);
            self.current.extend_from_slice(&body[..keep]);
            self.dropped += body.len() - keep;
            if ends_line {
                out.push(self.take_line());
            }
        }
        out
    }

    /// Flushes a trailing partial line at EOF.
    pub fn finish(&mut self) -> Option<String> {
        if self.current.is_empty() && self.dropped == 0 {
            None
        } else {
            Some(self.take_line())
        }
    }
}

/// Returns at most `max_bytes` from the end of `text` (on a line boundary when possible),
/// prefixed with an omission marker when clipped. Used for compact agent-facing output.
pub fn tail_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    let slice = &text[start..];
    let slice = match slice.find('\n') {
        Some(idx) if idx + 1 < slice.len() => &slice[idx + 1..],
        _ => slice,
    };
    format!("… [{} bytes omitted] …\n{slice}", text.len() - slice.len())
}

fn is_diagnostic_anchor(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("error[")
        || t.starts_with("error:")
        || t.starts_with("FAILED")
        || t.contains("panicked at")
        || t.contains("AssertionError")
        || t.starts_with("FAIL ")
        || t.starts_with("--> ")
        || t.contains(": error TS")
        || t.starts_with("Error:")
}

/// Deterministically distills failing `[[checks]]` output down to deduplicated
/// diagnostic blocks (`error[`, `error:`, `FAILED`, panics, `--> ` locations)
/// with ±2 lines of surrounding context, falling back to `tail_text` if no
/// diagnostic anchors are matched.
pub fn distill_check_output(raw: &str, max_bytes: usize) -> String {
    let cleaned = strip_ansi(raw);
    let lines: Vec<&str> = cleaned.lines().collect();
    if lines.is_empty() {
        return String::new();
    }

    let mut windows: Vec<(usize, usize)> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if is_diagnostic_anchor(line) {
            let start = idx;
            let end = (idx + 4).min(lines.len());
            if let Some(last) = windows.last_mut() {
                if start <= last.1 {
                    last.1 = last.1.max(end);
                    continue;
                }
            }
            windows.push((start, end));
        }
    }

    if windows.is_empty() {
        return tail_text(&cleaned, max_bytes);
    }

    let mut seen = std::collections::HashSet::new();
    let mut blocks = Vec::new();
    for (s, e) in windows {
        let block = lines[s..e].join("\n").trim().to_string();
        if !block.is_empty() && seen.insert(block.clone()) {
            blocks.push(block);
        }
    }

    let combined = format!(
        "[args0 distilled check diagnostics — {} unique block(s)]\n{}",
        blocks.len(),
        blocks.join("\n---\n")
    );
    tail_text(&combined, max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(name: &str, status: CheckStatus, tree: Option<&str>, created_at: i64) -> CheckRun {
        CheckRun {
            id: format!("{name}-{created_at}"),
            worktree: "thread-x".into(),
            name: name.into(),
            cmd: "true".into(),
            required: true,
            tree_sha: tree.map(String::from),
            status,
            exit_code: None,
            created_at,
            started_at: None,
            finished_at: None,
            duration_ms: None,
            output: "lots of output".into(),
            output_truncated: false,
            triggered_by: "user".into(),
            spec_fingerprint: Some(check_fingerprint(&CheckSpec::new(name, "x"), &HashMap::new())),
            error: None,
            source_run_id: None,
        }
    }

    #[test]
    fn check_spec_toml_roundtrip_and_defaults() {
        let raw = r#"
            name = "cargo-test"
            cmd = "cargo test --workspace"
            timeout_secs = 900
            cwd = "./crates"
            [env]
            RUST_BACKTRACE = "1"
        "#;
        let spec: CheckSpec = toml::from_str(raw).unwrap();
        assert!(spec.required);
        assert_eq!(spec.effective_timeout_secs(), 900);
        assert_eq!(spec.safe_cwd().unwrap().as_deref(), Some("crates"));
        let back: CheckSpec = toml::from_str(&toml::to_string(&spec).unwrap()).unwrap();
        assert_eq!(back, spec);

        let mut huge = CheckSpec::new("x", "true");
        huge.timeout_secs = Some(u64::MAX);
        assert_eq!(huge.effective_timeout_secs(), MAX_CHECK_TIMEOUT_SECS);
        huge.timeout_secs = Some(0);
        assert_eq!(huge.effective_timeout_secs(), DEFAULT_CHECK_TIMEOUT_SECS);
    }

    #[test]
    fn job_specs_have_long_timeouts_and_cannot_collide_with_checks() {
        let job = CheckSpec::job("train", "python train.py");
        assert_eq!(job.name, "job:train");
        assert!(job.job && !job.required && is_job_run_name(&job.name));
        assert_eq!(job.effective_timeout_secs(), DEFAULT_JOB_TIMEOUT_SECS);
        let mut long = job.clone();
        long.timeout_secs = Some(10 * 24 * 60 * 60);
        assert_eq!(long.effective_timeout_secs(), MAX_JOB_TIMEOUT_SECS);
        let mut check = CheckSpec::new("test", "x");
        check.timeout_secs = Some(10 * 60 * 60);
        assert_eq!(check.effective_timeout_secs(), MAX_CHECK_TIMEOUT_SECS, "checks keep their cap");
        assert!(!is_job_run_name("test"));
        assert!(validate_check_name("job:train").is_err(), "configured checks can't use the job prefix");
        // `job` is runtime-only and never written to config.
        assert!(!toml::to_string(&job).unwrap().contains("job ="));
    }

    #[test]
    fn validates_names_duplicates_commands_and_cwd() {
        assert!(validate_checks(&[CheckSpec::new("cargo-test", "cargo test")]).is_ok());
        assert!(validate_checks(&[CheckSpec::new("", "x")]).is_err());
        assert!(validate_checks(&[CheckSpec::new("bad name", "x")]).is_err());
        assert!(validate_checks(&[CheckSpec::new("a/b", "x")]).is_err());
        assert!(validate_checks(&[CheckSpec::new("ok", "  ")]).is_err());
        assert!(validate_checks(&[
            CheckSpec::new("Lint", "x"),
            CheckSpec::new("lint", "y")
        ])
        .is_err());
        let mut escape = CheckSpec::new("esc", "x");
        escape.cwd = Some("../outside".into());
        assert!(validate_checks(&[escape.clone()]).is_err());
        escape.cwd = Some("/abs".into());
        assert!(validate_checks(&[escape.clone()]).is_err());
        escape.cwd = Some(".git/hooks".into());
        assert!(validate_checks(&[escape]).is_err());
    }

    #[test]
    fn summarize_tracks_freshness_staleness_and_readiness() {
        let mut lint = CheckSpec::new("lint", "x");
        lint.required = false;
        let specs = vec![
            CheckSpec::new("test", "x"),
            CheckSpec::new("build", "x"),
            lint,
            CheckSpec::new("never", "x"),
        ];
        let runs = vec![
            run("test", CheckStatus::Failed, Some("aaa"), 1),
            run("test", CheckStatus::Passed, Some("bbb"), 2),
            run("build", CheckStatus::Passed, Some("old"), 3),
            run("lint", CheckStatus::Running, Some("bbb"), 4),
        ];
        let no_env = HashMap::new();
        let (views, summary) = summarize_checks(&specs, &runs, Some("bbb"), &no_env);
        assert_eq!(views[0].state, CheckState::Passed);
        assert!(views[0].latest.as_ref().unwrap().output.is_empty());
        assert_eq!(views[1].state, CheckState::Stale);
        assert!(views[1].stale);
        assert_eq!(views[1].stale_reason, Some(StaleReason::TreeChanged));
        assert_eq!(views[2].state, CheckState::Running);
        assert_eq!(views[3].state, CheckState::NeverRun);
        assert_eq!(summary.total, 4);
        assert_eq!(summary.required, 3);
        assert_eq!(summary.passed, 1);
        assert_eq!(summary.stale, 1);
        assert_eq!(summary.running, 1);
        assert_eq!(summary.never_run, 1);
        assert!(!summary.ready);
        assert_eq!(summary.blocking, vec!["build".to_string(), "never".to_string()]);

        // Without a current tree, nothing terminal is fresh.
        let (views, summary) = summarize_checks(&specs[..1], &runs, None, &no_env);
        assert_eq!(views[0].state, CheckState::Stale);
        assert_eq!(views[0].stale_reason, Some(StaleReason::TreeUnknown));
        assert!(!summary.ready);

        // Optional failures don't block; no checks is vacuously ready.
        let mut opt = CheckSpec::new("opt", "x");
        opt.required = false;
        let (_, s) = summarize_checks(
            &[opt],
            &[run("opt", CheckStatus::Failed, Some("t"), 1)],
            Some("t"),
            &no_env,
        );
        assert!(s.ready);
        assert_eq!(s.failed, 1);
        assert!(summarize_checks(&[], &[], None, &no_env).1.ready);
    }

    #[test]
    fn strip_ansi_removes_escape_sequences() {
        let raw = "\u{1b}[1m\u{1b}[32mPASS\u{1b}[0m ok\r\n\u{1b}]0;title\u{07}done\u{1b}(B";
        assert_eq!(strip_ansi(raw), "PASS ok\ndone");
    }

    #[test]
    fn bounded_log_keeps_head_and_tail() {
        let mut log = BoundedLog::new(20, 30);
        for i in 0..100 {
            log.push_line(&format!("line-{i:03}"));
        }
        let text = log.render();
        assert!(log.is_truncated());
        assert!(text.starts_with("line-000\nline-001\n"));
        assert!(text.contains("lines /"));
        assert!(text.trim_end().ends_with("line-099"));
        assert!(text.len() < 200);

        let mut small = BoundedLog::default();
        small.push_line("only");
        assert!(!small.is_truncated());
        assert_eq!(small.render(), "only\n");

        let long = "é".repeat(CHECK_LOG_MAX_LINE_BYTES);
        let stored = BoundedLog::default().push_line(&long);
        assert!(stored.len() < long.len());
        assert!(stored.contains("bytes)"));
    }

    #[test]
    fn tail_text_clips_on_line_boundary() {
        let text = (0..50).map(|i| format!("row {i}")).collect::<Vec<_>>().join("\n");
        let clipped = tail_text(&text, 40);
        assert!(clipped.starts_with("… ["));
        assert!(clipped.ends_with("row 49"));
        assert!(!clipped.contains("row 1\n"));
        assert_eq!(tail_text("short", 40), "short");
    }

    #[test]
    fn status_string_roundtrip() {
        for s in [
            CheckStatus::Queued,
            CheckStatus::Running,
            CheckStatus::Passed,
            CheckStatus::Failed,
            CheckStatus::TimedOut,
            CheckStatus::Cancelled,
            CheckStatus::Error,
        ] {
            assert_eq!(CheckStatus::parse(s.as_str()), Some(s));
            assert_eq!(
                serde_json::to_value(s).unwrap(),
                serde_json::Value::String(s.as_str().into())
            );
        }
    }

    #[test]
    fn definition_change_invalidates_fresh_pass() {
        let spec = CheckSpec::new("test", "x");
        let no_env = HashMap::new();
        let passed = vec![run("test", CheckStatus::Passed, Some("t"), 1)];
        let (views, s) = summarize_checks(&[spec.clone()], &passed, Some("t"), &no_env);
        assert_eq!(views[0].state, CheckState::Passed);
        assert!(s.ready);

        // Same name, same tree, different command => stale, not ready.
        let changed = CheckSpec::new("test", "y");
        let (views, s) = summarize_checks(&[changed], &passed, Some("t"), &no_env);
        assert_eq!(views[0].state, CheckState::Stale);
        assert_eq!(views[0].stale_reason, Some(StaleReason::DefinitionChanged));
        assert!(!s.ready);

        // cwd, env, timeout and shared worktree env all participate in the fingerprint.
        let base = check_fingerprint(&spec, &no_env);
        let mut v = spec.clone();
        v.cwd = Some("web".into());
        assert_ne!(check_fingerprint(&v, &no_env), base);
        let mut v = spec.clone();
        v.env.insert("A".into(), "1".into());
        assert_ne!(check_fingerprint(&v, &no_env), base);
        let mut v = spec.clone();
        v.timeout_secs = Some(5);
        assert_ne!(check_fingerprint(&v, &no_env), base);
        let mut wt_env = HashMap::new();
        wt_env.insert("CARGO_TARGET_DIR".into(), "/x".into());
        assert_ne!(check_fingerprint(&spec, &wt_env), base);
        // `required` and description don't change what runs.
        let mut v = spec.clone();
        v.required = false;
        v.description = Some("d".into());
        assert_eq!(check_fingerprint(&v, &no_env), base);
        // Legacy runs without a fingerprint are never fresh.
        let mut legacy = passed[0].clone();
        legacy.spec_fingerprint = None;
        let (views, _) = summarize_checks(&[spec], &[legacy], Some("t"), &no_env);
        assert_eq!(views[0].stale_reason, Some(StaleReason::DefinitionChanged));
    }

    #[test]
    fn all_is_reserved_check_name() {
        assert!(validate_check_name("all").is_err());
        assert!(validate_check_name("ALL").is_err());
        assert!(validate_check_name("all-tests").is_ok());
    }

    #[test]
    fn line_assembler_bounds_newline_free_output() {
        let mut la = LineAssembler::new(8);
        assert!(la.push(b"abc").is_empty());
        assert_eq!(la.push(b"def\r\nxy"), vec!["abcdef".to_string()]);
        assert_eq!(la.push(b"\n"), vec!["xy".to_string()]);
        // The cap applies to raw bytes (escapes included); stripping happens per line.
        let mut wide = LineAssembler::new(64);
        assert_eq!(wide.push(b"\x1b[31mred\x1b[0m\n"), vec!["red".to_string()]);
        // 1 MiB with no newline keeps only max_line_bytes buffered.
        let huge = vec![b'z'; 1 << 20];
        for chunk in huge.chunks(4096) {
            assert!(la.push(chunk).is_empty());
            assert!(la.current.len() <= 8);
        }
        let tail = la.finish().unwrap();
        assert_eq!(tail, format!("zzzzzzzz … (+{} bytes)", (1 << 20) - 8));
        assert!(la.finish().is_none());
    }

    #[test]
    fn distill_check_output_extracts_and_deduplicates_diagnostics() {
        let noisy = "\
Compiling foo v0.1.0
Compiling bar v0.1.0
\x1b[31merror[E0308]\x1b[0m: mismatched types
 --> src/lib.rs:10:5
  |
10|     123
  |     ^^^ expected `()`, found integer
Compiling baz v0.1.0
\x1b[31merror[E0308]\x1b[0m: mismatched types
 --> src/lib.rs:10:5
  |
10|     123
  |     ^^^ expected `()`, found integer
warning: unused variable
";
        let distilled = distill_check_output(noisy, 4096);
        assert!(distilled.contains("1 unique block(s)"));
        assert!(distilled.contains("error[E0308]: mismatched types"));
        assert!(!distilled.contains("Compiling foo"));

        let no_anchor = "line1\nline2\nline3";
        assert_eq!(distill_check_output(no_anchor, 4096), no_anchor);
    }
}
