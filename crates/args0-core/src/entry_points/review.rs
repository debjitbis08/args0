//! Strategy-specific reviewer hint cards (P1 independent review).
//!
//! Strategies only change the optional hint card. They never alter the live
//! diff, task constraints or checks, and never use worker history.

use std::time::Instant;

use crate::config::EntryPointsConfig;
use crate::models::ReviewStrategy;

use super::{
    bare_symbol_name, build_review_card, inline_code, render_card, review_rows, EntryPointMode,
    EntryPointPlan, ImpactResult, ImpactRow, PromptQuery, RelationKind, ReviewEntryFile,
};

const MAX_IDENTIFIERS: usize = 12;

const INDEPENDENT_CARD: &str = "## Independent Review\n\
No suggested entry points or investigation order by design. Derive your own plan \
from the task, explicit references and the live diff.";

const IMPACT_QUESTIONS: [&str; 4] = [
    "- Which unchanged callers, implementors or deserializers depend on these?",
    "- Do configuration defaults, serialized formats or migrations still agree?",
    "- Which tests cover the old behaviour, and do they still hold?",
    "- What else must change if these contracts change?",
];

/// Render the reviewer card for `strategy`. `impact_summary` adds one bounded
/// line of changed identifiers to a correctness card (lone reviewers only).
pub fn build_strategy_review_card(
    files: Vec<ReviewEntryFile>,
    query: &PromptQuery,
    cfg: &EntryPointsConfig,
    strategy: ReviewStrategy,
    impact_summary: bool,
    impact: Option<&ImpactResult>,
) -> EntryPointPlan {
    let started = Instant::now();
    match strategy {
        ReviewStrategy::Current => build_review_card(files, query, cfg),
        ReviewStrategy::Independent => fixed_card(INDEPENDENT_CARD, cfg, started),
        ReviewStrategy::Impact => {
            let names = changed_identifiers(&files);
            if let Some(result) = impact.filter(|r| !r.rows.is_empty()) {
                return consumer_card(&names, result, cfg, started);
            }
            let mut plan = impact_card(&names, cfg, started);
            let line = "\nConsumer locations: none found in index";
            if impact.is_some()
                && !plan.markdown.is_empty()
                && plan.markdown.chars().count() + line.len() <= cfg.max_chars
            {
                plan.markdown.push_str(line);
            }
            plan
        }
        ReviewStrategy::Correctness => {
            let identifiers = changed_identifiers(&files);
            let removed: Vec<Vec<String>> = files
                .iter()
                .map(|file| file.removed_symbols.clone())
                .collect();
            let mut rows = review_rows(files, query, cfg);
            for (row, removed) in rows.iter_mut().zip(removed) {
                let names: Vec<_> = removed
                    .iter()
                    .take(cfg.max_symbols_per_file)
                    .map(|name| inline_code(name))
                    .collect();
                if !names.is_empty() {
                    // Prepend so budget trimming drops changed-symbol details first.
                    row.details
                        .insert(0, format!("removed {}", names.join(" ")));
                }
            }
            let mut plan = render_card(
                EntryPointMode::ReviewerDiff,
                "## Review Entry Points (correctness: changed contracts, error paths, deleted behaviour)",
                rows,
                Vec::new(),
                cfg.max_chars,
                started,
            );
            if impact_summary && plan.mode != EntryPointMode::Abstained && !identifiers.is_empty() {
                let (prefix, mut names): (_, Vec<_>) = match impact.filter(|r| !r.rows.is_empty()) {
                    Some(result) => (
                        "Also check unchanged consumers:",
                        result
                            .rows
                            .iter()
                            .take(2)
                            .map(|r| {
                                format!(
                                    "{} L{} ({})",
                                    inline_code(&r.path),
                                    r.line,
                                    inline_code(&r.symbol)
                                )
                            })
                            .collect(),
                    ),
                    None => (
                        "Also check unchanged consumers of:",
                        identifiers.iter().map(|n| inline_code(n)).collect(),
                    ),
                };
                while !names.is_empty() {
                    let line = format!("\n{prefix} {}", names.join(", "));
                    if plan.markdown.chars().count() + line.chars().count() <= cfg.max_chars {
                        plan.markdown.push_str(&line);
                        break;
                    }
                    names.pop();
                }
            }
            plan
        }
    }
}

/// Changed and removed declaration names, deduplicated in file order.
fn changed_identifiers(files: &[ReviewEntryFile]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for file in files {
        let names = file
            .symbols
            .iter()
            .filter(|symbol| !symbol.is_test)
            .map(|symbol| symbol.name.as_str())
            .chain(file.removed_symbols.iter().map(String::as_str));
        for name in names {
            if out.len() == MAX_IDENTIFIERS {
                return out;
            }
            if !out.iter().any(|seen| seen == name) {
                out.push(name.to_owned());
            }
        }
    }
    out
}

/// Fallback when no consumer locations are available.
fn impact_card(
    identifiers: &[String],
    cfg: &EntryPointsConfig,
    started: Instant,
) -> EntryPointPlan {
    let mut names: Vec<_> = identifiers.iter().map(|n| inline_code(n)).collect();
    let mut questions = IMPACT_QUESTIONS.len();
    loop {
        let mut markdown = String::from("## Review Focus (impact)");
        if !names.is_empty() {
            markdown.push_str("\nChanged identifiers: ");
            markdown.push_str(&names.join(", "));
        }
        for question in &IMPACT_QUESTIONS[..questions] {
            markdown.push('\n');
            markdown.push_str(question);
        }
        if markdown.chars().count() <= cfg.max_chars {
            return EntryPointPlan {
                mode: EntryPointMode::ReviewerDiff,
                markdown,
                predicted_files: Vec::new(),
                build_ms: started.elapsed().as_millis() as u64,
            };
        }
        if names.pop().is_none() {
            if questions == 0 {
                return abstained(started);
            }
            questions -= 1;
        }
    }
}

