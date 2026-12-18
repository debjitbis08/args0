//! Pure operation normalisation and contiguous sequence mining for P5 offload discovery.
//!
//! Never retains command strings, arguments, paths, output, or secrets — only
//! coarse operation categories.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::entry_points::working_set::{is_context_lookup, shell_words, tool_command};

/// Coarse operation category for an ACP tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpCategory {
    Status,
    Diff,
    Log,
    Search,
    RangeRead,
    FileRead,
    List,
    TestRun,
    Build,
    ContextLookup,
    Edit,
}

impl OpCategory {
    /// Stable snake_case identifier used in persisted sequence keys.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Diff => "diff",
            Self::Log => "log",
            Self::Search => "search",
            Self::RangeRead => "range_read",
            Self::FileRead => "file_read",
            Self::List => "list",
            Self::TestRun => "test_run",
            Self::Build => "build",
            Self::ContextLookup => "context_lookup",
            Self::Edit => "edit",
        }
    }
}

/// Format a slice of categories into the canonical `>`-delimited sequence key.
pub fn format_sequence(seq: &[OpCategory]) -> String {
    let mut out = String::new();
    for (idx, op) in seq.iter().enumerate() {
        if idx > 0 {
            out.push('>');
        }
        out.push_str(op.as_str());
    }
    out
}

/// Map a sequence key to a fixed, allowlisted candidate replacement label.
pub fn candidate_replacement(sequence: &str) -> &'static str {
    match sequence {
        "search>range_read" => "context_lookup read/references (P3)",
        "status>diff" => "live diff prepack",
        "diff>range_read" => "reviewer prepack + context_lookup",
        _ if sequence
            .split('>')
            .filter(|part| *part == "range_read")
            .count()
            >= 2 =>
        {
            "evidence reuse (P4)"
        }
        _ => "proposal only",
    }
}

/// Return true when an ACP tool call failed, errored, was cancelled, or did not finish.
pub fn is_call_failed(call: &Value) -> bool {
    if matches!(
        call["status"].as_str(),
        Some("failed" | "error" | "cancelled" | "canceled" | "pending" | "in_progress")
    ) {
        return true;
    }
    let output = &call["output"];
    output["isError"] == true || output["exit_code"].as_i64().is_some_and(|code| code != 0)
}

fn call_input(call: &Value) -> &Value {
    call.get("input")
        .or_else(|| call.get("rawInput"))
        .unwrap_or(&Value::Null)
}

fn has_line_range_input(input: &Value) -> bool {
    [
        "StartLine",
        "start_line",
        "startLine",
        "EndLine",
        "end_line",
        "endLine",
        "offset",
        "limit",
        "line",
    ]
    .iter()
    .any(|key| input.get(*key).is_some_and(|v| !v.is_null()))
}

fn extract_shell_words(call: &Value) -> Vec<String> {
    let input = call_input(call);
    let title = call["title"].as_str().unwrap_or("");
    let command = input
        .get("cmd")
        .or_else(|| input.get("command"))
        .or_else(|| input.is_string().then_some(input));
    let words = if let Some(cmd) = command.and_then(Value::as_str) {
        shell_words(cmd)
    } else if let Some(args) = command.and_then(Value::as_array) {
        args.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    } else if !title.is_empty() {
        shell_words(title)
    } else {
        Vec::new()
    };
    if let [shell, flags, script, ..] = words.as_slice() {
        if matches!(shell.rsplit('/').next(), Some("sh" | "bash" | "zsh"))
            && matches!(flags.as_str(), "-c" | "-lc")
        {
            return shell_words(script);
        }
    }
    words
}

fn categorize_shell_words(words: &[String]) -> Option<OpCategory> {
    let (first, rest) = words.split_first()?;
    let bin = first.rsplit('/').next().unwrap_or(first);
    match bin {
        "git" => {
            let sub = rest.iter().find(|w| !w.starts_with('-'))?.as_str();
            match sub {
                "status" => Some(OpCategory::Status),
                "diff" | "show" => Some(OpCategory::Diff),
                "log" | "blame" => Some(OpCategory::Log),
                "grep" => Some(OpCategory::Search),
                "ls-files" => Some(OpCategory::List),
                _ => None,
            }
        }
        "rg" | "grep" => Some(OpCategory::Search),
        "sed" => rest
            .iter()
            .any(|arg| arg == "-n" || arg == "--quiet" || arg == "--silent")
            .then_some(OpCategory::RangeRead),
        "head" | "tail" | "nl" => Some(OpCategory::RangeRead),
        "cat" => Some(OpCategory::FileRead),
        "ls" | "find" => Some(OpCategory::List),
        "pytest" => Some(OpCategory::TestRun),
        "tsc" => Some(OpCategory::Build),
        "cargo" => match rest.first().map(String::as_str) {
            Some("test") => Some(OpCategory::TestRun),
            Some("build" | "check") => Some(OpCategory::Build),
            _ => None,
        },
        "npm" | "pnpm" => match rest.first().map(String::as_str) {
            Some("test") => Some(OpCategory::TestRun),
            Some("run") if rest.get(1).map(String::as_str) == Some("test") => {
                Some(OpCategory::TestRun)
            }
            Some("exec") if rest.get(1).map(String::as_str) == Some("tsc") => {
                Some(OpCategory::Build)
            }
            _ => None,
        },
        "npx" if rest.first().map(String::as_str) == Some("tsc") => Some(OpCategory::Build),
        "go" if rest.first().map(String::as_str) == Some("test") => Some(OpCategory::TestRun),
        _ => None,
    }
}

