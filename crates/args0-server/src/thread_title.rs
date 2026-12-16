//! AI-generated thread titles.
//!
//! A thread created without a title is named in two steps when its first prompt arrives:
//! the store first sets a provisional title cut from the prompt text (instant), then this
//! module asks the cheapest locally available model for a short title in the background
//! and replaces the provisional one, unless the user renamed the thread meanwhile.

use std::time::Duration;

use args0_acp::client::{binary_exists, resolve_effective_command, AcpSession, PermissionDecision};
use args0_core::models::{ModelTier, RoleModelBinding};
use tokio::sync::watch;

use crate::state::AppState;

const TITLE_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_PROMPT_CHARS: usize = 4000;
const MAX_TITLE_CHARS: usize = 60;

/// Names the thread from its first prompt: provisional title now, AI title later.
pub fn name_new_thread(state: &AppState, conversation_id: &str, prompt: &str) {
    match state.store.provisional_title_conversation(conversation_id, prompt) {
        // Only the untitled -> provisional transition starts an AI run, so a thread
        // gets at most one.
        Ok(Some(_)) => {
            broadcast_conversations(state);
            spawn_ai_title(state.clone(), conversation_id.to_string(), prompt.to_string());
        }
        Ok(None) => {}
        Err(err) => tracing::warn!(error = %err, "Failed setting provisional thread title"),
    }
}

fn broadcast_conversations(state: &AppState) {
    let conversations = state.store.list_conversations().unwrap_or_default();
    state.broadcast_json(&serde_json::json!({
        "type": "conversations_updated",
        "conversations": conversations,
    }));
}

fn spawn_ai_title(state: AppState, conversation_id: String, prompt: String) {
    let Some(binding) = pick_title_binding(&state) else {
        tracing::info!("No local model available for AI thread titles; keeping provisional title");
        return;
    };
    tokio::spawn(async move {
        let title = match generate_title(&state, &binding, &prompt).await {
            Ok(Some(t)) => t,
            Ok(None) => return,
            Err(err) => {
                tracing::warn!(error = %err, binding = %binding.id, "AI thread title failed");
                return;
            }
        };
        match state.store.apply_ai_conversation_title(&conversation_id, &title) {
            Ok(Some(_)) => broadcast_conversations(&state),
            Ok(None) => {}
            Err(err) => tracing::warn!(error = %err, "Failed storing AI thread title"),
        }
    });
}

/// Cheapest enabled binding across all roles that runs locally with an installed CLI.
fn pick_title_binding(state: &AppState) -> Option<RoleModelBinding> {
    let cfg = state.config_snapshot();
    let tier_rank = |t: ModelTier| match t {
        ModelTier::Light => 0,
        ModelTier::Standard => 1,
        ModelTier::Heavy => 2,
    };
    cfg.roles
        .iter()
        .flat_map(|role| {
            let role_runner = role.runner_node.clone();
            role.effective_bindings().into_iter().map(move |b| (b, role_runner.clone()))
        })
        .filter(|(b, role_runner)| {
            let runner = b
                .runner_node
                .as_deref()
                .or(role_runner.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            b.enabled
                && runner.is_none_or(|n| n.eq_ignore_ascii_case("local"))
                && resolve_effective_command(&cfg.acp, &b.provider)
                    .is_some_and(|spec| binary_exists(&spec.program))
        })
        .map(|(b, _)| b)
        .min_by_key(|b| (tier_rank(b.tier), b.priority))
}

async fn generate_title(
    state: &AppState,
    binding: &RoleModelBinding,
    prompt: &str,
) -> anyhow::Result<Option<String>> {
    let cfg = state.config_snapshot();
    let spec = resolve_effective_command(&cfg.acp, &binding.provider)
        .ok_or_else(|| anyhow::anyhow!("no command for provider"))?;
    // Run in an empty scratch dir so the agent has no project files to wander into.
    let dir = std::env::temp_dir().join(format!("args0-title-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir)?;
    // The timeout drops the session, whose child is `kill_on_drop`; the scratch dir is
    // removed below either way.
    let result = tokio::time::timeout(TITLE_TIMEOUT, async {
        let mut session = AcpSession::spawn(&spec, &dir).await?;
        let outcome = async {
            session.initialize().await?;
            session.new_session(&dir).await?;
            if let Some(model) = binding.model.as_deref() {
                session.try_set_model(model).await;
            }
            let (_cancel_tx, cancel_rx) = watch::channel(false);
            session
                .prompt(&title_request(prompt), cancel_rx, |_| {}, |_| async {
                    PermissionDecision::Cancelled
                })
                .await
        }
        .await;
        let _ = session.shutdown().await;
        outcome
    })
    .await;
    let _ = std::fs::remove_dir_all(&dir);
    let outcome = result.map_err(|_| anyhow::anyhow!("timed out after {TITLE_TIMEOUT:?}"))??;
    Ok(clean_title(&outcome.full_text))
}

fn title_request(prompt: &str) -> String {
    let excerpt: String = prompt.chars().take(MAX_PROMPT_CHARS).collect();
    format!(
        "Write a short title (3-6 words) for a coding work thread that starts with the request \
         below. Reply with the title only: no quotes, no trailing punctuation, no tools, no \
         explanation.\n\n<request>\n{excerpt}\n</request>"
    )
}

/// First non-empty line of the reply, stripped of quotes/markdown and length-capped.
fn clean_title(reply: &str) -> Option<String> {
    let line = reply.lines().map(str::trim).find(|l| !l.is_empty())?;
    let line = line
        .trim_start_matches(|c: char| c == '#' || c == '*' || c == '-' || c.is_whitespace())
        .trim_start_matches("Title:")
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '*' | '“' | '”'))
        .trim_end_matches(['.', ':', ';', ','])
        .trim();
    if !line.chars().any(char::is_alphanumeric) {
        return None;
    }
    let mut title: String = line.chars().take(MAX_TITLE_CHARS).collect();
    if line.chars().count() > MAX_TITLE_CHARS {
        title.push('…');
    }
    Some(title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_title_strips_wrapping() {
        assert_eq!(clean_title("\n\"Auto thread naming.\"\nextra").as_deref(), Some("Auto thread naming"));
        assert_eq!(clean_title("## Title: **Fix login bug**").as_deref(), Some("Fix login bug"));
        assert_eq!(clean_title("  \n ... \n").as_deref(), None);
        let long = "x".repeat(80);
        assert_eq!(clean_title(&long).unwrap().chars().count(), MAX_TITLE_CHARS + 1);
    }
}