fn fixed_card(text: &str, cfg: &EntryPointsConfig, started: Instant) -> EntryPointPlan {
    if text.chars().count() > cfg.max_chars {
        return abstained(started);
    }
    EntryPointPlan {
        mode: EntryPointMode::ReviewerDiff,
        markdown: text.to_owned(),
        predicted_files: Vec::new(),
        build_ms: started.elapsed().as_millis() as u64,
    }
}

fn abstained(started: Instant) -> EntryPointPlan {
    EntryPointPlan {
        mode: EntryPointMode::Abstained,
        markdown: String::new(),
        predicted_files: Vec::new(),
        build_ms: started.elapsed().as_millis() as u64,
    }
}

fn relation_row(row: &ImpactRow) -> String {
    let name = inline_code(&row.symbol);
    let evidence = match row.kind {
        RelationKind::Import => format!("import of {name}"),
        RelationKind::TestReference => format!("test reference to {name}"),
        RelationKind::Lexical => format!("mention of {name} (lexical)"),
        RelationKind::Definition => unreachable!("impact excludes definitions"),
    };
    format!("- {} L{} — {evidence}", inline_code(&row.path), row.line)
}

fn consumer_card(
    names: &[String],
    result: &ImpactResult,
    cfg: &EntryPointsConfig,
    started: Instant,
) -> EntryPointPlan {
    let mut identifiers = Vec::new();
    for name in names.iter().filter_map(|n| bare_symbol_name(n)) {
        let code = inline_code(name);
        if !identifiers.contains(&code) {
            identifiers.push(code);
        }
    }
    let mut limits: Vec<_> = result
        .ambiguous
        .iter()
        .map(|n| format!("{} defined in several files", inline_code(n)))
        .collect();
    limits.extend(
        result
            .overflowed
            .iter()
            .map(|n| format!("{} too common to list fully", inline_code(n))),
    );
    if !result.complete {
        limits.push("index incomplete".into());
    }
    let mut questions = IMPACT_QUESTIONS.len();
    let mut rows = result.rows.len();
    let mut compact = false;
    loop {
        let mut lines = vec!["## Review Focus (impact)".to_owned()];
        if !identifiers.is_empty() {
            lines.push(format!("Changed identifiers: {}", identifiers.join(", ")));
        }
        if !compact {
            lines.push("Possible unchanged consumers (one hop, unverified):".into());
        }
        lines.extend(result.rows[..rows].iter().map(relation_row));
        let omitted = result.omitted + result.rows.len() - rows;
        if omitted > 0 && !compact {
            lines.push(format!("(+{omitted} more)"));
        }
        if !limits.is_empty() {
            lines.push(format!("Limits: {}", limits.join("; ")));
        }
        lines.extend(IMPACT_QUESTIONS[..questions].iter().map(|s| s.to_string()));
        let markdown = lines.join("\n");
        if markdown.chars().count() <= cfg.max_chars {
            let mut plan = fixed_card(&markdown, cfg, started);
            for row in &result.rows[..rows] {
                if !plan.predicted_files.contains(&row.path) {
                    plan.predicted_files.push(row.path.clone());
                }
            }
            return plan;
        }
        if questions > 1 {
            questions -= 1;
        } else if identifiers.pop().is_some() {
            continue;
        } else if rows > 1 {
            rows -= 1;
        } else if !limits.is_empty() {
            limits.clear();
        } else if questions > 0 {
            questions -= 1;
        } else if !compact {
            compact = true;
        } else {
            return abstained(started);
        }
    }
}

/// Preserve every anchor and give related rows priority over trailing commits.
pub fn append_relation_rows(
    mut plan: EntryPointPlan,
    result: &ImpactResult,
    cfg: &EntryPointsConfig,
) -> EntryPointPlan {
    if !cfg.include_relation_rows
        || !matches!(
            plan.mode,
            EntryPointMode::Turn0Index | EntryPointMode::ThreadWorkingSet
        )
    {
        return plan;
    }
    const COMMITS: &str = "\nRecent related commits:\n";
    let (anchors, commits) = plan
        .markdown
        .split_once(COMMITS)
        .unwrap_or((&plan.markdown, ""));
    let mut text = format!("{anchors}\nRelated (one hop, unverified):");
    let mut remaining = cfg.max_chars.saturating_sub(text.chars().count());
    let mut added = false;
    for row in &result.rows {
        let line = format!("\n{}", relation_row(row));
        let len = line.chars().count();
        if len > remaining {
            break;
        }
        remaining -= len;
        text.push_str(&line);
        added = true;
        if !plan.predicted_files.contains(&row.path) {
            plan.predicted_files.push(row.path.clone());
        }
    }
    if added {
        for (i, commit) in commits.lines().enumerate() {
            let prefix = if i == 0 { COMMITS } else { "\n" };
            let len = prefix.len() + commit.chars().count();
            if len > remaining {
                break;
            }
            remaining -= len;
            text.push_str(prefix);
            text.push_str(commit);
        }
        plan.markdown = text;
    }
    plan
}
