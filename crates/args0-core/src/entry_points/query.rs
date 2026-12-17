use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LineRange {
    pub start_line: usize,
    pub end_line: usize,
}

impl LineRange {
    pub fn new(start_line: usize, end_line: usize) -> Option<Self> {
        (start_line > 0 && start_line <= end_line).then_some(Self {
            start_line,
            end_line,
        })
    }

    pub(super) fn parse(text: &str) -> Option<Self> {
        let (start, end) = text.split_once('-').unwrap_or((text, text));
        let start = start.trim_start_matches('L').parse().ok()?;
        let end = end.trim_start_matches('L').parse().ok()?;
        Self::new(start, end)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FileAnchor {
    pub path: String,
    pub lines: Option<LineRange>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PromptQuery {
    pub terms: BTreeMap<String, f32>,
    pub anchors: Vec<FileAnchor>,
}

impl PromptQuery {
    fn add_text(&mut self, text: &str, weight: f32) {
        for term in split_ident_tokens(text) {
            let current = self.terms.entry(term).or_default();
            *current = current.max(weight);
        }
    }
}

fn identifier_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn identifiers(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c| !identifier_char(c)).filter_map(|word| {
        let word = word.trim_start_matches(|c: char| !c.is_ascii_alphabetic());
        (!word.is_empty()).then_some(word)
    })
}

#[rustfmt::skip]
const STOPWORDS: &[&str] = &[
    "about", "add", "after", "also", "an", "and", "are", "args0", "as",
    "at", "be", "been", "before", "bug", "but", "by", "can", "change",
    "check", "coder", "commit", "could", "do", "does", "feature", "fix", "for",
    "from", "had", "has", "have", "how", "if", "implement", "in", "into",
    "is", "issue", "it", "its", "may", "me", "must", "my", "no",
    "not", "of", "on", "only", "or", "our", "out", "planner", "please",
    "proposer", "referee", "reviewer", "runner", "should", "so", "some", "task", "than",
    "that", "the", "their", "them", "then", "there", "these", "they", "this",
    "those", "to", "up", "update", "use", "via", "was", "we", "were",
    "what", "when", "where", "which", "while", "who", "will", "with", "would",
    "you", "your",
];

fn stopword(word: &str) -> bool {
    STOPWORDS.binary_search(&word).is_ok()
}

pub fn stem_simple(term: &str) -> String {
    for suffix in [
        "ations", "ation", "ingly", "edly", "ments", "ment", "ness", "ings", "ing", "ies", "ied",
        "ers", "er", "ed", "es", "s",
    ] {
        if let Some(root) = term.strip_suffix(suffix).filter(|root| root.len() > 3) {
            return if matches!(suffix, "ies" | "ied") {
                format!("{root}y")
            } else {
                root.to_owned()
            };
        }
    }
    term.to_owned()
}

fn push_token(out: &mut Vec<String>, term: &str) {
    if term.len() < 2 {
        return;
    }
    let term = term.to_ascii_lowercase();
    let stem = stem_simple(&term);
    if !stopword(&term) {
        if stem != term && !stopword(&stem) {
            out.push(term);
            out.push(stem);
        } else {
            out.push(term);
        }
    }
}

/// Splits code and prose into lowercased subtokens and retains underscore compounds.
pub fn split_ident_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in identifiers(text) {
        for part in word.split('_').filter(|part| !part.is_empty()) {
            let bytes = part.as_bytes();
            let mut start = 0;
            for i in 1..bytes.len() {
                let prev = bytes[i - 1];
                let cur = bytes[i];
                let boundary = prev.is_ascii_digit() != cur.is_ascii_digit()
                    || (cur.is_ascii_uppercase()
                        && (prev.is_ascii_lowercase()
                            || bytes.get(i + 1).is_some_and(u8::is_ascii_lowercase)));
                if boundary {
                    push_token(&mut out, &part[start..i]);
                    start = i;
                }
            }
            push_token(&mut out, &part[start..]);
        }
        if word.contains('_') {
            push_token(&mut out, word);
        }
    }
    out
}

pub(super) struct KnownPaths<'a> {
    exact: HashMap<&'a str, &'a str>,
    basenames: HashMap<&'a str, Option<&'a str>>,
}

impl<'a> KnownPaths<'a> {
    pub(super) fn new(paths: impl IntoIterator<Item = &'a str>) -> Self {
        let mut known = Self {
            exact: HashMap::new(),
            basenames: HashMap::new(),
        };
        for path in paths {
            if known.exact.insert(path, path).is_some() {
                continue;
            }
            let basename = path.rsplit('/').next().unwrap_or(path);
            known
                .basenames
                .entry(basename)
                .and_modify(|p| *p = None)
                .or_insert(Some(path));
        }
        known
    }

    pub(super) fn resolve(&self, token: &str, allow_basename: bool) -> Option<FileAnchor> {
        let (token, explicit_relative) = token
            .strip_prefix("./")
            .map_or((token, false), |p| (p, true));
        let (path, lines) = token
            .rsplit_once(':')
            .and_then(|(path, range)| Some((path, Some(LineRange::parse(range)?))))
            .unwrap_or((token, None));
        let path = if allow_basename && !explicit_relative && !path.contains('/') {
            self.basenames.get(path).copied().flatten()
        } else {
            self.exact.get(path).copied()
        }?;
        Some(FileAnchor {
            path: path.to_owned(),
            lines,
        })
    }

