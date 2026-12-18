use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::EntryPointsConfig;
use crate::models::{Message, MessageKind};

use super::query::KnownPaths;
use super::{
    TurnEntryPointTelemetry,
    candidate_row, inline_code, render_card, CardRow, EntryPointMode, EntryPointPlan, FileAnchor,
    LineRange, PromptQuery, RepoAnalysisView, RepoUsageProfile,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkingSetSource {
    Read,
    Cited,
    Edited,
}

impl WorkingSetSource {
    fn weight(self) -> f32 {
        match self {
            Self::Read => 1.0,
            Self::Cited => 2.0,
            Self::Edited => 3.0,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Cited => "cited",
            Self::Edited => "edited",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadWorkingFile {
    pub path: String,
    pub score: f32,
    pub source: WorkingSetSource,
    pub ranges: Vec<LineRange>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThreadWorkingSet {
    pub files: Vec<ThreadWorkingFile>,
}

#[derive(Default)]
struct Evidence {
    edited: BTreeSet<String>,
    cited: BTreeSet<FileAnchor>,
    read: BTreeSet<FileAnchor>,
}

/// Builds navigation hints from prior results in the given conversation. Only worker dispatch
/// should supply history here. The optional root resolves absolute tool paths within that checkout.
pub fn build_thread_working_set(
    conversation_id: &str,
    prior_messages: &[Message],
    known_files: &[&str],
    worktree_root: Option<&Path>,
) -> ThreadWorkingSet {
    let known = KnownPaths::new(known_files.iter().copied());
    let mut turns: Vec<_> = prior_messages
        .iter()
        .filter(|m| m.kind == MessageKind::Result && m.conversation_id == conversation_id)
        .collect();
    turns.sort_by_key(|m| (m.created_at, m.id));
    let mut files = BTreeMap::<String, ThreadWorkingFile>::new();
    for (age, turn) in turns.into_iter().rev().enumerate() {
        let mut evidence = Evidence {
            cited: known.mentions(&turn.content, false),
            ..Default::default()
        };
        if let Some(rows) = turn.meta.get("diff_files").and_then(Value::as_array) {
            for row in rows {
                if let Some(anchor) = row
                    .as_str()
                    .or_else(|| row["path"].as_str())
                    .and_then(|p| known.resolve(p, false))
                {
                    evidence.edited.insert(anchor.path);
                }
            }
        }
        if let Some(calls) = turn.meta.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                evidence
                    .read
                    .extend(read_tool_paths(call, &known, worktree_root));
            }
        }

        let decay = 1.0 / (1.0 + age as f32 * 0.25);
        // Each source contributes at most once per path per turn, independent of repeated reads.
        let edited = evidence
            .edited
            .into_iter()
            .map(|path| FileAnchor { path, lines: None });
        for (source, anchors) in [
            (WorkingSetSource::Edited, edited.collect::<Vec<_>>()),
            (
                WorkingSetSource::Cited,
                evidence.cited.into_iter().collect(),
            ),
            (WorkingSetSource::Read, evidence.read.into_iter().collect()),
        ] {
            let mut seen = HashSet::new();
            for anchor in anchors {
                let first = seen.insert(anchor.path.clone());
                let file = files
                    .entry(anchor.path.clone())
                    .or_insert_with(|| ThreadWorkingFile {
                        path: anchor.path,
                        score: 0.0,
                        source,
                        ranges: Vec::new(),
                    });
                if first {
                    file.score += source.weight() * decay;
                }
                file.source = file.source.max(source);
                file.ranges.extend(anchor.lines);
            }
        }
    }
    let mut files: Vec<_> = files.into_values().collect();
    for file in &mut files {
        file.ranges.sort_unstable();
        let mut merged: Vec<LineRange> = Vec::new();
        for range in file.ranges.drain(..) {
            if let Some(last) = merged
                .last_mut()
                .filter(|last| range.start_line <= last.end_line.saturating_add(11))
            {
                last.end_line = last.end_line.max(range.end_line);
            } else {
                merged.push(range);
            }
        }
        file.ranges = merged;
    }
    files.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.path.cmp(&b.path))
    });
    ThreadWorkingSet { files }
}

fn read_tool_paths(call: &Value, known: &KnownPaths<'_>, root: Option<&Path>) -> Vec<FileAnchor> {
    parse_reads(call, Some(known), root)
}

