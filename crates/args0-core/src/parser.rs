use crate::models::{validate_binding_id, ModelTier};

/// Structured `@Role` mention target, with optional `:tier` or `[binding_id]` selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRoleTarget {
    pub role: String,
    pub tier: Option<ModelTier>,
    pub binding_id: Option<String>,
}

/// Parses `@Role` mentions and `#123` message references from user input.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedInput {
    pub roles: Vec<String>,
    pub role_targets: Vec<ParsedRoleTarget>,
    pub refs: Vec<i64>,
}

fn trim_token_punctuation(token: &str) -> &str {
    token.trim_matches(|c: char| {
        matches!(
            c,
            ',' | '.' | ':' | ';' | '(' | ')' | '[' | ']' | '?' | '!' | '`' | '\'' | '"'
        )
    })
}

fn extract_role_target(token: &str) -> Option<(ParsedRoleTarget, bool)> {
    let outer = token.trim_matches(|c: char| {
        matches!(
            c,
            ',' | '.' | ';' | '(' | ')' | '?' | '!' | '`' | '\'' | '"'
        )
    });
    let ended_with_colon = outer.ends_with(':');
    let body = if ended_with_colon {
        outer
            .strip_suffix(':')?
            .trim_matches(|c: char| matches!(c, '`' | '\'' | '"' | ',' | '.' | ';' | '(' | ')' | '?' | '!'))
    } else {
        outer
    };
    let rest = body.strip_prefix('@')?;
    if rest.is_empty() {
        return None;
    }

    let (role_part, tier, binding_id) = if let Some(open_idx) = rest.find('[') {
        if !rest.ends_with(']') {
            return None;
        }
        let role_str = &rest[..open_idx];
        let bid_raw = &rest[open_idx + 1..rest.len() - 1];
        let valid_bid = validate_binding_id(bid_raw).ok()?;
        (role_str, None, Some(valid_bid))
    } else if let Some(colon_idx) = rest.find(':') {
        let role_str = &rest[..colon_idx];
        let tier_str = &rest[colon_idx + 1..];
        let tier = match tier_str.to_ascii_lowercase().as_str() {
            "light" => ModelTier::Light,
            "standard" => ModelTier::Standard,
            "heavy" => ModelTier::Heavy,
            _ => return None,
        };
        (role_str, Some(tier), None)
    } else {
        (rest, None, None)
    };

    if !role_part.is_empty()
        && role_part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Some((
            ParsedRoleTarget {
                role: role_part.to_string(),
                tier,
                binding_id,
            },
            ended_with_colon,
        ))
    } else {
        None
    }
}