    pub(super) fn mentions(&self, text: &str, allow_basename: bool) -> BTreeSet<FileAnchor> {
        // Inline code and Markdown link destinations can contain spaces.
        let backticked = text.split('`').skip(1).step_by(2);
        let links = text.split("](").skip(1).filter_map(|tail| {
            let (target, _) = tail.split_once(')')?;
            Some(target.trim_matches(['<', '>']))
        });
        let words = text.split_whitespace().map(trim_mention);
        backticked
            .chain(links)
            .chain(words)
            .filter_map(|token| self.resolve(token, allow_basename))
            .collect()
    }
}

fn trim_mention(word: &str) -> &str {
    word.trim_matches([
        '`', '\'', '"', '(', ')', '[', ']', '<', '>', ',', ';', '!', '?',
    ])
    .trim_end_matches(['.', ':'])
}

fn without_large_fences(text: &str) -> String {
    let mut out = String::new();
    let mut fence = None;
    let mut body = String::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some((marker, width)) = fence {
            let count = trimmed.chars().take_while(|c| *c == marker).count();
            if count >= width && trimmed[count..].trim().is_empty() {
                if body.chars().count() <= 200 {
                    out.push_str(&body);
                }
                fence = None;
                body.clear();
            } else if body.chars().count() <= 200 {
                body.push_str(line);
                body.push('\n');
            }
        } else if let Some(marker @ ('`' | '~')) = trimmed.chars().next() {
            let count = trimmed.chars().take_while(|c| *c == marker).count();
            if count >= 3 {
                fence = Some((marker, count));
            } else {
                out.push_str(line);
                out.push('\n');
            }
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if fence.is_some() && body.chars().count() <= 200 {
        out.push_str(&body);
    }
    out
}

fn strip_role_directives(prompt: &str) -> &str {
    let mut rest = prompt.trim_start();
    let mut found = false;
    while let Some(token) = rest.split_whitespace().next() {
        if crate::parser::parse_tokens(token).roles.is_empty() {
            if found && matches!(token.to_ascii_lowercase().as_str(), "and" | "&" | ",") {
                let after = rest[token.len()..].trim_start();
                if after
                    .split_whitespace()
                    .next()
                    .is_some_and(|word| !crate::parser::parse_tokens(word).roles.is_empty())
                {
                    rest = after;
                    continue;
                }
            }
            break;
        }
        found = true;
        rest = rest[token.len()..].trim_start();
        if token.ends_with(':') {
            break;
        }
    }
    rest
}

fn specific_identifier(word: &str) -> bool {
    word.contains('_')
        || word
            .as_bytes()
            .windows(2)
            .any(|p| p[0].is_ascii_lowercase() && p[1].is_ascii_uppercase())
        || word.as_bytes().windows(3).any(|p| {
            p[0].is_ascii_uppercase() && p[1].is_ascii_uppercase() && p[2].is_ascii_lowercase()
        })
}

/// Extracts explicit anchors and weighted terms. The caller supplies only explicitly cited text.
pub fn extract_prompt_query(
    prompt: &str,
    cited_texts: &[&str],
    known_files: &[&str],
) -> PromptQuery {
    let paths = KnownPaths::new(known_files.iter().copied());
    let prompt = without_large_fences(strip_role_directives(prompt));
    let mut query = PromptQuery::default();
    let mut anchors = paths.mentions(&prompt, true);
    for word in prompt.split_whitespace() {
        if !trim_mention(word)
            .strip_prefix('#')
            .is_some_and(|id| id.parse::<i64>().is_ok())
        {
            query.add_text(word, 1.0);
        }
    }
    for code in prompt.split('`').skip(1).step_by(2) {
        if code.len() <= 80
            && code.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && code.chars().all(identifier_char)
        {
            query.add_text(code, 3.0);
        }
    }
    for tail in prompt.split('[').skip(1) {
        if let Some((section, after)) = tail.split_once(']') {
            if !after.starts_with('(')
                && section.split('.').all(|part| {
                    !part.is_empty() && part.chars().all(|c| identifier_char(c) || c == '-')
                })
            {
                query.add_text(section, 3.0);
            }
        }
    }
    for cited in cited_texts {
        let cited = without_large_fences(cited);
        anchors.extend(paths.mentions(&cited, true));
        for code in cited.split('`').skip(1).step_by(2) {
            if code.len() <= 200 && !code.contains('\n') && code.contains(char::is_whitespace) {
                query.add_text(code, 0.6);
            }
        }
        for line in cited.lines() {
            let lower = line.to_ascii_lowercase();
            if let Some(start) = ["error:", "failed:", "exception:", "panic:"]
                .iter()
                .filter_map(|label| lower.find(label).map(|i| i + label.len()))
                .min()
            {
                query.add_text(&line[start..], 0.6);
            }
            for word in identifiers(line).filter(|word| specific_identifier(word)) {
                query.add_text(word, 0.6);
            }
            for word in line
                .split_whitespace()
                .map(trim_mention)
                .filter(|word| word.contains('/'))
            {
                query.add_text(word, 0.6);
            }
        }
    }
    for anchor in &anchors {
        query.add_text(&anchor.path, 3.0);
    }
    query.anchors = anchors.into_iter().collect();
    query
}
