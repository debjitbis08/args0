use crate::models::SessionMode;
use crate::parser::parse_tokens;
use crate::verdict::{
    extract_fenced_blocks, json_value_to_text, parse_lenient_json, strip_json_trailing_commas,
};
use crate::models::ModelTier;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub recommended: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuestionPrompt {
    #[serde(default)]
    pub id: String,
    pub question: String,
    #[serde(default)]
    pub context: Option<String>,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default = "default_true")]
    pub allow_other: bool,
    #[serde(default)]
    pub other_placeholder: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum QuestionResponse {
    Answered {
        #[serde(default)]
        selected_ids: Vec<String>,
        #[serde(default)]
        selected_labels: Vec<String>,
        #[serde(default)]
        other_text: Option<String>,
    },
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QaInteractionRecord {
    pub request_id: String,
    pub source: String,
    pub prompt: QuestionPrompt,
    pub response: QuestionResponse,
    pub answered_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DelegationProposal {
    pub target_role: String,
    pub instruction: String,
    #[serde(default)]
    pub refs: Vec<i64>,
    #[serde(default)]
    pub mode: Option<SessionMode>,
    #[serde(default)]
    pub runner_node: Option<String>,
    #[serde(default)]
    pub tier: Option<ModelTier>,
    #[serde(default)]
    pub binding_id: Option<String>,
    #[serde(default)]
    pub await_result: bool,
    #[serde(default)]
    pub reason: Option<String>,
    /// Optional repo-relative glob paths this delegated slice is authorized to modify concurrently in a shared thread worktree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write_paths: Vec<String>,
    /// Run in read-only mode without modifying worktree files.
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SliceKind {
    #[default]
    Mechanical,
    Craft,
    Tricky,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SliceRisk {
    Low,
    #[default]
    Normal,
    High,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SliceContract {
    pub slice_id: String,
    pub goal: String,
    #[serde(default)]
    pub slice_kind: SliceKind,
    #[serde(default)]
    pub risk: SliceRisk,
    #[serde(default)]
    pub allowed_files: Vec<String>,
    #[serde(default)]
    pub symbols_and_invariants: Vec<String>,
    #[serde(default)]
    pub exemplars: Vec<String>,
    #[serde(default)]
    pub expected_diff_lines: Option<usize>,
    #[serde(default)]
    pub acceptance_checks: Vec<String>,
    #[serde(default)]
    pub formal_invariants: Vec<String>,
    #[serde(default)]
    pub test_first_notes: Option<String>,
    #[serde(default)]
    pub max_light_retries: Option<usize>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum EscalationCategory {
    SpecContradiction,
    MissingContext,
    ComplexInvariant,
    #[default]
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EscalationRequest {
    pub reason: String,
    #[serde(default)]
    pub category: EscalationCategory,
    #[serde(default = "default_suggested_tier")]
    pub suggested_tier: ModelTier,
    #[serde(default = "default_true_bool")]
    pub revert_worktree: bool,
}

fn default_suggested_tier() -> ModelTier {
    ModelTier::Standard
}

fn default_true_bool() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DelegationProvenance {
    #[serde(default)]
    pub chain_id: Option<String>,
    #[serde(default)]
    pub parent_run_id: Option<String>,
    #[serde(default)]
    pub delegated_by_message_id: Option<i64>,
    #[serde(default)]
    pub delegated_by_role: Option<String>,
    #[serde(default)]
    pub delegation_depth: usize,
    #[serde(default)]
    pub ancestor_roles: Vec<String>,
    #[serde(default)]
    pub requested_tier: Option<ModelTier>,
    #[serde(default)]
    pub explicit_binding_id: Option<String>,
    #[serde(default)]
    pub slice_id: Option<String>,
    #[serde(default)]
    pub is_new_slice: bool,
    /// Caller's tier that routing must avoid for this delegated run (peer-delegation guard).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded_peer_tier: Option<ModelTier>,
    /// Declared position among reviewers dispatched by the same invocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_slot: Option<crate::models::ReviewSlot>,
    /// Optional repo-relative glob paths leased to this run in a shared thread worktree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write_paths: Vec<String>,
    /// Whether this run executes under a read-only worktree lease.
    #[serde(default)]
    pub read_only: bool,
}

pub fn format_question_response_summary(
    prompt: &QuestionPrompt,
    resp: &QuestionResponse,
) -> String {
    match resp {
        QuestionResponse::Cancelled => "[Cancelled by user]".to_string(),
        QuestionResponse::Answered {
            selected_ids,
            selected_labels,
            other_text,
        } => {
            let mut parts: Vec<String> = Vec::new();
            if !selected_labels.is_empty() {
                for l in selected_labels {
                    let clean = l.trim();
                    if !clean.is_empty() && !parts.contains(&clean.to_string()) {
                        parts.push(clean.to_string());
                    }
                }
            } else if !selected_ids.is_empty() {
                for id in selected_ids {
                    let resolved = prompt
                        .options
                        .iter()
                        .find(|o| o.id == *id)
                        .map(|o| o.label.clone())
                        .unwrap_or_else(|| id.clone());
                    let clean = resolved.trim().to_string();
                    if !clean.is_empty() && !parts.contains(&clean) {
                        parts.push(clean);
                    }
                }
            }
            if let Some(other) = other_text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                parts.push(other.to_string());
            }
            if parts.is_empty() {
                "[No selection provided]".to_string()
            } else {
                parts.join(", ")
            }
        }
    }
}

/// Parses an option entry from JSON (supports objects `{id, label, description, recommended}`
/// or plain strings with optional `(Recommended)` marker).
pub fn parse_question_option(val: &Value, index: usize) -> Option<QuestionOption> {
    match val {
        Value::String(s) => {
            let raw = s.trim();
            if raw.is_empty() {
                return None;
            }
            let (label, recommended) = detect_recommended_label(raw);
            Some(QuestionOption {
                id: format!("opt_{}", index + 1),
                label,
                description: None,
                recommended,
            })
        }
        Value::Object(map) => {
            let raw_label = map
                .get("label")
                .or_else(|| map.get("name"))
                .or_else(|| map.get("title"))
                .or_else(|| map.get("text"))
                .or_else(|| map.get("option"))
                .or_else(|| map.get("choice"))
                .or_else(|| map.get("value"))
                .map(json_value_to_text)
                .unwrap_or_default();
            let raw_id = map
                .get("id")
                .or_else(|| map.get("value"))
                .or_else(|| map.get("key"))
                .map(json_value_to_text)
                .unwrap_or_default();

            if raw_label.is_empty() && raw_id.is_empty() {
                return None;
            }
            let explicit_rec = map
                .get("recommended")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (clean_label, detected_rec) = if raw_label.is_empty() {
                (raw_id.clone(), false)
            } else {
                detect_recommended_label(&raw_label)
            };
            let id = if raw_id.is_empty() {
                format!("opt_{}", index + 1)
            } else {
                raw_id
            };
            let description = map
                .get("description")
                .or_else(|| map.get("detail"))
                .map(json_value_to_text)
                .filter(|s| !s.is_empty());

            Some(QuestionOption {
                id,
                label: clean_label,
                description,
                recommended: explicit_rec || detected_rec,
            })
        }
        _ => None,
    }
}

fn detect_recommended_label(raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = trimmed.strip_prefix("(Recommended)") {
        return (rest.trim().to_string(), true);
    }
    if let Some(rest) = trimmed.strip_prefix("(recommended)") {
        return (rest.trim().to_string(), true);
    }
    if lower.ends_with("(recommended)") && trimmed.len() > "(recommended)".len() {
        let cut = trimmed.len() - "(recommended)".len();
        return (trimmed[..cut].trim().to_string(), true);
    }
    (trimmed.to_string(), false)
}

pub fn question_prompt_from_object(
    map: &Map<String, Value>,
    fallback_idx: usize,
) -> Option<QuestionPrompt> {
    let question = ["question", "prompt", "title", "message", "text", "header", "ask"]
        .iter()
        .find_map(|k| map.get(*k).map(json_value_to_text))
        .filter(|s| !s.is_empty())?;

    let context = ["context", "description", "details", "rationale"]
        .iter()
        .find_map(|k| map.get(*k).map(json_value_to_text))
        .filter(|s| !s.is_empty());

    let id = map
        .get("id")
        .map(json_value_to_text)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("q{}", fallback_idx + 1));

    let mut options = Vec::new();
    match map.get("options").or_else(|| map.get("choices")) {
        Some(Value::Array(arr)) => {
            for (idx, item) in arr.iter().enumerate() {
                if let Some(opt) = parse_question_option(item, idx) {
                    options.push(opt);
                }
            }
        }
        Some(Value::Object(opt_map)) => {
            for (idx, (k, v)) in opt_map.iter().enumerate() {
                let key = k.trim();
                match v {
                    Value::String(s) if !s.trim().is_empty() => {
                        let (label, recommended) = detect_recommended_label(s);
                        options.push(QuestionOption {
                            id: if key.is_empty() {
                                format!("opt_{}", idx + 1)
                            } else {
                                key.to_string()
                            },
                            label,
                            description: None,
                            recommended,
                        });
                    }
                    Value::Object(_) => {
                        if let Some(mut opt) = parse_question_option(v, idx) {
                            if opt.id == format!("opt_{}", idx + 1) && !key.is_empty() {
                                opt.id = key.to_string();
                            }
                            options.push(opt);
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    let multi_select = map
        .get("multi_select")
        .or_else(|| map.get("multiSelect"))
        .or_else(|| map.get("is_multi_select"))
        .or_else(|| map.get("isMultiSelect"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let allow_other = map
        .get("allow_other")
        .or_else(|| map.get("allowOther"))
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let other_placeholder = map
        .get("other_placeholder")
        .or_else(|| map.get("otherPlaceholder"))
        .map(json_value_to_text)
        .filter(|s| !s.is_empty());

    Some(QuestionPrompt {
        id,
        question,
        context,
        options,
        multi_select,
        allow_other,
        other_placeholder,
    })
}

/// Extracts one or more `QuestionPrompt` values from a parsed JSON value,
/// supporting single objects, arrays, and `{"questions": [...]}` wrappers.
pub fn extract_questions_from_json_value(
    val: &Value,
    start_idx: usize,
) -> Vec<QuestionPrompt> {
    let mut out = Vec::new();
    match val {
        Value::Object(map) => {
            for key in ["questions", "prompts", "items"] {
                if let Some(Value::Array(arr)) = map.get(key) {
                    for item in arr {
                        let sub = extract_questions_from_json_value(item, start_idx + out.len());
                        out.extend(sub);
                    }
                    if !out.is_empty() {
                        return out;
                    }
                }
            }
            if let Some(q) = question_prompt_from_object(map, start_idx) {
                out.push(q);
                return out;
            }
            if let Some(Value::Object(inner)) = map.get("question") {
                if let Some(q) = question_prompt_from_object(inner, start_idx) {
                    out.push(q);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                let sub = extract_questions_from_json_value(item, start_idx + out.len());
                out.extend(sub);
            }
        }
        _ => {}
    }
    out
}

fn extract_questions_from_raw_body(body: &str, start_idx: usize) -> Vec<QuestionPrompt> {
    if let Some(val) = parse_lenient_json(body) {
        let qs = extract_questions_from_json_value(&val, start_idx);
        if !qs.is_empty() {
            return qs;
        }
    }

    // Stream fallback for NDJSON or multiple concatenated JSON objects inside one block.
    let cleaned = strip_json_trailing_commas(body.trim());
    let mut out = Vec::new();
    let stream = serde_json::Deserializer::from_str(&cleaned).into_iter::<Value>();
    for item in stream {
        match item {
            Ok(val) => {
                let sub = extract_questions_from_json_value(&val, start_idx + out.len());
                out.extend(sub);
            }
            Err(_) => break,
        }
    }
    out
}

fn forward_balanced_json_end(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let open = *bytes.first()?;
    if open != b'{' && open != b'[' {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn extract_trailing_raw_json(text: &str) -> Option<&str> {
    let trimmed = text.trim_end();
    if !trimmed.ends_with('}') && !trimmed.ends_with(']') {
        return None;
    }

    let mut candidates = Vec::new();
    for (idx, b) in trimmed.bytes().enumerate() {
        if b == b'{' || b == b'[' {
            let valid_boundary = idx == 0
                || trimmed[..idx]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace);
            if valid_boundary {
                candidates.push(idx);
            }
        }
    }

    for &idx in candidates.iter().rev().take(48) {
        let slice = &trimmed[idx..];
        if forward_balanced_json_end(slice) == Some(slice.len()) {
            return Some(slice);
        }
    }
    None
}

/// Returns the turn-end question prompts recorded on a message (`meta.questions`) that have no
/// answer in `meta.qa_interactions` yet. Answers match on `turn_end_block` records by prompt
/// ID, or on legacy records without a `source` by ID and question text, so mid-turn
/// `ask_user` answers with colliding IDs (such as `"q1"`) do not count. Keep in sync with
/// `findTurnEndAnswer` in `web/src/utils/questionState.ts`.
pub fn unanswered_turn_end_questions(
    meta: &std::collections::HashMap<String, Value>,
) -> Vec<QuestionPrompt> {
    let prompts: Vec<QuestionPrompt> = meta
        .get("questions")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    if prompts.is_empty() {
        return prompts;
    }
    let answers: &[Value] = meta
        .get("qa_interactions")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let answered = |p: &QuestionPrompt| {
        answers.iter().any(|qa| {
            let source = qa.get("source").and_then(Value::as_str).unwrap_or("");
            let qa_prompt = qa.get("prompt");
            let id_matches =
                qa_prompt.and_then(|q| q.get("id")).and_then(Value::as_str) == Some(p.id.as_str());
            match source {
                "turn_end_block" => id_matches,
                "" => {
                    id_matches
                        && qa_prompt.and_then(|q| q.get("question")).and_then(Value::as_str)
                            == Some(p.question.as_str())
                }
                _ => false,
            }
        })
    };
    prompts.into_iter().filter(|p| !answered(p)).collect()
}

/// Extracts question prompts from agent output via explicit `args0-question`/`question`
/// blocks, falling back to generic `json`/untagged blocks or trailing raw JSON with options.
pub fn extract_question_blocks(text: &str) -> Vec<QuestionPrompt> {
    let blocks = extract_fenced_blocks(text);
    let mut out = Vec::new();

    // Pass 1: explicit `args0-question` or `question` fenced blocks.
    for b in &blocks {
        if matches!(b.tag.as_str(), "args0-question" | "question") {
            let sub = extract_questions_from_raw_body(&b.body, out.len());
            out.extend(sub);
        }
    }
    if !out.is_empty() {
        return out;
    }

    // Pass 2: generic `json` or untagged fenced blocks that clearly encode optioned choices.
    for b in &blocks {
        if matches!(b.tag.as_str(), "json" | "") {
            for q in extract_questions_from_raw_body(&b.body, out.len()) {
                if !q.question.trim().is_empty() && !q.options.is_empty() {
                    out.push(q);
                }
            }
        }
    }
    if !out.is_empty() {
        return out;
    }

    // Pass 3: trailing unfenced JSON object/array at the end of output with options.
    if let Some(raw_slice) = extract_trailing_raw_json(text) {
        for q in extract_questions_from_raw_body(raw_slice, 0) {
            if !q.question.trim().is_empty() && !q.options.is_empty() {
                out.push(q);
            }
        }
    }

    out
}

pub fn delegation_proposal_from_object(
    map: &Map<String, Value>,
    default_await: bool,
) -> Option<DelegationProposal> {
    let raw_target = ["target_role", "role", "to", "target"]
        .iter()
        .find_map(|k| map.get(*k).map(json_value_to_text))
        .unwrap_or_default();
    let target_role = raw_target.trim().trim_start_matches('@').trim().to_string();
    if target_role.is_empty() {
        return None;
    }

    let instruction = ["instruction", "prompt", "task", "message", "content"]
        .iter()
        .find_map(|k| map.get(*k).map(json_value_to_text))
        .unwrap_or_default();
    if instruction.trim().is_empty() {
        return None;
    }

    let mut refs = Vec::new();
    if let Some(Value::Array(arr)) = map.get("refs") {
        for item in arr {
            if let Some(n) = item.as_i64() {
                if !refs.contains(&n) {
                    refs.push(n);
                }
            } else if let Some(s) = item.as_str() {
                if let Ok(n) = s.trim().trim_start_matches('#').parse::<i64>() {
                    if !refs.contains(&n) {
                        refs.push(n);
                    }
                }
            }
        }
    }
    for r in parse_tokens(&instruction).refs {
        if !refs.contains(&r) {
            refs.push(r);
        }
    }

    let mode = map
        .get("mode")
        .or_else(|| map.get("session_mode"))
        .and_then(Value::as_str)
        .and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
            "fresh" | "cold" => Some(SessionMode::Fresh),
            "continue" => Some(SessionMode::Continue),
            _ => None,
        });

    let runner_node = map
        .get("runner_node")
        .or_else(|| map.get("node"))
        .map(json_value_to_text)
        .filter(|s| !s.is_empty());

    let await_result = map
        .get("await_result")
        .or_else(|| map.get("awaitResult"))
        .or_else(|| map.get("await"))
        .and_then(Value::as_bool)
        .unwrap_or(default_await);

    let reason = ["reason", "rationale", "why"]
        .iter()
        .find_map(|k| map.get(*k).map(json_value_to_text))
        .filter(|s| !s.is_empty());

    let tier = map
        .get("tier")
        .map(json_value_to_text)
        .and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
            "light" => Some(ModelTier::Light),
            "standard" => Some(ModelTier::Standard),
            "heavy" => Some(ModelTier::Heavy),
            _ => None,
        });

    let binding_id = map
        .get("binding_id")
        .or_else(|| map.get("bindingId"))
        .map(json_value_to_text)
        .filter(|s| !s.is_empty());

    let mut write_paths = Vec::new();
    if let Some(Value::Array(arr)) = map
        .get("write_paths")
        .or_else(|| map.get("writePaths"))
    {
        for item in arr {
            let p = json_value_to_text(item);
            let trimmed = p.trim();
            if !trimmed.is_empty() && !write_paths.iter().any(|e| e == trimmed) {
                write_paths.push(trimmed.to_string());
            }
        }
    }

    let read_only = map
        .get("read_only")
        .or_else(|| map.get("readOnly"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Some(DelegationProposal {
        target_role,
        instruction,
        refs,
        mode,
        runner_node,
        tier,
        binding_id,
        await_result,
        reason,
        write_paths,
        read_only,
    })
}

/// Extracts optional fenced `args0-slice` JSON blocks (`SliceContract`) from agent output.
pub fn extract_slice_contracts(text: &str) -> Vec<SliceContract> {
    let mut out = Vec::new();
    for b in extract_fenced_blocks(text) {
        if b.tag != "args0-slice" {
            continue;
        }
        let Some(val) = parse_lenient_json(&b.body) else {
            continue;
        };
        let push_if_valid = |v: Value, dst: &mut Vec<SliceContract>| {
            if let Ok(c) = serde_json::from_value::<SliceContract>(v) {
                if !c.slice_id.trim().is_empty() && !c.goal.trim().is_empty() {
                    dst.push(c);
                }
            }
        };
        match val {
            Value::Array(arr) => {
                for item in arr {
                    push_if_valid(item, &mut out);
                }
            }
            obj @ Value::Object(_) => push_if_valid(obj, &mut out),
            _ => {}
        }
    }
    out
}

/// Extracts optional fenced `args0-delegate` JSON blocks from agent output.
pub fn extract_delegation_blocks(text: &str) -> Vec<DelegationProposal> {
    let mut out = Vec::new();
    for b in extract_fenced_blocks(text) {
        if b.tag != "args0-delegate" {
            continue;
        }
        let Some(val) = parse_lenient_json(&b.body) else {
            continue;
        };
        match val {
            Value::Object(map) => {
                if let Some(d) = delegation_proposal_from_object(&map, false) {
                    out.push(d);
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    if let Value::Object(map) = item {
                        if let Some(d) = delegation_proposal_from_object(&map, false) {
                            out.push(d);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unanswered_turn_end_questions_ignores_mid_turn_answers_with_same_id() {
        let mut meta = std::collections::HashMap::new();
        meta.insert(
            "questions".to_string(),
            serde_json::json!([
                {"id": "q1", "question": "Pick one", "options": [{"id": "a", "label": "A"}]},
                {"id": "q2", "question": "Pick two", "options": [{"id": "b", "label": "B"}]},
                {"id": "q3", "question": "Pick three", "options": [{"id": "c", "label": "C"}]}
            ]),
        );
        assert_eq!(unanswered_turn_end_questions(&meta).len(), 3);

        meta.insert(
            "qa_interactions".to_string(),
            serde_json::json!([
                // Mid-turn ask_user answer with a colliding id: must not count.
                {"source": "mcp_ask_user", "prompt": {"id": "q1", "question": "Pick one"}},
                // Turn-end answer for q2.
                {"source": "turn_end_block", "prompt": {"id": "q2", "question": "other text"}},
                // Legacy record: matches only when id and question both match.
                {"prompt": {"id": "q3", "question": "Different"}}
            ]),
        );
        let left: Vec<String> =
            unanswered_turn_end_questions(&meta).into_iter().map(|p| p.id).collect();
        assert_eq!(left, vec!["q1".to_string(), "q3".to_string()]);

        meta.insert(
            "qa_interactions".to_string(),
            serde_json::json!([
                {"source": "turn_end_block", "prompt": {"id": "q1"}},
                {"source": "turn_end_block", "prompt": {"id": "q2"}},
                {"prompt": {"id": "q3", "question": "Pick three"}}
            ]),
        );
        assert!(unanswered_turn_end_questions(&meta).is_empty());
        assert!(unanswered_turn_end_questions(&std::collections::HashMap::new()).is_empty());
    }

    #[test]
    fn extracts_single_and_multi_select_question_blocks() {
        let text = r#"
Analysis complete. Which check should we run next?

```args0-question
{
  "question": "Select next ablation direction",
  "context": "Seed 42 showed +3.1% gain; seed 7 needs verification.",
  "options": [
    "(Recommended) Run label permutation null",
    {"id": "sweep", "label": "Run 5-seed sweep", "description": "Takes ~10m on GPU"},
    {"id": "freeze", "label": "Freeze checkpoint & seal CAS"}
  ],
  "multi_select": false
}
```

```args0-question
[
  {
    "id": "flags",
    "question": "Which diagnostics to include?",
    "options": ["Entropy", "Gradient norm"],
    "multiSelect": true,
    "allowOther": false
  }
]
```

```args0-question
not valid json {{{
```
"#;
        let qs = extract_question_blocks(text);
        assert_eq!(qs.len(), 2);

        assert_eq!(qs[0].id, "q1");
        assert_eq!(qs[0].question, "Select next ablation direction");
        assert_eq!(qs[0].options.len(), 3);
        assert_eq!(qs[0].options[0].id, "opt_1");
        assert_eq!(qs[0].options[0].label, "Run label permutation null");
        assert!(qs[0].options[0].recommended);
        assert_eq!(qs[0].options[1].id, "sweep");
        assert_eq!(
            qs[0].options[1].description.as_deref(),
            Some("Takes ~10m on GPU")
        );
        assert!(!qs[0].multi_select);
        assert!(qs[0].allow_other);

        assert_eq!(qs[1].id, "flags");
        assert!(qs[1].multi_select);
        assert!(!qs[1].allow_other);
        assert_eq!(qs[1].options.len(), 2);

        let summary = format_question_response_summary(
            &qs[0],
            &QuestionResponse::Answered {
                selected_ids: vec!["opt_1".into()],
                selected_labels: vec![],
                other_text: Some("also log latency".into()),
            },
        );
        assert_eq!(summary, "Run label permutation null, also log latency");
    }

    #[test]
    fn extracts_delegation_blocks_and_merges_refs() {
        let text = r##"
Ready for implementation and cold verification.

```args0-delegate
{
  "target_role": "@Runner",
  "instruction": "Implement the normalized gate on #12 and run unittest.",
  "refs": ["#7", 12],
  "mode": "continue",
  "runner_node": "gpu-box",
  "reason": "Needs GPU run"
}
```

```args0-delegate
[
  {
    "role": "Referee",
    "prompt": "Verify #15 independently",
    "await": true
  }
]
```
"##;
        let dels = extract_delegation_blocks(text);
        assert_eq!(dels.len(), 2);
        assert_eq!(dels[0].target_role, "Runner");
        assert_eq!(dels[0].refs, vec![7, 12]);
        assert_eq!(dels[0].mode, Some(SessionMode::Continue));
        assert_eq!(dels[0].runner_node.as_deref(), Some("gpu-box"));
        assert!(!dels[0].await_result);

        assert_eq!(dels[1].target_role, "Referee");
        assert_eq!(dels[1].refs, vec![15]);
        assert!(dels[1].await_result);
    }

    #[test]
    fn extracts_wrapped_trailing_commas_tilde_unclosed_and_fallbacks() {
        // 1. Wrapped {"questions": [...]}, trailing commas, option object map, tilde fence
        let wrapped = r#"
Done.~~~args0-question
{
  "questions": [
    {
      "text": "Pick dataset split",
      "options": {
        "val": "(Recommended) Validation set",
        "test": "Holdout test set",
      },
    },
  ],
}
~~~
"#;
        let q1 = extract_question_blocks(wrapped);
        assert_eq!(q1.len(), 1);
        assert_eq!(q1[0].question, "Pick dataset split");
        assert_eq!(q1[0].options.len(), 2);
        assert!(q1[0].options.iter().any(|o| o.id == "val" && o.recommended));

        // 2. Missing newline before fence + unclosed trailing fence + NDJSON
        let unclosed_ndjson = "Summary ready.```args0-question\n{\"question\":\"Q1\",\"options\":[\"A\"]}\n{\"question\":\"Q2\",\"options\":[\"B\"]}";
        let q2 = extract_question_blocks(unclosed_ndjson);
        assert_eq!(q2.len(), 2);
        assert_eq!(q2[0].question, "Q1");
        assert_eq!(q2[1].question, "Q2");

        // 3. `question` tag fence
        let q_tag = "```question\n{\"question\":\"Proceed?\",\"options\":[\"Yes\",\"No\"]}\n```";
        let q3 = extract_question_blocks(q_tag);
        assert_eq!(q3.len(), 1);
        assert_eq!(q3[0].question, "Proceed?");

        // 4. Generic `json` fence fallback requires options; arbitrary json without options is ignored
        let json_no_opts = "```json\n{\"title\":\"Config Summary\",\"status\":\"ok\"}\n```";
        assert!(extract_question_blocks(json_no_opts).is_empty());

        let json_with_opts = "```json\n{\"question\":\"Which runner?\",\"options\":[\"local\",\"gpu\"]}\n```";
        let q4 = extract_question_blocks(json_with_opts);
        assert_eq!(q4.len(), 1);
        assert_eq!(q4[0].options.len(), 2);

        // 5. Trailing unfenced raw JSON with options
        let trailing_raw = "Analysis finished.\n\n{\"question\":\"Run ablation next?\",\"options\":[\"Yes\",\"Skip\"]}";
        let q5 = extract_question_blocks(trailing_raw);
        assert_eq!(q5.len(), 1);
        assert_eq!(q5[0].question, "Run ablation next?");
    }

    #[test]
    fn extracts_and_validates_slice_contracts() {
        let text = r#"
Here is the slice plan:
```args0-slice
{
  "slice_id": "S1",
  "goal": "Wire WorkflowConfig",
  "slice_kind": "mechanical",
  "risk": "low",
  "allowed_files": ["crates/args0-core/src/config.rs"],
  "symbols_and_invariants": ["WorkflowConfig::default()"],
  "exemplars": ["crates/args0-core/src/config.rs:1143"],
  "expected_diff_lines": 45,
  "acceptance_checks": ["cargo-test"],
  "formal_invariants": ["0 <= max_light_bloat_ratio"]
}
```
```args0-slice
{"slice_id": "", "goal": "invalid empty id"}
```
"#;
        let slices = extract_slice_contracts(text);
        assert_eq!(slices.len(), 1);
        assert_eq!(slices[0].slice_id, "S1");
        assert_eq!(slices[0].slice_kind, SliceKind::Mechanical);
        assert_eq!(slices[0].risk, SliceRisk::Low);
        assert_eq!(slices[0].expected_diff_lines, Some(45));
        assert_eq!(slices[0].exemplars, vec!["crates/args0-core/src/config.rs:1143"]);
    }
}