pub fn parse_tokens(text: &str) -> ParsedInput {
    let mut roles: Vec<String> = Vec::new();
    let mut role_targets: Vec<ParsedRoleTarget> = Vec::new();
    let mut refs = Vec::new();

    let first_line = text.trim_start().lines().next().unwrap_or("");
    let tokens: Vec<&str> = first_line.split_whitespace().collect();
    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i];
        if let Some((target, ended_with_colon)) = extract_role_target(token) {
            if !roles.iter().any(|r| r.eq_ignore_ascii_case(&target.role)) {
                roles.push(target.role.clone());
                role_targets.push(target);
            }
            if ended_with_colon {
                break;
            }
            i += 1;
            continue;
        }
        if !roles.is_empty()
            && matches!(token.to_ascii_lowercase().as_str(), "and" | "&" | ",")
            && tokens
                .get(i + 1)
                .and_then(|next| extract_role_target(next))
                .is_some()
        {
            i += 1;
            continue;
        }
        break;
    }

    for token in text.split_whitespace() {
        let cleaned = trim_token_punctuation(token);
        if let Some(num) = cleaned.strip_prefix('#') {
            if let Ok(id) = num.parse::<i64>() {
                if !refs.contains(&id) {
                    refs.push(id);
                }
            }
        }
    }

    ParsedInput {
        roles,
        role_targets,
        refs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_roles_and_refs() {
        let p = parse_tokens("@Referee check #12 and #45, compare with #12!");
        assert_eq!(p.roles, vec!["Referee"]);
        assert_eq!(p.refs, vec![12, 45]);
    }

    #[test]
    fn parses_quoted_backticked_and_multiple_roles() {
        let p = parse_tokens("\"@Proposer\" and `@Referee`: compare `#12`, '#7', and \"#12\".");
        assert_eq!(p.roles, vec!["Proposer", "Referee"]);
        assert_eq!(p.refs, vec![12, 7]);
    }

    #[test]
    fn ignores_mid_sentence_role_mentions_and_decorators() {
        let reply = parse_tokens(
            "@Proposer Regarding #28 (\"With Reviewer #27's final two pre-freeze corrections applied, how would you like to proceed?\"): Have @Reviewer run the final verification pass on the updated K.10 contract and proposal",
        );
        assert_eq!(reply.roles, vec!["Proposer"]);
        assert_eq!(reply.refs, vec![28]);

        let mid = parse_tokens("@Proposer have @Reviewer verify #27 and fix @dataclass");
        assert_eq!(mid.roles, vec!["Proposer"]);
        assert_eq!(mid.refs, vec![27]);

        let no_prefix = parse_tokens("Have @Reviewer run the final verification pass on #27");
        assert!(no_prefix.roles.is_empty());
        assert_eq!(no_prefix.refs, vec![27]);

        let colon_term = parse_tokens("@Proposer: @Reviewer check #12");
        assert_eq!(colon_term.roles, vec!["Proposer"]);
        assert_eq!(colon_term.refs, vec![12]);

        let second_line = parse_tokens("@Proposer\n@Reviewer said #12 needs work");
        assert_eq!(second_line.roles, vec!["Proposer"]);
        assert_eq!(second_line.refs, vec![12]);

        let multi_comma = parse_tokens("@Proposer, @Reviewer verify #12");
        assert_eq!(multi_comma.roles, vec!["Proposer", "Reviewer"]);
        assert_eq!(multi_comma.refs, vec![12]);

        let dedup_ci = parse_tokens("@Proposer @proposer check #12");
        assert_eq!(dedup_ci.roles, vec!["Proposer"]);
        assert_eq!(dedup_ci.refs, vec![12]);
    }

    #[test]
    fn parses_inline_tier_and_binding_selectors() {
        let colon = parse_tokens("@Coder: fix tests");
        assert_eq!(colon.roles, vec!["Coder"]);
        assert_eq!(
            colon.role_targets,
            vec![ParsedRoleTarget {
                role: "Coder".into(),
                tier: None,
                binding_id: None,
            }]
        );

        let light = parse_tokens("@Coder:light fix unit tests");
        assert_eq!(light.roles, vec!["Coder"]);
        assert_eq!(
            light.role_targets,
            vec![ParsedRoleTarget {
                role: "Coder".into(),
                tier: Some(ModelTier::Light),
                binding_id: None,
            }]
        );

        let heavy_colon = parse_tokens("@Coder:heavy: @Reviewer debug race");
        assert_eq!(heavy_colon.roles, vec!["Coder"]);
        assert_eq!(
            heavy_colon.role_targets,
            vec![ParsedRoleTarget {
                role: "Coder".into(),
                tier: Some(ModelTier::Heavy),
                binding_id: None,
            }]
        );

        let binding = parse_tokens("@Coder[opus] debug race");
        assert_eq!(binding.roles, vec!["Coder"]);
        assert_eq!(
            binding.role_targets,
            vec![ParsedRoleTarget {
                role: "Coder".into(),
                tier: None,
                binding_id: Some("opus".into()),
            }]
        );

        let binding_colon = parse_tokens("@Coder[hydrogen]: @Reviewer update docs");
        assert_eq!(binding_colon.roles, vec!["Coder"]);
        assert_eq!(
            binding_colon.role_targets,
            vec![ParsedRoleTarget {
                role: "Coder".into(),
                tier: None,
                binding_id: Some("hydrogen".into()),
            }]
        );

        let invalid = parse_tokens("@Coder:unknown fix tests");
        assert!(invalid.roles.is_empty());
    }
}
