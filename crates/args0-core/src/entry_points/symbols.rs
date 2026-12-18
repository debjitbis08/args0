use super::{split_ident_tokens, IndexedFile, SymbolSpan};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Language {
    Rust,
    JavaScript,
    Python,
    Go,
    Toml,
    Shell,
    Other,
}

impl Language {
    fn of(path: &str) -> Self {
        match path.rsplit('.').next().unwrap_or("") {
            "rs" => Self::Rust,
            "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs" => Self::JavaScript,
            "py" => Self::Python,
            "go" => Self::Go,
            "toml" => Self::Toml,
            "sh" | "bash" | "zsh" => Self::Shell,
            _ => Self::Other,
        }
    }
}

pub fn is_test_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    path.split('/')
        .any(|part| matches!(part, "tests" | "__tests__" | "test"))
        || name.contains(".test.")
        || name.contains(".spec.")
        || name.ends_with("_test.go")
        || name.ends_with("_test.py")
        || (name.starts_with("test_") && name.ends_with(".py"))
}

#[derive(Default)]
struct LexState {
    block_comment_depth: usize,
    quote_end: Option<String>,
    escaped: bool,
}

impl LexState {
    /// Removes literals and comments before brace counting and header recognition.
    fn code(&mut self, line: &str, language: Language) -> String {
        if matches!(language, Language::Toml | Language::Other) {
            return line.to_owned();
        }
        let slash_comments = matches!(
            language,
            Language::Rust | Language::Go | Language::JavaScript
        );
        let mut code = String::new();
        let mut rest = line;
        while !rest.is_empty() {
            let c = rest.chars().next().unwrap();
            if self.block_comment_depth > 0 {
                if rest.starts_with("*/") {
                    self.block_comment_depth -= 1;
                    rest = &rest[2..];
                } else if language == Language::Rust && rest.starts_with("/*") {
                    self.block_comment_depth += 1;
                    rest = &rest[2..];
                } else {
                    rest = &rest[c.len_utf8()..];
                }
                continue;
            }
            if let Some(end) = &self.quote_end {
                if self.escaped {
                    self.escaped = false;
                } else if rest.starts_with(end) {
                    rest = &rest[end.len()..];
                    self.quote_end = None;
                    continue;
                } else if c == '\\' && matches!(end.as_str(), "\"" | "'" | "\"\"\"" | "'''") {
                    self.escaped = true;
                }
                rest = &rest[c.len_utf8()..];
                continue;
            }
            if (slash_comments && rest.starts_with("//"))
                || (!slash_comments
                    && (c == '#'
                        && (language != Language::Shell
                            || code.is_empty()
                            || code.ends_with(char::is_whitespace))))
            {
                break;
            }
            if slash_comments && rest.starts_with("/*") {
                self.block_comment_depth = 1;
                code.push(' ');
                rest = &rest[2..];
                continue;
            }
            if language == Language::Rust && c == 'r' {
                let hashes = rest[1..].bytes().take_while(|&b| b == b'#').count();
                if rest.as_bytes().get(1 + hashes) == Some(&b'"') {
                    self.quote_end = Some(format!("\"{}", "#".repeat(hashes)));
                    code.push(' ');
                    rest = &rest[2 + hashes..];
                    continue;
                }
            }
            let quote = match c {
                '"' | '\''
                    if language == Language::Python
                        && rest.starts_with(&c.to_string().repeat(3)) =>
                {
                    Some(c.to_string().repeat(3))
                }
                // A Rust lifetime or loop label begins with an apostrophe, but has no closing one.
                '\'' if language == Language::Rust
                    && !rest[1..].starts_with('\\')
                    && !rest[1..]
                        .chars()
                        .next()
                        .is_some_and(|ch| rest[1 + ch.len_utf8()..].starts_with('\'')) =>
                {
                    None
                }
                '"' | '\'' => Some(c.to_string()),
                '`' if matches!(
                    language,
                    Language::Go | Language::JavaScript | Language::Shell
                ) =>
                {
                    Some(c.to_string())
                }
                _ => None,
            };
            if let Some(quote) = quote {
                rest = &rest[quote.len()..];
                self.quote_end = Some(quote);
                code.push(' ');
            } else {
                code.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
        self.escaped = false;
        code
    }
}

fn identifier(text: &str) -> &str {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .next()
        .unwrap_or("")
}

fn keyword(text: &str) -> (&str, &str) {
    text.split_once(char::is_whitespace)
        .map(|(word, rest)| (word, rest.trim_start()))
        .unwrap_or((text, ""))
}

fn strip_modifiers<'a>(mut text: &'a str, modifiers: &[&str]) -> &'a str {
    loop {
        let (word, rest) = keyword(text);
        if !modifiers.contains(&word) {
            return text;
        }
        text = rest;
    }
}