/// Normalise an ACP tool call into a coarse operation category.
///
/// Returns `None` for opaque or unrecognised commands. Failed/cancelled calls are
/// still categorised (use [`is_call_failed`] to exclude them from sequences).
pub fn categorize(call: &Value) -> Option<OpCategory> {
    if is_context_lookup(call) {
        return Some(OpCategory::ContextLookup);
    }
    if matches!(
        call["kind"].as_str(),
        Some("edit" | "write" | "delete" | "move")
    ) || matches!(
        tool_command(call),
        "apply_patch" | "write_file" | "edit_file" | "replace" | "edit"
    ) {
        return Some(OpCategory::Edit);
    }

    let words = extract_shell_words(call);
    if let Some(cat) = categorize_shell_words(&words) {
        return Some(cat);
    }

    let input = call_input(call);
    let kind = call["kind"].as_str();
    let cmd = tool_command(call);
    match cmd {
        "rg" | "grep" | "search" => Some(OpCategory::Search),
        "ls" | "find" => Some(OpCategory::List),
        "cat" => Some(OpCategory::FileRead),
        "head" | "tail" | "nl" => Some(OpCategory::RangeRead),
        "read_file" | "view_file" | "read" => {
            if has_line_range_input(input) {
                Some(OpCategory::RangeRead)
            } else {
                Some(OpCategory::FileRead)
            }
        }
        _ => match kind {
            Some("search") => Some(OpCategory::Search),
            Some("read") => {
                if has_line_range_input(input) {
                    Some(OpCategory::RangeRead)
                } else {
                    Some(OpCategory::FileRead)
                }
            }
            _ => None,
        },
    }
}

/// A contiguous mined sequence with its raw call count and collapsed repeat count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinedSequence {
    pub sequence: Vec<OpCategory>,
    pub total_calls: usize,
    pub repeats: usize,
}

/// Mine contiguous 2..=4 operation sequences from one result's tool calls.
///
/// Failed/cancelled or opaque calls break the current contiguous window.
/// Immediate repeats of the same category are collapsed into one.
pub fn mine_sequences_with_counts(calls: &[Value]) -> Vec<MinedSequence> {
    let mut windows: Vec<Vec<(OpCategory, usize)>> = Vec::new();
    let mut current: Vec<(OpCategory, usize)> = Vec::new();

    for call in calls {
        if is_call_failed(call) {
            if !current.is_empty() {
                windows.push(std::mem::take(&mut current));
            }
            continue;
        }
        let Some(cat) = categorize(call) else {
            if !current.is_empty() {
                windows.push(std::mem::take(&mut current));
            }
            continue;
        };
        if let Some((last_cat, count)) = current.last_mut() {
            if *last_cat == cat {
                *count += 1;
                continue;
            }
        }
        current.push((cat, 1));
    }
    if !current.is_empty() {
        windows.push(current);
    }

    let mut out = Vec::new();
    for window in windows {
        for n in 2..=4 {
            if window.len() < n {
                continue;
            }
            for slice in window.windows(n) {
                let sequence: Vec<OpCategory> = slice.iter().map(|(cat, _)| *cat).collect();
                let total_calls: usize = slice.iter().map(|(_, count)| *count).sum();
                let repeats = total_calls.saturating_sub(n);
                out.push(MinedSequence {
                    sequence,
                    total_calls,
                    repeats,
                });
            }
        }
    }
    out
}