/// Use explicit paths from completed reads. The caller must verify them against live files.
pub fn evidence_reads(call: &Value, root: &Path) -> Vec<FileAnchor> {
    let output = &call["output"];
    if !matches!(call["status"].as_str(), Some("completed" | "success" | "succeeded"))
        || output["isError"] == true
        || output["exit_code"].as_i64().is_some_and(|code| code != 0)
    {
        return Vec::new();
    }
    parse_reads(call, None, Some(root))
}

fn parse_reads(call: &Value, known: Option<&KnownPaths<'_>>, root: Option<&Path>) -> Vec<FileAnchor> {
    if matches!(
        call["status"].as_str(),
        Some("failed" | "error" | "cancelled" | "canceled" | "pending" | "in_progress")
    ) {
        return Vec::new();
    }
    let title = call["title"].as_str().unwrap_or("").trim();
    let kind = call["kind"].as_str();
    let input = call
        .get("input")
        .or_else(|| call.get("rawInput"))
        .unwrap_or(&Value::Null);
    let field = |keys: &[&str]| keys.iter().find_map(|key| input.get(key));
    let command = field(&["cmd", "command"]).or_else(|| input.is_string().then_some(input));
    let resolve = |raw: &str, range: Option<LineRange>| {
        let raw = raw.trim().trim_matches(['`', '"', '\'']);
        let path = Path::new(raw);
        let relative = if path.is_absolute() {
            path.strip_prefix(root?).ok()?.to_str()?
        } else {
            raw
        };
        let mut anchor = match known {
            Some(paths) => paths.resolve(relative, false)?,
            None => FileAnchor {
                path: relative.trim_start_matches("./").to_owned(),
                lines: None,
            },
        };
        if range.is_some() {
            anchor.lines = range;
        }
        Some(anchor)
    };
    let reads_title = title
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()
        .is_some_and(|word| {
            [
                "read",
                "read_file",
                "view_file",
                "cat",
                "sed",
                "head",
                "tail",
                "nl",
            ]
            .iter()
            .any(|label| word.eq_ignore_ascii_case(label))
        });
    let is_shell = matches!(
        kind,
        Some("execute" | "terminal" | "shell" | "other" | "unknown") | None
    ) || title.starts_with("exec_command");
    if is_shell {
        let words = if let Some(command) = command.and_then(Value::as_str) {
            shell_words(command)
        } else if let Some(args) = command.and_then(Value::as_array) {
            args.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        } else {
            shell_words(title)
        };
        let script_words;
        let words = if let [shell, flags, script, ..] = words.as_slice() {
            if matches!(shell.rsplit('/').next(), Some("sh" | "bash" | "zsh"))
                && matches!(flags.as_str(), "-c" | "-lc")
            {
                script_words = shell_words(script);
                &script_words
            } else {
                &words
            }
        } else {
            &words
        };
        let reads = shell_reads(words);
        if command.is_some() || !reads.is_empty() {
            return reads
                .into_iter()
                .filter_map(|(p, range)| resolve(p, range))
                .collect();
        }
    }
    if kind != Some("read")
        && (kind.is_some_and(|kind| !matches!(kind, "other" | "unknown")) || !reads_title)
    {
        return Vec::new();
    }
    if let Some(path) = field(&[
        "Path",
        "AbsolutePath",
        "path",
        "file_path",
        "filePath",
        "file",
        "File",
    ])
    .and_then(Value::as_str)
    {
        let number = |keys: &[&str]| {
            let value = field(keys)?;
            value
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .or_else(|| value.as_str()?.parse().ok())
        };
        let end = number(&["EndLine", "end_line", "endLine"]);
        let start = number(&["StartLine", "start_line", "startLine", "offset", "line"]);
        let range = start.and_then(|start| {
            let end = end
                .or_else(|| number(&["limit"]).map(|n| start.saturating_add(n.saturating_sub(1))));
            LineRange::new(start, end.unwrap_or(start))
        });
        return resolve(path, range).into_iter().collect();
    }

    let words = shell_words(title);
    let from_shell = shell_reads(&words);
    if !from_shell.is_empty() {
        return from_shell
            .into_iter()
            .filter_map(|(p, range)| resolve(p, range))
            .collect();
    }
    let Some(known) = known else { return Vec::new() };
    known
        .mentions(title, false)
        .into_iter()
        .chain(
            title.split_whitespace().filter_map(|word| {
                resolve(word.trim_matches(['(', ')', '[', ']', ',', ':']), None)
            }),
        )
        .collect()
}

