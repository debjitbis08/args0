use crate::models::{
    MessageKind, ReviewCheckResult, ReviewFinding, Verdict, VerdictKind, VerdictSchema,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExtractedLedgerEntry {
    pub kind: MessageKind,
    pub title: Option<String>,
    pub content: String,
    pub tags: Vec<String>,
    pub refs: Vec<i64>,
    pub meta: HashMap<String, Value>,
}

/// Parses a verdict kind string (case-insensitive, tolerant of formatting punctuation).
pub fn parse_verdict_kind(raw: &str) -> Option<VerdictKind> {
    let cleaned = raw
        .trim()
        .trim_matches(|c: char| {
            matches!(
                c,
                '`' | '\'' | '"' | '*' | '_' | '.' | ',' | ':' | ';' | '[' | ']' | '(' | ')'
            )
        })
        .trim()
        .to_ascii_lowercase();

    let normalized = cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('_', "-");

    match normalized.as_str() {
        "confirmed" | "confirm" | "pass" | "passed" => Some(VerdictKind::Confirmed),
        "artifact" | "false-positive" | "false positive" => Some(VerdictKind::Artifact),
        "needs-this-null" | "needs this null" | "needs-null" | "needs null" => {
            Some(VerdictKind::NeedsThisNull)
        }
        "inconclusive" | "unknown" | "uncertain" => Some(VerdictKind::Inconclusive),
        "approve" | "approved" | "lgtm" | "ship" | "ship-it" | "ship it" => {
            Some(VerdictKind::Approve)
        }
        "request-changes"
        | "request changes"
        | "changes-requested"
        | "changes requested"
        | "reject"
        | "rejected"
        | "block"
        | "blocked" => Some(VerdictKind::RequestChanges),
        "needs-tests" | "needs tests" | "missing-tests" | "missing tests" => {
            Some(VerdictKind::NeedsTests)
        }
        "comment" | "comments" | "note" | "advisory" => Some(VerdictKind::Comment),
        _ => None,
    }
}

/// Extracts a structured verdict from agent output.
///
/// Precedence:
/// 1. Last valid fenced `args0-verdict` or `verdict` JSON block.
/// 2. Last valid fenced `json` or untagged block containing a `"verdict"` field.
/// 3. Markdown/key-value fallback (`Verdict: ...` / `## Verdict`).
pub fn extract_verdict(text: &str) -> Option<Verdict> {
    let blocks = extract_fenced_blocks(text);

    // Pass 1: explicit verdict-tagged fence.
    let mut best: Option<Verdict> = None;
    for b in &blocks {
        if matches!(b.tag.as_str(), "args0-verdict" | "verdict") {
            if let Some(v) = parse_verdict_json(&b.body) {
                best = Some(v);
            }
        }
    }
    if best.is_some() {
        return best;
    }

    // Pass 2: generic json / untagged fence with a valid verdict field.
    for b in &blocks {
        if matches!(b.tag.as_str(), "json" | "") {
            if let Some(v) = parse_verdict_json(&b.body) {
                best = Some(v);
            }
        }
    }
    if best.is_some() {
        return best;
    }

    // Pass 3: markdown / key-value fallback.
    parse_markdown_verdict(text)
}

/// Extracts only explicitly fenced `args0-verdict` / `verdict` blocks (used when `want_verdict == false`).
pub fn extract_explicit_verdict(text: &str) -> Option<Verdict> {
    let blocks = extract_fenced_blocks(text);
    let mut best: Option<Verdict> = None;
    for b in &blocks {
        if matches!(b.tag.as_str(), "args0-verdict" | "verdict") {
            if let Some(v) = parse_verdict_json(&b.body) {
                best = Some(v);
            }
        }
    }
    best
}

/// Extracts optional fenced `args0-record`, `args0-citation`, and `args0-knowledge` JSON blocks.
pub fn extract_ledger_entries(text: &str) -> Vec<ExtractedLedgerEntry> {
    let mut out = Vec::new();
    for b in extract_fenced_blocks(text) {
        let kind = match b.tag.as_str() {
            "args0-record" => MessageKind::Record,
            "args0-citation" => MessageKind::Citation,
            "args0-knowledge" => MessageKind::Knowledge,
            _ => continue,
        };
        let Some(val) = parse_lenient_json(&b.body) else {
            continue;
        };
        match val {
            Value::Object(map) => {
                if let Some(entry) = ledger_entry_from_object(kind, map) {
                    out.push(entry);
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    if let Value::Object(map) = item {
                        if let Some(entry) = ledger_entry_from_object(kind.clone(), map) {
                            out.push(entry);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[derive(Debug, Clone)]
pub(crate) struct FencedBlock {
    pub(crate) tag: String,
    pub(crate) body: String,
}

fn match_fence_open(line: &str) -> Option<(u8, usize, String)> {
    let trimmed_start = line.trim_start();
    let ch = *trimmed_start.as_bytes().first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = trimmed_start.bytes().take_while(|&b| b == ch).count();
    if len < 3 {
        return None;
    }
    let info = trimmed_start[len..].trim();
    if ch == b'`' && info.contains('`') {
        return None;
    }
    let tag = info
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    Some((ch, len, tag))
}

fn is_fence_close(line: &str, ch: u8, min_len: usize) -> bool {
    let trimmed_start = line.trim_start();
    let len = trimmed_start.bytes().take_while(|&b| b == ch).count();
    len >= min_len && trimmed_start[len..].trim().is_empty()
}

fn find_inline_args0_fence_split(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim_end();
    if trimmed.is_empty() || match_fence_open(trimmed).is_some() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    for tag in [
        "args0-question",
        "args0-verdict",
        "args0-delegate",
        "args0-record",
        "args0-citation",
        "args0-knowledge",
    ] {
        if !lower.ends_with(tag) {
            continue;
        }
        let tag_start = trimmed.len() - tag.len();
        let before_tag = &trimmed[..tag_start];
        let fence_char = before_tag.bytes().rev().next()?;
        if fence_char != b'`' && fence_char != b'~' {
            continue;
        }
        let fence_count = before_tag
            .bytes()
            .rev()
            .take_while(|&b| b == fence_char)
            .count();
        if fence_count < 3 {
            continue;
        }
        let fence_start = tag_start - fence_count;
        let prefix = trimmed[..fence_start].trim_end();
        if prefix.is_empty() {
            continue;
        }
        return Some((prefix, &trimmed[fence_start..]));
    }
    None
}

fn split_inline_args0_openers(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut active: Option<(u8, usize)> = None;
    for line in text.lines() {
        if let Some((ch, len)) = active {
            out.push(line.to_string());
            if is_fence_close(line, ch, len) {
                active = None;
            }
            continue;
        }
        if let Some((prefix, fence_line)) = find_inline_args0_fence_split(line) {
            out.push(prefix.to_string());
            out.push(fence_line.to_string());
            if let Some((ch, len, _)) = match_fence_open(fence_line) {
                active = Some((ch, len));
            }
            continue;
        }
        out.push(line.to_string());
        if let Some((ch, len, _)) = match_fence_open(line) {
            active = Some((ch, len));
        }
    }
    out
}

pub(crate) fn extract_fenced_blocks(text: &str) -> Vec<FencedBlock> {
    let mut blocks = Vec::new();
    let mut active: Option<(String, u8, usize)> = None;
    let mut buf: Vec<String> = Vec::new();

    for line in split_inline_args0_openers(text) {
        if let Some((ref tag, ch, fence_len)) = active {
            if is_fence_close(&line, ch, fence_len) {
                blocks.push(FencedBlock {
                    tag: tag.clone(),
                    body: buf.join("\n"),
                });
                active = None;
                buf.clear();
                continue;
            }
            buf.push(line);
        } else if let Some((ch, len, tag)) = match_fence_open(&line) {
            active = Some((tag, ch, len));
            buf.clear();
        }
    }

    if let Some((tag, _, _)) = active {
        if tag.starts_with("args0-") || tag == "question" {
            blocks.push(FencedBlock {
                tag,
                body: buf.join("\n"),
            });
        }
    }

    blocks
}

pub(crate) fn strip_json_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    while i < bytes.len() {
        let ch = input[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();

        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += ch_len;
            continue;
        }

        if ch == '"' {
            in_string = true;
            out.push(ch);
            i += ch_len;
            continue;
        }

        // Skip `//` line comments outside strings
        if ch == '/' && input[i + ch_len..].starts_with('/') {
            i += ch_len + 1;
            while i < bytes.len() {
                let c = input[i..].chars().next().unwrap();
                let cl = c.len_utf8();
                i += cl;
                if c == '\n' {
                    out.push('\n');
                    break;
                }
            }
            continue;
        }

        // Omit trailing commas before `}` or `]`
        if ch == ',' {
            let mut j = i + ch_len;
            while j < bytes.len() {
                let next_c = input[j..].chars().next().unwrap();
                if next_c.is_whitespace() {
                    j += next_c.len_utf8();
                    continue;
                }
                if next_c == '/' && input[j + 1..].starts_with('/') {
                    j += 2;
                    while j < bytes.len() {
                        let lc = input[j..].chars().next().unwrap();
                        j += lc.len_utf8();
                        if lc == '\n' {
                            break;
                        }
                    }
                    continue;
                }
                break;
            }
            if j < bytes.len() {
                let next_non_ws = input[j..].chars().next().unwrap();
                if next_non_ws == '}' || next_non_ws == ']' {
                    i += ch_len;
                    continue;
                }
            }
        }

        out.push(ch);
        i += ch_len;
    }

    out
}

pub(crate) fn parse_lenient_json(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let try_variants = |s: &str| -> Option<Value> {
        if let Ok(val) = serde_json::from_str::<Value>(s) {
            return Some(val);
        }
        let cleaned = strip_json_trailing_commas(s);
        if let Ok(val) = serde_json::from_str::<Value>(&cleaned) {
            return Some(val);
        }
        None
    };

    if let Some(val) = try_variants(trimmed) {
        return Some(val);
    }

    // Try extracting outer `{...}` or `[...]` slice in case of stray comments/text.
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if start < end {
            if let Some(val) = try_variants(&trimmed[start..=end]) {
                return Some(val);
            }
        }
    }
    if let (Some(start), Some(end)) = (trimmed.find('['), trimmed.rfind(']')) {
        if start < end {
            if let Some(val) = try_variants(&trimmed[start..=end]) {
                return Some(val);
            }
        }
    }
    None
}

pub(crate) fn json_value_to_text(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::String(s) => s.trim().to_string(),
        Value::Array(items) => items
            .iter()
            .map(json_value_to_text)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("; "),
        other => other.to_string(),
    }
}

fn parse_verdict_schema(raw: &str) -> Option<VerdictSchema> {
    let norm = raw.trim().to_ascii_lowercase().replace('_', "-");
    match norm.as_str() {
        "research" => Some(VerdictSchema::Research),
        "code-review" | "codereview" | "code review" | "review" => Some(VerdictSchema::CodeReview),
        _ => None,
    }
}

fn parse_checks_run(val: Option<&Value>) -> Vec<ReviewCheckResult> {
    let Some(Value::Array(arr)) = val else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        match item {
            Value::String(s) => {
                let name = s.trim();
                if !name.is_empty() {
                    out.push(ReviewCheckResult {
                        name: name.to_string(),
                        status: "info".into(),
                        detail: String::new(),
                    });
                }
            }
            Value::Object(map) => {
                let name = map
                    .get("name")
                    .or_else(|| map.get("command"))
                    .or_else(|| map.get("check"))
                    .map(json_value_to_text)
                    .unwrap_or_default();
                let status = map
                    .get("status")
                    .or_else(|| map.get("result"))
                    .map(json_value_to_text)
                    .unwrap_or_else(|| "info".into());
                let detail = map
                    .get("detail")
                    .or_else(|| map.get("output"))
                    .or_else(|| map.get("notes"))
                    .map(json_value_to_text)
                    .unwrap_or_default();
                if !name.is_empty() || !detail.is_empty() {
                    out.push(ReviewCheckResult {
                        name: if name.is_empty() {
                            "check".into()
                        } else {
                            name
                        },
                        status: status.to_ascii_lowercase(),
                        detail,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

fn parse_findings(val: Option<&Value>) -> Vec<ReviewFinding> {
    let Some(Value::Array(arr)) = val else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        match item {
            Value::String(s) => {
                let msg = s.trim();
                if !msg.is_empty() {
                    out.push(ReviewFinding {
                        severity: "major".into(),
                        file: None,
                        line: None,
                        message: msg.to_string(),
                    });
                }
            }
            Value::Object(map) => {
                let severity = map
                    .get("severity")
                    .or_else(|| map.get("level"))
                    .map(json_value_to_text)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_else(|| "major".into());
                let file = map
                    .get("file")
                    .or_else(|| map.get("path"))
                    .map(json_value_to_text)
                    .filter(|s| !s.is_empty());
                let line = map.get("line").and_then(|v| {
                    v.as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u32>().ok()))
                });
                let message = map
                    .get("message")
                    .or_else(|| map.get("description"))
                    .or_else(|| map.get("summary"))
                    .or_else(|| map.get("detail"))
                    .map(json_value_to_text)
                    .unwrap_or_default();
                if !message.is_empty() {
                    out.push(ReviewFinding {
                        severity,
                        file,
                        line,
                        message,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

fn parse_verdict_json(raw: &str) -> Option<Verdict> {
    let val = parse_lenient_json(raw)?;
    let obj = val.as_object()?;
    let kind_raw = obj.get("verdict")?.as_str()?;
    let verdict = parse_verdict_kind(kind_raw)?;
    let explicit_schema = obj
        .get("schema")
        .and_then(Value::as_str)
        .and_then(parse_verdict_schema);
    let null_test = obj
        .get("null_test")
        .or_else(|| obj.get("nullTest"))
        .map(json_value_to_text)
        .unwrap_or_default();
    let null_result = obj
        .get("null_result")
        .or_else(|| obj.get("nullResult"))
        .map(json_value_to_text)
        .unwrap_or_default();
    let evidence = obj
        .get("evidence")
        .map(json_value_to_text)
        .unwrap_or_default();
    let reasoning = obj
        .get("reasoning")
        .or_else(|| obj.get("reason"))
        .map(json_value_to_text)
        .unwrap_or_default();
    let summary = obj
        .get("summary")
        .map(json_value_to_text)
        .unwrap_or_default();
    let risks = obj
        .get("risks")
        .or_else(|| obj.get("risk"))
        .map(json_value_to_text)
        .unwrap_or_default();
    let checks_run = parse_checks_run(obj.get("checks_run").or_else(|| obj.get("checksRun")));
    let findings = parse_findings(obj.get("findings"));

    let inferred_schema = explicit_schema.or_else(|| {
        if verdict.is_code_review()
            || !summary.is_empty()
            || !findings.is_empty()
            || !checks_run.is_empty()
            || !risks.is_empty()
        {
            Some(VerdictSchema::CodeReview)
        } else {
            None
        }
    });

    Some(Verdict {
        verdict,
        schema: inferred_schema,
        null_test,
        null_result,
        evidence,
        reasoning,
        summary,
        checks_run,
        findings,
        risks,
    })
}

fn parse_markdown_verdict(text: &str) -> Option<Verdict> {
    let lines: Vec<&str> = text.lines().collect();
    let mut verdict_idx: Option<usize> = None;
    let mut verdict_kind: Option<VerdictKind> = None;

    for (i, line) in lines.iter().enumerate() {
        let stripped = strip_md_prefix(line);
        if let Some((key, val)) = split_kv(stripped) {
            if key == "verdict" {
                if let Some(k) = parse_verdict_kind(val) {
                    verdict_idx = Some(i);
                    verdict_kind = Some(k);
                } else if val.is_empty() {
                    if let Some(next_line) = lines.get(i + 1) {
                        if let Some(k) = parse_verdict_kind(strip_md_prefix(next_line)) {
                            verdict_idx = Some(i + 1);
                            verdict_kind = Some(k);
                        }
                    }
                }
            }
        } else if is_verdict_heading(line) {
            for (j, next_line) in lines.iter().enumerate().skip(i + 1).take(3) {
                let candidate = strip_md_prefix(next_line);
                if candidate.is_empty() {
                    continue;
                }
                if let Some(k) = parse_verdict_kind(candidate) {
                    verdict_idx = Some(j);
                    verdict_kind = Some(k);
                }
                break;
            }
        }
    }

    let start = verdict_idx?;
    let kind = verdict_kind?;

    let mut null_test = String::new();
    let mut null_result = String::new();
    let mut evidence = String::new();
    let mut reasoning = String::new();
    let mut summary = String::new();
    let mut risks = String::new();
    let mut active_field: Option<&'static str> = None;

    for line in lines.iter().skip(start + 1) {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            break;
        }
        let stripped = strip_md_prefix(line);
        if let Some((key, val)) = split_kv(stripped) {
            let target = match key.as_str() {
                "null test" | "null_test" | "null-test" => Some("null_test"),
                "null result" | "null_result" | "null-result" => Some("null_result"),
                "evidence" => Some("evidence"),
                "reasoning" | "reason" | "rationale" => Some("reasoning"),
                "summary" => Some("summary"),
                "risks" | "risk" => Some("risks"),
                "verdict" => {
                    active_field = None;
                    None
                }
                _ => {
                    active_field = None;
                    None
                }
            };
            if let Some(field) = target {
                active_field = Some(field);
                let dst = match field {
                    "summary" => &mut summary,
                    "risks" => &mut risks,
                    _ => {
                        append_field_line(
                            field,
                            val,
                            &mut null_test,
                            &mut null_result,
                            &mut evidence,
                            &mut reasoning,
                        );
                        continue;
                    }
                };
                let t = val.trim();
                if !t.is_empty() {
                    if !dst.is_empty() {
                        dst.push(' ');
                    }
                    dst.push_str(t);
                }
            }
        } else if let Some(field) = active_field {
            if trimmed.starts_with('#') {
                active_field = None;
            } else if !trimmed.is_empty() {
                let dst = match field {
                    "summary" => &mut summary,
                    "risks" => &mut risks,
                    _ => {
                        append_field_line(
                            field,
                            trimmed,
                            &mut null_test,
                            &mut null_result,
                            &mut evidence,
                            &mut reasoning,
                        );
                        continue;
                    }
                };
                if !dst.is_empty() {
                    dst.push(' ');
                }
                dst.push_str(trimmed);
            }
        }
    }

    let schema = if kind.is_code_review() || !summary.is_empty() || !risks.is_empty() {
        Some(VerdictSchema::CodeReview)
    } else {
        None
    };

    Some(Verdict {
        verdict: kind,
        schema,
        null_test,
        null_result,
        evidence,
        reasoning,
        summary,
        checks_run: Vec::new(),
        findings: Vec::new(),
        risks,
    })
}

fn append_field_line(
    field: &str,
    text: &str,
    null_test: &mut String,
    null_result: &mut String,
    evidence: &mut String,
    reasoning: &mut String,
) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let dst = match field {
        "null_test" => null_test,
        "null_result" => null_result,
        "evidence" => evidence,
        "reasoning" => reasoning,
        _ => return,
    };
    if !dst.is_empty() {
        dst.push(' ');
    }
    dst.push_str(text);
}

fn strip_md_prefix(line: &str) -> &str {
    let mut s = line.trim();
    loop {
        if let Some(rest) = s
            .strip_prefix("- ")
            .or_else(|| s.strip_prefix("* "))
            .or_else(|| s.strip_prefix("> "))
        {
            s = rest.trim_start();
            continue;
        }
        break;
    }
    s.trim_start_matches('#').trim()
}

fn is_verdict_heading(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('#') && t.trim_start_matches('#').trim().eq_ignore_ascii_case("verdict")
}

fn split_kv(stripped: &str) -> Option<(String, &str)> {
    let colon_idx = stripped.find(':')?;
    let raw_key = &stripped[..colon_idx];
    let key = raw_key
        .trim()
        .trim_matches(|c: char| matches!(c, '*' | '_' | '`' | '[' | ']'))
        .trim()
        .to_ascii_lowercase();
    if key.is_empty() || key.len() > 32 {
        return None;
    }
    let val = stripped[colon_idx + 1..]
        .trim_start()
        .trim_start_matches('*')
        .trim_start_matches('_')
        .trim();
    Some((key, val))
}

fn ledger_entry_from_object(
    kind: MessageKind,
    mut map: serde_json::Map<String, Value>,
) -> Option<ExtractedLedgerEntry> {
    let title = map
        .remove("title")
        .map(|v| json_value_to_text(&v))
        .filter(|s| !s.is_empty());

    let mut content = String::new();
    for key in ["content", "summary", "claim", "takeaway", "body", "notes", "abstract"] {
        if let Some(val) = map.remove(key) {
            let text = json_value_to_text(&val);
            if content.is_empty() && !text.is_empty() {
                content = text;
            }
        }
    }

    let tags = match map.remove("tags") {
        Some(Value::Array(arr)) => {
            let mut out = Vec::new();
            for item in arr {
                let s = json_value_to_text(&item);
                if !s.is_empty() && !out.iter().any(|t: &String| t.eq_ignore_ascii_case(&s)) {
                    out.push(s);
                }
            }
            out
        }
        Some(Value::String(s)) => s
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(ToString::to_string)
            .collect(),
        _ => Vec::new(),
    };

    let refs = match map.remove("refs") {
        Some(Value::Array(arr)) => {
            let mut out = Vec::new();
            for item in arr {
                if let Some(n) = item.as_i64() {
                    if !out.contains(&n) {
                        out.push(n);
                    }
                } else if let Some(s) = item.as_str() {
                    if let Ok(n) = s.trim().trim_start_matches('#').parse::<i64>() {
                        if !out.contains(&n) {
                            out.push(n);
                        }
                    }
                }
            }
            out
        }
        _ => Vec::new(),
    };

    if content.is_empty() {
        let mut fallback_parts = Vec::new();
        if let Some(ref t) = title {
            fallback_parts.push(t.clone());
        }
        for key in ["authors", "year", "venue", "url", "doi", "arxiv"] {
            if let Some(v) = map.get(key) {
                let txt = json_value_to_text(v);
                if !txt.is_empty() {
                    fallback_parts.push(format!("{key}: {txt}"));
                }
            }
        }
        content = fallback_parts.join(" · ");
    }

    if content.trim().is_empty() {
        return None;
    }

    let meta: HashMap<String, Value> = map.into_iter().collect();
    Some(ExtractedLedgerEntry {
        kind,
        title,
        content,
        tags,
        refs,
        meta,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_verdict_kinds_flexibly() {
        assert_eq!(parse_verdict_kind("confirmed"), Some(VerdictKind::Confirmed));
        assert_eq!(parse_verdict_kind("`CONFIRMED`"), Some(VerdictKind::Confirmed));
        assert_eq!(parse_verdict_kind("**Artifact**"), Some(VerdictKind::Artifact));
        assert_eq!(
            parse_verdict_kind("needs_this_null"),
            Some(VerdictKind::NeedsThisNull)
        );
        assert_eq!(
            parse_verdict_kind("Needs This Null"),
            Some(VerdictKind::NeedsThisNull)
        );
        assert_eq!(
            parse_verdict_kind("Inconclusive."),
            Some(VerdictKind::Inconclusive)
        );
        assert_eq!(parse_verdict_kind("something-else"), None);
    }

    #[test]
    fn extracts_last_explicit_verdict_fence_over_earlier_json() {
        let text = r#"
Preliminary JSON:
```json
{"verdict": "inconclusive", "reasoning": "draft"}
```

Final verification:
```args0-verdict
{
  "verdict": "confirmed",
  "null_test": "label-permutation on seed 7",
  "null_result": "baseline accuracy drops from 0.91 to 0.50",
  "evidence": "unittest pass + 3 gate seeds",
  "reasoning": "Gain disappears under permutation null."
}
```
"#;
        let v = extract_verdict(text).unwrap();
        assert_eq!(v.verdict, VerdictKind::Confirmed);
        assert_eq!(v.null_test, "label-permutation on seed 7");
        assert!(v.evidence.contains("unittest"));
    }

    #[test]
    fn extracts_generic_json_and_markdown_fallbacks() {
        let json_only = r#"
Here is my review:
```json
{"verdict": "needs-this-null", "null_test": "seed shuffle", "null_result": "missing"}
```
"#;
        let v1 = extract_verdict(json_only).unwrap();
        assert_eq!(v1.verdict, VerdictKind::NeedsThisNull);
        assert_eq!(v1.null_test, "seed shuffle");
        assert!(extract_explicit_verdict(json_only).is_none());

        let md = r#"
## Review Notes
- **Verdict**: `artifact`
- **Null Test**: frozen random weights
- **Null Result**: scored 0.89 even with random weights
- **Evidence**: run #14 log
- **Reasoning**: Metric leaked target labels via feature index 0.
"#;
        let v2 = extract_verdict(md).unwrap();
        assert_eq!(v2.verdict, VerdictKind::Artifact);
        assert_eq!(v2.null_test, "frozen random weights");
        assert!(v2.reasoning.contains("leaked target labels"));

        assert!(extract_verdict("I need to find a verdict soon.").is_none());
    }

    #[test]
    fn extracts_record_citation_and_knowledge_blocks() {
        let text = r##"
Summary complete.

```args0-record
{
  "title": "Seed 42 Baseline Gate",
  "content": "Achieved 0.941 F1 after fixing normalization leak.",
  "tags": ["gate", "sri"],
  "refs": [12, "#14"],
  "run_seed": 42
}
```

```args0-citation
{
  "title": "Relational Core Paper",
  "authors": "Biswas et al.",
  "year": 2026,
  "venue": "NeurIPS",
  "url": "https://arxiv.org/abs/2601.00001",
  "tags": ["paper"]
}
```

```args0-knowledge
{
  "title": "Do not normalize across batch in eval",
  "claim": "Cross-batch statistics leak validation splits.",
  "confidence": "high"
}
```

```args0-record
not valid json {{{
```
"##;
        let entries = extract_ledger_entries(text);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].kind, MessageKind::Record);
        assert_eq!(entries[0].title.as_deref(), Some("Seed 42 Baseline Gate"));
        assert_eq!(entries[0].refs, vec![12, 14]);
        assert_eq!(entries[0].tags, vec!["gate", "sri"]);
        assert_eq!(
            entries[0].meta.get("run_seed").and_then(Value::as_i64),
            Some(42)
        );

        assert_eq!(entries[1].kind, MessageKind::Citation);
        assert!(entries[1].content.contains("Relational Core Paper"));
        assert_eq!(
            entries[1].meta.get("venue").and_then(Value::as_str),
            Some("NeurIPS")
        );

        assert_eq!(entries[2].kind, MessageKind::Knowledge);
        assert_eq!(
            entries[2].content,
            "Cross-batch statistics leak validation splits."
        );
    }

    #[test]
    fn parses_code_review_verdict_json_and_markdown() {
        assert_eq!(parse_verdict_kind("approve"), Some(VerdictKind::Approve));
        assert_eq!(parse_verdict_kind("`LGTM`"), Some(VerdictKind::Approve));
        assert_eq!(
            parse_verdict_kind("request_changes"),
            Some(VerdictKind::RequestChanges)
        );
        assert_eq!(
            parse_verdict_kind("needs tests"),
            Some(VerdictKind::NeedsTests)
        );
        assert_eq!(parse_verdict_kind("comment"), Some(VerdictKind::Comment));

        let text = r#"
Review complete.

```args0-verdict
{
  "schema": "code-review",
  "verdict": "request-changes",
  "summary": "Found an unhandled path traversal edge case.",
  "checks_run": [
    { "name": "cargo test", "status": "pass", "detail": "42 passed" },
    { "name": "web build", "status": "fail", "detail": "TS2322" }
  ],
  "findings": [
    {
      "severity": "blocking",
      "file": "crates/args0-server/src/api.rs",
      "line": 412,
      "message": "Validate relative path before reading."
    }
  ],
  "risks": "Existing absolute paths are unaffected."
}
```
"#;
        let v = extract_verdict(text).unwrap();
        assert_eq!(v.verdict, VerdictKind::RequestChanges);
        assert_eq!(v.effective_schema(), VerdictSchema::CodeReview);
        assert!(!v.verdict.is_passing());
        assert_eq!(v.summary, "Found an unhandled path traversal edge case.");
        assert_eq!(v.checks_run.len(), 2);
        assert_eq!(v.checks_run[0].status, "pass");
        assert_eq!(v.findings.len(), 1);
        assert_eq!(v.findings[0].severity, "blocking");
        assert_eq!(
            v.findings[0].file.as_deref(),
            Some("crates/args0-server/src/api.rs")
        );
        assert_eq!(v.findings[0].line, Some(412));

        let md = r#"
## Verdict
approve
- **Summary**: Clean implementation and solid tests.
- **Risks**: Low.
"#;
        let v2 = extract_verdict(md).unwrap();
        assert_eq!(v2.verdict, VerdictKind::Approve);
        assert!(v2.verdict.is_passing());
        assert_eq!(v2.effective_schema(), VerdictSchema::CodeReview);
        assert_eq!(v2.summary, "Clean implementation and solid tests.");
        assert_eq!(v2.risks, "Low.");
    }
}