/// Mine contiguous 2..=4 operation sequences from one result's tool calls.
pub fn mine_sequences(calls: &[Value]) -> Vec<Vec<OpCategory>> {
    mine_sequences_with_counts(calls)
        .into_iter()
        .map(|item| item.sequence)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn categorize_covers_all_categories_and_redacts_secrets() {
        let cases = [
            (
                json!({"kind": "execute", "input": {"cmd": "git status --short"}}),
                Some(OpCategory::Status),
            ),
            (
                json!({"kind": "execute", "input": {"cmd": "git diff HEAD~1"}}),
                Some(OpCategory::Diff),
            ),
            (
                json!({"kind": "execute", "input": {"cmd": "git log -n 5"}}),
                Some(OpCategory::Log),
            ),
            (
                json!({"kind": "execute", "input": {"cmd": "rg SECRET_TOKEN=sk-live-99999 src/"}}),
                Some(OpCategory::Search),
            ),
            (
                json!({"kind": "read", "input": {"path": "src/lib.rs", "StartLine": 10, "EndLine": 40}}),
                Some(OpCategory::RangeRead),
            ),
            (
                json!({"kind": "execute", "input": {"cmd": "sed -n '1,20p' src/lib.rs"}}),
                Some(OpCategory::RangeRead),
            ),
            (
                json!({"kind": "read", "input": {"path": "src/lib.rs"}}),
                Some(OpCategory::FileRead),
            ),
            (
                json!({"kind": "execute", "input": {"cmd": "cat src/lib.rs"}}),
                Some(OpCategory::FileRead),
            ),
            (
                json!({"kind": "execute", "input": {"cmd": "ls -la crates/"}}),
                Some(OpCategory::List),
            ),
            (
                json!({"kind": "execute", "input": {"cmd": "cargo test -p args0-core"}}),
                Some(OpCategory::TestRun),
            ),
            (
                json!({"kind": "execute", "input": {"cmd": "cargo check --workspace"}}),
                Some(OpCategory::Build),
            ),
            (
                json!({"name": "context_lookup", "kind": "other", "input": {"queries": []}}),
                Some(OpCategory::ContextLookup),
            ),
            (
                json!({"kind": "edit", "input": {"path": "src/lib.rs"}}),
                Some(OpCategory::Edit),
            ),
            (
                json!({"kind": "execute", "input": {"cmd": "curl https://example.com -H 'Authorization: Bearer sk-secret-123'"}}),
                None,
            ),
        ];

        let mut mined_categories = Vec::new();
        for (call, expected) in &cases {
            let got = categorize(call);
            assert_eq!(got, *expected, "call={call}");
            if let Some(cat) = got {
                mined_categories.push(cat);
            }
        }
        let serialized = serde_json::to_string(&mined_categories).unwrap();
        assert!(!serialized.contains("SECRET_TOKEN"));
        assert!(!serialized.contains("sk-live-99999"));
        assert!(!serialized.contains("sk-secret-123"));
        assert!(!serialized.contains("src/lib.rs"));
    }

    #[test]
    fn mine_sequences_respects_windows_repeats_opaque_and_failed() {
        let calls = vec![
            json!({"kind": "execute", "status": "completed", "input": {"cmd": "rg foo src/"}}),
            json!({"kind": "execute", "status": "completed", "input": {"cmd": "rg bar src/"}}),
            json!({"kind": "read", "status": "completed", "input": {"path": "src/a.rs", "StartLine": 1, "EndLine": 10}}),
            // Opaque call breaks the window
            json!({"kind": "execute", "status": "completed", "input": {"cmd": "python3 custom.py"}}),
            json!({"kind": "execute", "status": "completed", "input": {"cmd": "git status"}}),
            json!({"kind": "execute", "status": "completed", "input": {"cmd": "git diff"}}),
            // Failed call excluded and breaks window
            json!({"kind": "execute", "status": "failed", "input": {"cmd": "cargo test"}}),
            json!({"kind": "execute", "status": "completed", "input": {"cmd": "cargo check"}}),
        ];

        let detailed = mine_sequences_with_counts(&calls);
        assert_eq!(
            detailed,
            vec![
                MinedSequence {
                    sequence: vec![OpCategory::Search, OpCategory::RangeRead],
                    total_calls: 3,
                    repeats: 1,
                },
                MinedSequence {
                    sequence: vec![OpCategory::Status, OpCategory::Diff],
                    total_calls: 2,
                    repeats: 0,
                },
            ]
        );

        let plain = mine_sequences(&calls);
        assert_eq!(
            plain,
            vec![
                vec![OpCategory::Search, OpCategory::RangeRead],
                vec![OpCategory::Status, OpCategory::Diff],
            ]
        );
    }

    #[test]
    fn mine_sequences_emits_ngrams_2_to_4() {
        let calls = vec![
            json!({"kind": "execute", "status": "completed", "input": {"cmd": "git status"}}),
            json!({"kind": "execute", "status": "completed", "input": {"cmd": "git diff"}}),
            json!({"kind": "execute", "status": "completed", "input": {"cmd": "rg fn src/"}}),
            json!({"kind": "read", "status": "completed", "input": {"path": "src/a.rs", "StartLine": 1, "EndLine": 5}}),
            json!({"kind": "execute", "status": "completed", "input": {"cmd": "cargo test"}}),
        ];
        let seqs = mine_sequences(&calls);
        // 5 distinct categories: 4 bigrams + 3 trigrams + 2 4-grams = 9
        assert_eq!(seqs.len(), 9);
        assert!(seqs.iter().all(|s| (2..=4).contains(&s.len())));
    }
}
