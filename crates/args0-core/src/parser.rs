/// Parses `@Role` mentions and `#123` message references from user input.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedInput {
    pub roles: Vec<String>,
    pub refs: Vec<i64>,
}

pub fn parse_tokens(text: &str) -> ParsedInput {
    let mut roles = Vec::new();
    let mut refs = Vec::new();

    for token in text.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| {
            matches!(
                c,
                ',' | '.' | ':' | ';' | '(' | ')' | '[' | ']' | '?' | '!' | '`' | '\'' | '"'
            )
        });
        if let Some(role) = cleaned.strip_prefix('@') {
            if !role.is_empty()
                && role
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                && !roles.iter().any(|r| r == role)
            {
                roles.push(role.to_string());
            }
        } else if let Some(num) = cleaned.strip_prefix('#') {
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
}