/// Score delivered predictions using only evidence from the completed turn.
pub fn evaluate_entry_points<'a>(
    plan: EntryPointPlan,
    calls: &[Value],
    diff_paths: impl IntoIterator<Item = &'a str>,
    response: &str,
    worktree_root: Option<&Path>,
) -> TurnEntryPointTelemetry {
    let known = KnownPaths::new(plan.predicted_files.iter().map(String::as_str));
    let reads: HashSet<_> = calls
        .iter()
        .flat_map(|call| read_tool_paths(call, &known, worktree_root))
        .map(|anchor| anchor.path)
        .collect();
    let targets: HashSet<_> = diff_paths
        .into_iter()
        .filter_map(|path| known.resolve(path, false))
        .chain(known.mentions(response, false))
        .map(|anchor| anchor.path)
        .collect();
    let top_five = plan.predicted_files.iter().take(5);
    let top_five_count = top_five.len();
    let top_five_hits = top_five.filter(|path| targets.contains(*path)).count();
    TurnEntryPointTelemetry {
        mode: plan.mode,
        chars: plan.markdown.chars().count(),
        build_ms: plan.build_ms,
        hit_read_count: reads.len(),
        hit_target_count: targets.len(),
        hit_at_5: top_five_hits > 0,
        precision_at_k: targets.len() as f32 / plan.predicted_files.len().max(1) as f32,
        precision_at_5: (top_five_count > 0)
            .then(|| top_five_hits as f32 / top_five_count as f32),
        pre_edit_tool_calls: u32::try_from(pre_edit_tool_calls(calls)).unwrap_or(u32::MAX),
        predicted_files: plan.predicted_files,
    }
}

/// How the per-turn target set for outcome scoring was established.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetBasis {
    /// Policy-allowed paths changed by this turn, from a pre/post-turn tree diff.
    TurnDiff,
    /// The diff basis was missing or ambiguous; edit metrics are unknown.
    Unknown,
    /// Reviewers are never scored against edits.
    NotApplicable,
}

/// Outcome measurements for one turn, independent of whether a hint was shown.
///
/// Recorded for every arm so control, shadow and active turns are comparable.
/// Edit metrics are `None` when the target set is unknown, not applicable,
/// or empty; `calls_before_edit` is `None` when the turn made no edit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnOutcomeMetrics {
    pub target_basis: TargetBasis,
    pub eligible_target_count: Option<usize>,
    pub top_five_count: Option<usize>,
    pub top_five_hits: Option<usize>,
    pub recall_at_5: Option<f32>,
    pub precision_at_5: Option<f32>,
    pub navigation_calls: usize,
    #[serde(default)]
    pub context_lookup_calls: usize,
    pub total_calls: usize,
    pub calls_before_edit: Option<usize>,
}

/// Score a turn's outcome. `targets` must already be deduplicated and
/// policy-filtered changed paths (`None` = unknown); `predicted` is the
/// candidate's ranked file list when one was computed (active or shadow).
pub fn score_turn_outcome(
    predicted: Option<&[String]>,
    calls: &[Value],
    targets: Option<&BTreeSet<String>>,
    basis: TargetBasis,
) -> TurnOutcomeMetrics {
    let targets = match basis {
        TargetBasis::TurnDiff => targets,
        TargetBasis::Unknown | TargetBasis::NotApplicable => None,
    };
    let basis = if basis == TargetBasis::TurnDiff && targets.is_none() {
        TargetBasis::Unknown
    } else {
        basis
    };
    let mut top_five: Vec<&str> = Vec::new();
    for path in predicted.unwrap_or_default() {
        if top_five.len() == 5 {
            break;
        }
        if !top_five.contains(&path.as_str()) {
            top_five.push(path);
        }
    }
    let scored = targets.filter(|t| !t.is_empty()).zip(predicted);
    let hits = scored.map(|(t, _)| top_five.iter().filter(|p| t.contains(**p)).count());
    TurnOutcomeMetrics {
        target_basis: basis,
        eligible_target_count: targets.map(BTreeSet::len),
        top_five_count: predicted.map(|_| top_five.len()),
        top_five_hits: hits,
        recall_at_5: scored
            .zip(hits)
            .map(|((t, _), h)| h as f32 / t.len() as f32),
        precision_at_5: hits
            .filter(|_| !top_five.is_empty())
            .map(|h| h as f32 / top_five.len() as f32),
        context_lookup_calls: calls.iter().filter(|c| is_context_lookup(c)).count(),
        navigation_calls: calls.iter().filter(|c| is_navigation_call(c)).count(),
        total_calls: calls.len(),
        calls_before_edit: first_edit_index(calls),
    }
}

