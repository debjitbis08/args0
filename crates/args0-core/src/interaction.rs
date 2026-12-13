use crate::models::SessionMode;
use crate::parser::parse_tokens;
use crate::verdict::{extract_fenced_blocks, json_value_to_text, parse_lenient_json};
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
    pub await_result: bool,
    #[serde(default)]
    pub reason: Option<String>,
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
    let question = ["question", "prompt", "title", "message"]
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
    if let Some(Value::Array(arr)) = map.get("options").or_else(|| map.get("choices")) {
        for (idx, item) in arr.iter().enumerate() {
            if let Some(opt) = parse_question_option(item, idx) {
                options.push(opt);
            }
        }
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

/// Extracts optional fenced `args0-question` JSON blocks from agent output.
pub fn extract_question_blocks(text: &str) -> Vec<QuestionPrompt> {
    let mut out = Vec::new();
    for b in extract_fenced_blocks(text) {
        if b.tag != "args0-question" {
            continue;
        }
        let Some(val) = parse_lenient_json(&b.body) else {
            continue;
        };
        match val {
            Value::Object(map) => {
                if let Some(q) = question_prompt_from_object(&map, out.len()) {
                    out.push(q);
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    if let Value::Object(map) = item {
                        if let Some(q) = question_prompt_from_object(&map, out.len()) {
                            out.push(q);
                        }
                    }
                }
            }
            _ => {}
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

    Some(DelegationProposal {
        target_role,
        instruction,
        refs,
        mode,
        runner_node,
        await_result,
        reason,
    })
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
}
