use crate::models::{Message, Role};
use serde::{Deserialize, Serialize};

/// A self-contained, minimal packet sent to an ACP agent for a single invocation.
/// Only explicitly cited `#ID` items are attached—never the whole room transcript.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextPacket {
    pub system_prompt: String,
    pub user_prompt: String,
    pub referenced_ids: Vec<i64>,
    pub estimated_input_chars: usize,
}

const VERDICT_INSTRUCTION: &str = "\n\nOutput discipline: resolve to a structured verdict \
(confirmed | artifact | needs-this-null | inconclusive) with concrete null test, null result, \
evidence, and reasoning.";

pub fn assemble_packet(
    role: &Role,
    project_memory: Option<&str>,
    user_instruction: &str,
    referenced_messages: &[Message],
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
    if role.want_verdict {
        sys.push_str(VERDICT_INSTRUCTION);
    }

    let mut body = String::new();
    let mut ref_ids = Vec::with_capacity(referenced_messages.len());
    if !referenced_messages.is_empty() {
        body.push_str("## Referenced Items\n");
        for m in referenced_messages {
            ref_ids.push(m.id);
            body.push_str(&format!(
                "### #{} [{:?}{}]\n{}\n\n",
                m.id,
                m.kind,
                m.role
                    .as_deref()
                    .map(|r| format!(" / @{r}"))
                    .unwrap_or_default(),
                m.content.trim()
            ));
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
    }
}