pub(crate) fn is_context_lookup(call: &Value) -> bool {
    ["name", "title", "tool_name", "tool"].iter().any(|key| {
        call[*key].as_str().is_some_and(|s| s.contains("context_lookup"))
    })
}

fn is_navigation_call(call: &Value) -> bool {
    if is_context_lookup(call) {
        return true;
    }
    match tool_command(call) {
        "rg" | "grep" | "cat" | "ls" | "sed" | "head" | "tail" | "nl" | "find" | "read_file"
        | "view_file" | "read" | "search" => true,
        "git" => {
            let input = &call["input"];
            let command = input["cmd"]
                .as_str()
                .or_else(|| input["command"].as_str())
                .or_else(|| call["title"].as_str())
                .unwrap_or("");
            command.split_whitespace().skip(1).find(|w| !w.starts_with('-')).is_some_and(|sub| {
                matches!(
                    sub,
                    "status" | "diff" | "log" | "show" | "grep" | "ls-files" | "blame" | "rev-parse"
                )
            })
        }
        _ => false,
    }
}

fn first_edit_index(calls: &[Value]) -> Option<usize> {
    calls.iter().position(|call| {
        matches!(call["kind"].as_str(), Some("edit" | "write" | "delete" | "move"))
            || matches!(tool_command(call), "apply_patch" | "write_file" | "edit_file" | "replace")
    })
}

fn pre_edit_tool_calls(calls: &[Value]) -> usize {
    first_edit_index(calls).unwrap_or(calls.len())
}

/// Aggregate verified reads and opening tool activity from stored results.
pub fn profile_repo_usage(
    results: &[Message],
    known_files: &[&str],
    worktrees_dir: &Path,
) -> RepoUsageProfile {
    let known = KnownPaths::new(known_files.iter().copied());
    let mut profile = RepoUsageProfile::default();
    let mut chunk_reads = BTreeMap::<String, usize>::new();
    let mut openings = BTreeMap::<String, usize>::new();
    let mut counts = [0_usize; 2];
    let mut pre_edit = [0_usize; 2];
    let mut baseline_calls = 0;
    let mut baseline_turns = 0;
    for result in results {
        let Some(calls) = result
            .meta
            .get("tool_calls")
            .and_then(Value::as_array)
            .filter(|calls| !calls.is_empty())
        else {
            continue;
        };
        let root = result
            .meta
            .get("worktree")
            .and_then(Value::as_str)
            .filter(|slug| {
                !slug.is_empty() && *slug != "." && *slug != ".." && !slug.contains(['/', '\\'])
            })
            .map(|slug| worktrees_dir.join(slug));
        let mut used: HashSet<_> = known
            .mentions(&result.content, false)
            .into_iter()
            .map(|a| a.path)
            .collect();
        if let Some(rows) = result.meta.get("diff_files").and_then(Value::as_array) {
            used.extend(rows.iter().filter_map(|row| {
                let path = row.as_str().or_else(|| row["path"].as_str())?;
                Some(known.resolve(path, false)?.path)
            }));
        }
        let mut reads = BTreeMap::<String, usize>::new();
        for call in calls {
            let mut ranged = HashSet::new();
            for anchor in read_tool_paths(call, &known, root.as_deref()) {
                let count = reads.entry(anchor.path.clone()).or_default();
                if anchor.lines.is_some() && ranged.insert(anchor.path) {
                    *count += 1;
                }
            }
        }
        profile.turns_analyzed += 1;
        profile.unique_reads += reads.len();
        for (path, ranged) in reads {
            profile.unused_reads += usize::from(!used.contains(&path));
            if ranged >= 3 {
                *chunk_reads.entry(path).or_default() += ranged;
            }
        }
        let opening = tool_command(&calls[0]);
        *openings.entry(opening.to_owned()).or_default() += 1;
        let warm = usize::from(
            result
                .meta
                .get("cache_prefix_reused")
                .and_then(Value::as_bool)
                == Some(true),
        );
        counts[warm] += 1;
        let before_edit = pre_edit_tool_calls(calls);
        pre_edit[warm] += before_edit;
        if warm == 0
            && result
                .meta
                .get("entry_points")
                .and_then(|entry| entry["chars"].as_u64())
                .unwrap_or_default()
                == 0
        {
            baseline_calls += before_edit;
            baseline_turns += 1;
        }
    }
    profile.avg_pre_edit_calls_cold = pre_edit[0] as f32 / counts[0].max(1) as f32;
    profile.avg_pre_edit_calls_cold_without_hints =
        (baseline_turns > 0).then(|| baseline_calls as f32 / baseline_turns as f32);
    profile.avg_pre_edit_calls_warm = pre_edit[1] as f32 / counts[1].max(1) as f32;
    profile.unused_read_pct =
        100.0 * profile.unused_reads as f32 / profile.unique_reads.max(1) as f32;
    profile.chunk_hunted_files = by_frequency(chunk_reads);
    profile.top_opening_commands = by_frequency(openings).into_iter().take(10).collect();
    profile
}