fn rust_header(mut text: &str) -> (&str, &str) {
    if let Some(rest) = text
        .strip_prefix("pub(")
        .and_then(|rest| rest.split_once(')'))
    {
        text = rest.1.trim_start();
    }
    let text = strip_modifiers(text, &["pub", "async", "unsafe", "extern", "default"]);
    let (kind, rest) = keyword(text);
    match kind {
        "const" => {
            let rest = strip_modifiers(rest, &["async", "unsafe", "extern"]);
            if let Some(rest) = rest.strip_prefix("fn ") {
                ("fn", identifier(rest.trim_start()))
            } else {
                ("const", identifier(rest))
            }
        }
        "fn" | "struct" | "enum" | "trait" | "type" | "mod" => (kind, identifier(rest)),
        "impl" => ("impl", rest.split(['{', ';']).next().unwrap_or("").trim()),
        _ if text.starts_with("impl<") => (
            "impl",
            text[4..].split(['{', ';']).next().unwrap_or("").trim(),
        ),
        _ => ("", ""),
    }
}

fn symbol_header(line: &str, language: Language, depth: usize) -> Option<(String, bool)> {
    let (kind, name) = match language {
        Language::Rust => rust_header(line),
        Language::JavaScript if depth == 0 => {
            let (kind, rest) = keyword(strip_modifiers(
                line,
                &["export", "default", "declare", "abstract", "async"],
            ));
            match kind {
                "function" | "class" | "interface" | "type" => {
                    (kind, identifier(rest.trim_start_matches('*').trim_start()))
                }
                "const" if rest.contains('=') => (kind, identifier(rest)),
                _ => return None,
            }
        }
        Language::Python => {
            let (kind, rest) = keyword(strip_modifiers(line, &["async"]));
            if !matches!(kind, "def" | "class") {
                return None;
            }
            (kind, identifier(rest))
        }
        Language::Go if depth == 0 => {
            let (kind, rest) = keyword(line);
            match kind {
                "func" => {
                    let rest = if rest.starts_with('(') {
                        rest.split_once(')')?.1.trim_start()
                    } else {
                        rest
                    };
                    (kind, identifier(rest))
                }
                "type" => {
                    let (name, rest) = keyword(rest);
                    if !matches!(
                        rest.split([' ', '{', '\t']).next(),
                        Some("struct" | "interface")
                    ) {
                        return None;
                    }
                    (kind, name)
                }
                _ => return None,
            }
        }
        Language::Toml => {
            let header = line.split('#').next()?.trim_end();
            return (header.starts_with('[')
                && header.ends_with(']')
                && !header.trim_matches(['[', ']']).trim().is_empty())
            .then(|| (header.to_owned(), false));
        }
        Language::Shell => {
            let line = strip_modifiers(line, &["function"]);
            let name = identifier(line);
            if !line[name.len()..]
                .trim_start()
                .strip_prefix('(')
                .is_some_and(|rest| rest.trim_start().starts_with(')'))
            {
                return None;
            }
            ("", name)
        }
        _ => return None,
    };
    if name.is_empty() || kind == "mod" {
        return None;
    }
    let test = (language == Language::Python && kind == "def" && name.starts_with("test_"))
        || (language == Language::Go && kind == "func" && name.starts_with("Test"));
    let name = if kind.is_empty() {
        format!("{name}()")
    } else {
        format!("{kind} {name}")
    };
    Some((name, test))
}

#[derive(Clone, Copy)]
struct Scope {
    symbol: Option<usize>,
    is_test: bool,
}

pub(super) struct Scan {
    pub(super) symbols: Vec<SymbolSpan>,
    pub(super) test_lines: Vec<bool>,
}

