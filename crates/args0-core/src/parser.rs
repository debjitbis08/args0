/// Parses `@Role` mentions and `#123` message references from user input.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedInput {
    pub roles: Vec<String>,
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

fn extract_role_token(token: &str) -> Option<&str> {
    let cleaned = trim_token_punctuation(token);
    let role = cleaned.strip_prefix('@')?;
    if !role.is_empty()
        && role
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Some(role)
    } else {
        None
    }
}

pub fn parse_tokens(text: &str) -> ParsedInput {
    let mut roles: Vec<String> = Vec::new();
    let mut refs = Vec::new();

    let first_line = text.trim_start().lines().next().unwrap_or("");
    let tokens: Vec<&str> = first_line.split_whitespace().collect();
    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i];
        if let Some(role) = extract_role_token(token) {
            if !roles.iter().any(|r| r.eq_ignore_ascii_case(role)) {
                roles.push(role.to_string());
            }
            if token
                .trim_end_matches(|c: char| matches!(c, '`' | '\'' | '"'))
                .ends_with(':')
            {
                break;
            }
            i += 1;
            continue;
        }
        if !roles.is_empty()
            && matches!(token.to_ascii_lowercase().as_str(), "and" | "&" | ",")
            && tokens
                .get(i + 1)
                .and_then(|next| extract_role_token(next))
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

    ParsedInput { roles, refs }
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
}