fn by_frequency(counts: BTreeMap<String, usize>) -> Vec<(String, usize)> {
    let mut rows: Vec<_> = counts.into_iter().collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    rows
}

pub(crate) fn tool_command(call: &Value) -> &str {
    let input = &call["input"];
    let title = call["title"].as_str().unwrap_or("");
    let command = input["cmd"]
        .as_str()
        .or_else(|| input["command"].as_str())
        .unwrap_or(title);
    let name = command
        .split_whitespace()
        .next()
        .unwrap_or("")
        .rsplit('/')
        .next()
        .unwrap_or("");
    match name {
        "rg" | "grep" | "git" | "cat" | "ls" | "sed" | "head" | "tail" | "nl" | "find"
        | "apply_patch" | "read_file" | "view_file" | "write_file" | "edit_file" | "replace" => {
            name
        }
        _ => match call["kind"].as_str() {
            Some("read") => "read",
            Some("search") => "search",
            Some("edit") => "edit",
            _ => "other",
        },
    }
}

pub(crate) fn shell_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        if quote == Some(c) {
            quote = None;
        } else if c == '\\' && quote != Some('\'') {
            word.extend(chars.next());
        } else if quote.is_some() {
            word.push(c);
        } else if matches!(c, '\'' | '"') {
            quote = Some(c);
        } else if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '>' | '<') {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            if !c.is_whitespace() || c == '\n' {
                words.push(c.to_string());
            }
        } else {
            word.push(c);
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

fn sed_range(script: &str) -> Option<LineRange> {
    let script = script.strip_suffix('p')?;
    let (start, end) = script.split_once(',').unwrap_or((script, script));
    LineRange::new(start.parse().ok()?, end.parse().ok()?)
}

fn shell_reads(words: &[String]) -> Vec<(&str, Option<LineRange>)> {
    let mut hits: Vec<(&str, Option<LineRange>)> = Vec::new();
    let mut pos = 0;
    let mut previous_pipe = false;
    let mut previous_nl_start = None;
    while pos < words.len() {
        let start = pos;
        while pos < words.len() && !matches!(words[pos].as_str(), ";" | "|" | "&" | "\n") {
            pos += 1;
        }
        let pipe = words.get(pos).is_some_and(|word| word == "|");
        let segment = &words[start..pos];
        pos += 1;
        let mut nl_start = None;
        if let Some((command, args)) = segment.split_first() {
            let command = command.rsplit('/').next().unwrap_or(command);
            let args = &args[..args
                .iter()
                .position(|arg| matches!(arg.as_str(), ">" | "<"))
                .unwrap_or(args.len())];
            match command {
                "cat" | "nl" | "head" | "tail" => {
                    if command == "nl" {
                        nl_start = Some(hits.len());
                    }
                    let mut args = args.iter().peekable();
                    let mut range = None;
                    let mut options = true;
                    while let Some(arg) = args.next() {
                        if options && arg == "--" {
                            options = false;
                        } else if options && arg.starts_with('-') {
                            if arg == "-n" || arg == "--lines" || (command == "nl" && arg == "-b") {
                                if let Some(value) = args.next().and_then(|n| n.parse().ok()) {
                                    if command == "head" {
                                        range = LineRange::new(1, value);
                                    }
                                }
                            } else if command == "head" {
                                let count = arg
                                    .strip_prefix("--lines=")
                                    .or_else(|| arg.strip_prefix("-n"))
                                    .unwrap_or(&arg[1..]);
                                range = count.parse().ok().and_then(|n| LineRange::new(1, n));
                            }
                        } else {
                            hits.push((arg, range));
                        }
                    }
                }
                "sed" if args.iter().any(|arg| arg == "-n") => {
                    let mut args = args
                        .iter()
                        .filter(|arg| !matches!(arg.as_str(), "-n" | "-e" | "--"));
                    if let Some(range) = args.next().and_then(|script| sed_range(script)) {
                        let before = hits.len();
                        hits.extend(args.map(|path| (path.as_str(), Some(range))));
                        if hits.len() == before && previous_pipe {
                            if let Some(start) = previous_nl_start {
                                for (_, lines) in &mut hits[start..] {
                                    *lines = Some(range);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        previous_pipe = pipe;
        previous_nl_start = nl_start;
    }
    hits
}

impl RepoAnalysisView<'_> {
    pub fn build_working_set_card(
        &self,
        query: &PromptQuery,
        working_set: &ThreadWorkingSet,
        cfg: &EntryPointsConfig,
    ) -> EntryPointPlan {
        if !cfg.enabled || !cfg.include_thread_working_set || working_set.files.is_empty() {
            return self.build_pointer_card(query, cfg);
        }
        let started = std::time::Instant::now();
        let paths: HashSet<_> = working_set.files.iter().map(|f| f.path.as_str()).collect();
        let working_files: Vec<_> = self
            .files
            .iter()
            .filter(|f| paths.contains(f.path.as_str()))
            .collect();
        let mut distinctive = 0.0;
        let mut missing = 0.0;
        let mut shifted = PromptQuery::default();
        // A shift requires at least half of the distinctive query mass to be unseen here,
        // or a verified path outside the working set.
        for (term, weight) in &query.terms {
            let df = self.document_frequency(term) as usize;
            if df > (self.files.len() / 4).max(1) {
                continue;
            }
            let mass = self.term_idf(term) * weight;
            distinctive += mass;
            if !working_files.iter().any(|f| {
                f.term_freqs.contains_key(term)
                    || f.test_term_freqs.contains_key(term)
                    || f.path_tokens.contains(term)
            }) {
                missing += mass;
                shifted.terms.insert(term.clone(), *weight);
            }
        }
        shifted.anchors = query
            .anchors
            .iter()
            .filter(|a| !paths.contains(a.path.as_str()))
            .cloned()
            .collect();
        let mut additions = Vec::new();
        if cfg.max_files > 1
            && (!shifted.anchors.is_empty() || (missing > 0.0 && missing * 2.0 >= distinctive))
        {
            additions.extend(
                self.rank(&shifted, cfg)
                    .into_iter()
                    .filter(|candidate| !paths.contains(candidate.path.as_str()))
                    .take(2.min(cfg.max_files - 1)),
            );
        }
        let mut rows: Vec<_> = working_set
            .files
            .iter()
            .take(cfg.max_files - additions.len())
            .map(|file| CardRow {
                path: file.path.clone(),
                label: format!("- {} [{}]", inline_code(&file.path), file.source.label()),
                details: file
                    .ranges
                    .iter()
                    .take(cfg.max_symbols_per_file)
                    .map(ToString::to_string)
                    .collect(),
            })
            .collect();
        rows.extend(
            additions
                .iter()
                .map(|candidate| candidate_row(candidate, query, cfg)),
        );
        render_card(
            EntryPointMode::ThreadWorkingSet,
            "## Thread Working Set (prior turns in this thread)",
            rows,
            Vec::new(),
            cfg.max_chars,
            started,
        )
    }
}