fn scan(path: &str, text: &str) -> Scan {
    if let Some(scan) = super::ast::extract_ast_symbols(path, text) {
        return scan;
    }
    let language = Language::of(path);
    let file_is_test = is_test_file(path);
    let mut out = Scan {
        symbols: Vec::new(),
        test_lines: Vec::new(),
    };
    let mut lexical = LexState::default();
    let mut braces: Vec<Scope> = Vec::new();
    let mut python: Vec<(usize, Scope)> = Vec::new();
    let mut pending: Option<Scope> = None;
    let mut test_attribute_start = None;
    let mut previous: Option<usize> = None;
    for (index, raw) in text.lines().enumerate() {
        let line_no = index + 1;
        let code = lexical.code(raw, language);
        let line = code.trim();
        let indent = code.len() - code.trim_start().len();
        if language == Language::Python && !line.is_empty() {
            while python.last().is_some_and(|(level, _)| *level >= indent) {
                if let Some((
                    _,
                    Scope {
                        symbol: Some(symbol),
                        ..
                    },
                )) = python.pop()
                {
                    out.symbols[symbol].end_line = line_no - 1;
                }
            }
        }
        let mut test = file_is_test
            || braces.iter().any(|scope| scope.is_test)
            || python.iter().any(|(_, scope)| scope.is_test)
            || pending.is_some_and(|scope| scope.is_test);
        let attribute = language == Language::Rust && line.starts_with("#[");
        if attribute {
            let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
            if matches!(compact.as_str(), "#[test]" | "#[cfg(test)]")
                || compact.ends_with("::test]")
            {
                test_attribute_start.get_or_insert(index);
            }
        }
        let attribute_applies = !attribute && !line.is_empty() && test_attribute_start.is_some();
        test |= attribute_applies || test_attribute_start.is_some();
        if let Some((name, symbol_is_test)) = symbol_header(line, language, braces.len()) {
            if let Some(symbol) = previous.take() {
                out.symbols[symbol].end_line = line_no - 1;
            }
            if let Some(Scope {
                symbol: Some(symbol),
                ..
            }) = pending.take()
            {
                out.symbols[symbol].end_line = line_no - 1;
            }
            test |= symbol_is_test;
            let symbol = out.symbols.len();
            out.symbols.push(SymbolSpan {
                name,
                start_line: line_no,
                end_line: line_no,
                is_test: test,
            });
            let scope = Scope {
                symbol: Some(symbol),
                is_test: test,
            };
            match language {
                Language::Toml => previous = Some(symbol),
                Language::Python => python.push((indent, scope)),
                _ => pending = Some(scope),
            }
        } else if attribute_applies && language == Language::Rust && rust_header(line).0 == "mod" {
            pending = Some(Scope {
                symbol: None,
                is_test: true,
            });
        }
        if attribute_applies {
            test_attribute_start = None;
        }
        if matches!(
            language,
            Language::Rust | Language::Go | Language::JavaScript | Language::Shell
        ) && !attribute
        {
            for c in line.chars() {
                match c {
                    '{' => braces.push(pending.take().unwrap_or(Scope {
                        symbol: None,
                        is_test: false,
                    })),
                    '}' => {
                        if let Some(Scope {
                            symbol: Some(symbol),
                            ..
                        }) = braces.pop()
                        {
                            out.symbols[symbol].end_line = line_no;
                        }
                    }
                    ';' => {
                        if let Some(Scope {
                            symbol: Some(symbol),
                            ..
                        }) = pending.take()
                        {
                            out.symbols[symbol].end_line = line_no;
                        }
                    }
                    _ => {}
                }
            }
        }
        out.test_lines.push(test);
    }
    let eof = out.test_lines.len();
    for scope in braces
        .into_iter()
        .chain(python.into_iter().map(|(_, scope)| scope))
        .chain(pending)
    {
        if let Some(symbol) = scope.symbol {
            out.symbols[symbol].end_line = eof;
        }
    }
    if let Some(symbol) = previous {
        out.symbols[symbol].end_line = eof;
    }
    for i in 1..out.symbols.len() {
        let boundary = out.symbols[i].start_line - 1;
        out.symbols[i - 1].end_line = out.symbols[i - 1].end_line.min(boundary);
    }
    out
}

pub fn extract_symbols(path: &str, text: &str) -> Vec<SymbolSpan> {
    scan(path, text).symbols
}

fn add_terms(freq: &mut HashMap<String, u32>, text: &str) {
    for term in split_ident_tokens(text) {
        let count = freq.entry(term).or_default();
        *count = count.saturating_add(1);
    }
}

impl IndexedFile {
    /// Indexes verified in-memory file contents. Repository access and filtering belong to callers.
    pub fn from_text(path: &str, text: &str) -> Self {
        let Scan {
            symbols,
            test_lines,
        } = scan(path, text);
        let mut term_freqs = HashMap::new();
        let mut test_term_freqs = HashMap::new();
        for (line, is_test) in text.lines().zip(&test_lines) {
            add_terms(
                if *is_test {
                    &mut test_term_freqs
                } else {
                    &mut term_freqs
                },
                line,
            );
        }
        let lines: Vec<_> = text.lines().collect();
        let symbol_term_freqs = symbols
            .iter()
            .map(|symbol| {
                let mut freq = HashMap::new();
                for n in symbol.start_line - 1..symbol.end_line {
                    if symbol.is_test || !test_lines[n] {
                        add_terms(&mut freq, lines[n]);
                    }
                }
                freq
            })
            .collect();
        let lower = path.to_ascii_lowercase();
        let basename = lower.rsplit('/').next().unwrap_or(&lower);
        Self {
            path: path.to_owned(),
            line_count: lines.len(),
            doc_len: term_freqs
                .values()
                .chain(test_term_freqs.values())
                .map(|&n| n as usize)
                .sum(),
            is_test_file: is_test_file(path),
            is_doc_file: lower.split('/').any(|part| matches!(part, "docs" | "doc"))
                || [".md", ".rst", ".txt", ".adoc"]
                    .iter()
                    .any(|ext| basename.ends_with(ext))
                || ["readme", "license", "changelog"].contains(&basename),
            is_hotspot: lines.len() > 500,
            path_tokens: split_ident_tokens(path),
            term_freqs,
            test_term_freqs,
            symbols,
            symbol_term_freqs,
        }
    }
}
