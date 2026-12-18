//! Deterministic, bounded one-hop symbol relationship index.
//!
//! Pure syntactic/lexical extraction and reverse-reference impact queries.
//! Does not read thread history, usage profile, `cochange_edges`, or `git_commits`
//! (isolated-review safe).

use super::symbols::is_test_file;
use super::SymbolSpan;
use crate::config::EntryPointsConfig;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Current version of the relation extraction rules and index format.
pub const RELATION_EXTRACTOR_VERSION: u32 = 3;

/// Maximum postings retained per identifier before marking it overflowed.
pub const MAX_POSTINGS_PER_IDENT: usize = 64;

/// Maximum total postings retained across the entire index before truncating.
pub const MAX_POSTINGS_TOTAL: usize = 400_000;

/// Kind of occurrence for an identifier in a file.
///
/// Ordered by evidence strength for ranking: `Import > TestReference > Lexical`
/// (`Definition` is the anchor, never a consumer).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum RelationKind {
    Definition,
    Import,
    TestReference,
    Lexical,
}

impl RelationKind {
    /// Per-line precedence when merging multiple occurrences on the same line.
    fn line_priority(self) -> u8 {
        match self {
            Self::Definition => 4,
            Self::Import => 3,
            Self::TestReference => 2,
            Self::Lexical => 1,
        }
    }

    /// Evidence strength for ranking consumer rows in `impact`.
    fn impact_strength(self) -> u8 {
        match self {
            Self::Import => 3,
            Self::TestReference => 2,
            Self::Lexical => 1,
            Self::Definition => 0,
        }
    }
}

/// A single identifier occurrence within `RelationIndex::files`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(from = "(u32, u32, RelationKind)", into = "(u32, u32, RelationKind)")]
pub struct Posting {
    pub file: u32,
    pub line: u32,
    pub kind: RelationKind,
}

impl From<(u32, u32, RelationKind)> for Posting {
    fn from((file, line, kind): (u32, u32, RelationKind)) -> Self {
        Self { file, line, kind }
    }
}

impl From<Posting> for (u32, u32, RelationKind) {
    fn from(posting: Posting) -> Self {
        (posting.file, posting.line, posting.kind)
    }
}

/// Deterministic, bounded reverse-reference index over repository files.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelationIndex {
    pub extractor_version: u32,
    pub policy_fingerprint: String,
    pub files: Vec<String>,
    pub postings: BTreeMap<String, Vec<Posting>>,
    pub overflow: BTreeSet<String>,
    pub truncated_files: usize,
    pub complete: bool,
}

/// Which side of a diff a changed symbol comes from.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChangeSide {
    Old,
    New,
}

/// A changed symbol declaration passed to `RelationIndex::impact`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChangedSymbol {
    pub name: String,
    pub side: ChangeSide,
}

/// A single one-hop consumer row returned by `RelationIndex::impact`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImpactRow {
    pub path: String,
    pub line: u32,
    pub kind: RelationKind,
    pub symbol: String,
}

/// Result of a pure one-hop `RelationIndex::impact` query.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImpactResult {
    pub rows: Vec<ImpactRow>,
    pub omitted: usize,
    pub ambiguous: Vec<String>,
    pub overflowed: Vec<String>,
    pub complete: bool,
}

const STOPLIST: &[&str] = &[
    "fn", "let", "pub", "use", "mod", "impl", "struct", "enum", "self", "Self", "return", "const",
    "static", "mut", "ref", "async", "await", "where", "type", "trait", "def", "class", "import",
    "from", "export", "function", "var", "true", "false", "None", "Some", "Ok", "Err", "String",
    "Vec", "Option", "Result", "new", "the", "and",
];

pub(super) fn is_valid_ident(ident: &str) -> bool {
    ident.len() >= 3 && !STOPLIST.contains(&ident)
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn extract_line_idents(line: &str) -> Vec<&str> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if is_ident_start(bytes[i]) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_continue(bytes[i]) {
                i += 1;
            }
            let ident = &line[start..i];
            if is_valid_ident(ident) {
                out.push(ident);
            }
        } else {
            i += 1;
        }
    }
    out
}

pub fn bare_symbol_name(span_name: &str) -> Option<&str> {
    let stripped = span_name
        .strip_prefix("fn ")
        .or_else(|| span_name.strip_prefix("struct "))
        .or_else(|| span_name.strip_prefix("enum "))
        .or_else(|| span_name.strip_prefix("trait "))
        .or_else(|| span_name.strip_prefix("type "))
        .or_else(|| span_name.strip_prefix("const "))
        .or_else(|| span_name.strip_prefix("impl "))
        .or_else(|| span_name.strip_prefix("function "))
        .or_else(|| span_name.strip_prefix("class "))
        .or_else(|| span_name.strip_prefix("interface "))
        .or_else(|| span_name.strip_prefix("def "))
        .or_else(|| span_name.strip_prefix("func "))
        .unwrap_or(span_name)
        .trim();
    let bare = stripped.strip_suffix("()").unwrap_or(stripped);
    let bytes = bare.as_bytes();
    let valid_shape = !bytes.is_empty()
        && is_ident_start(bytes[0])
        && bytes[1..].iter().all(|&b| is_ident_continue(b));
    (valid_shape && is_valid_ident(bare)).then_some(bare)
}

fn is_import_line(trimmed: &str) -> bool {
    trimmed.starts_with("use ")
        || trimmed.starts_with("import ")
        || trimmed.starts_with("from ")
        || trimmed.starts_with("mod ")
        || trimmed.starts_with("require(")
        || trimmed.starts_with("#include")
}

/// Extract deterministic `(identifier, line, kind)` postings for a single file.
pub fn extract_relations(
    path: &str,
    text: &str,
    symbols: &[SymbolSpan],
) -> Vec<(String, u32, RelationKind)> {
    extract_relations_with_test_flag(path, text, symbols, is_test_file(path))
}

fn extract_relations_with_test_flag(
    path: &str,
    text: &str,
    symbols: &[SymbolSpan],
    file_is_test: bool,
) -> Vec<(String, u32, RelationKind)> {
    // Keyed by (line, identifier) so each (identifier, line) emits at most one posting
    // with the strongest RelationKind, in deterministic order.
    let mut best: BTreeMap<(u32, String), RelationKind> = BTreeMap::new();
    let mut insert = |line: u32, ident: &str, kind: RelationKind| {
        best.entry((line, ident.to_owned()))
            .and_modify(|existing| {
                if kind.line_priority() > existing.line_priority() {
                    *existing = kind;
                }
            })
            .or_insert(kind);
    };

    for span in symbols {
        if let Some(bare) = bare_symbol_name(&span.name) {
            if let Ok(line) = u32::try_from(span.start_line) {
                insert(line, bare, RelationKind::Definition);
            }
        }
    }

    let test_spans: Vec<(usize, usize)> = symbols
        .iter()
        .filter(|span| span.is_test)
        .map(|span| (span.start_line, span.end_line))
        .collect();

    let mut occurrence = |line: u32, ident: &str, import: bool| {
        let kind = if import {
            RelationKind::Import
        } else if file_is_test
            || test_spans
                .iter()
                .any(|&(start, end)| (start..=end).contains(&(line as usize)))
        {
            RelationKind::TestReference
        } else {
            RelationKind::Lexical
        };
        insert(line, ident, kind);
    };
    if super::ast::extract_ast_relations(path, text, &mut occurrence).is_none() {
        for (idx, raw_line) in text.lines().enumerate() {
            let Ok(line) = u32::try_from(idx + 1) else {
                break;
            };
            let import = is_import_line(raw_line.trim_start());
            for ident in extract_line_idents(raw_line) {
                occurrence(line, ident, import);
            }
        }
    }

    best.into_iter()
        .map(|((line, ident), kind)| (ident, line, kind))
        .collect()
}

/// Compute the SHA-256 hex fingerprint of the relation index policy settings.
pub fn policy_fingerprint(ignore_paths_hash: &str, cfg: &EntryPointsConfig) -> String {
    let payload = serde_json::to_vec(&(
        ignore_paths_hash,
        cfg.max_indexed_files,
        cfg.max_file_bytes,
        RELATION_EXTRACTOR_VERSION,
    ))
    .expect("relation policy fingerprint serializes");
    hex::encode(Sha256::digest(payload))
}

impl RelationIndex {
    /// Build a deterministic, bounded `RelationIndex` from pre-filtered file contents.
    pub fn build<'a>(
        files: impl Iterator<Item = (&'a str, &'a str, &'a [SymbolSpan], bool)>,
        policy_fingerprint: String,
    ) -> Self {
        Self::build_extracted(
            files.map(|(path, text, symbols, file_is_test)| {
                (
                    path,
                    extract_relations_with_test_flag(path, text, symbols, file_is_test),
                )
            }),
            policy_fingerprint,
        )
    }

    /// Build a deterministic, bounded `RelationIndex` from pre-extracted file relations.
    ///
    /// Keeps postings only for identifiers that have at least one `Definition` posting in the
    /// build input (repo-defined symbols), filtering before per-identifier and total caps.
    pub fn build_extracted<'a>(
        files: impl Iterator<Item = (&'a str, Vec<(String, u32, RelationKind)>)>,
        policy_fingerprint: String,
    ) -> Self {
        let mut entries: Vec<(&'a str, Vec<(String, u32, RelationKind)>)> = files.collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));

        let mut defined_idents: HashSet<&str> = HashSet::new();
        for (_path, rels) in &entries {
            for (ident, _line, kind) in rels {
                if *kind == RelationKind::Definition {
                    defined_idents.insert(ident.as_str());
                }
            }
        }

        let files_vec: Vec<String> = entries.iter().map(|e| e.0.to_owned()).collect();
        let mut postings: BTreeMap<String, Vec<Posting>> = BTreeMap::new();
        let mut overflow = BTreeSet::new();
        let mut total_postings = 0usize;
        let mut truncated_files = 0usize;
        let mut complete = true;

        'files: for (file_idx, (_path, rels)) in entries.iter().enumerate() {
            let file_u32 = u32::try_from(file_idx).expect("indexed file count fits in u32");
            for (ident, line, kind) in rels {
                if !defined_idents.contains(ident.as_str()) {
                    continue;
                }
                if total_postings >= MAX_POSTINGS_TOTAL {
                    complete = false;
                    truncated_files = entries.len() - file_idx;
                    break 'files;
                }
                if overflow.contains(ident.as_str()) {
                    continue;
                }
                let list = postings.entry(ident.clone()).or_default();
                if list.len() >= MAX_POSTINGS_PER_IDENT {
                    overflow.insert(ident.clone());
                    continue;
                }
                list.push(Posting {
                    file: file_u32,
                    line: *line,
                    kind: *kind,
                });
                total_postings += 1;
            }
        }

        for list in postings.values_mut() {
            list.sort_by(|a, b| {
                a.file
                    .cmp(&b.file)
                    .then_with(|| a.line.cmp(&b.line))
                    .then_with(|| a.kind.cmp(&b.kind))
            });
        }

        Self {
            extractor_version: RELATION_EXTRACTOR_VERSION,
            policy_fingerprint,
            files: files_vec,
            postings,
            overflow,
            truncated_files,
            complete,
        }
    }

    /// Return a new `RelationIndex` with dirty/untracked/deleted/renamed file changes overlaid.
    ///
    /// Never mutates `self`. `Some((text, symbols, is_test))` replaces or adds that path's
    /// postings; `None` deletes that path's postings. Overflow and total caps are re-applied.
    ///
    /// Identifiers defined in overlay files keep their postings from those files, and
    /// identifiers already defined in `self` stay covered; unchanged base files are not
    /// rescanned for newly defined overlay symbols (a new symbol has no pre-existing consumers
    /// at HEAD).
    pub fn with_overlay(
        &self,
        changes: &BTreeMap<String, Option<(String, Vec<SymbolSpan>, bool)>>,
    ) -> Self {
        let mut new_files: BTreeSet<String> = self
            .files
            .iter()
            .filter(|path| !changes.contains_key(path.as_str()))
            .cloned()
            .collect();
        for (path, change) in changes {
            if change.is_some() {
                new_files.insert(path.clone());
            }
        }
        let files_vec: Vec<String> = new_files.into_iter().collect();
        let new_index_by_path: HashMap<&str, u32> = files_vec
            .iter()
            .enumerate()
            .map(|(idx, path)| {
                (
                    path.as_str(),
                    u32::try_from(idx).expect("file index fits u32"),
                )
            })
            .collect();

        let old_to_new: Vec<Option<u32>> = self
            .files
            .iter()
            .map(|path| {
                if changes.contains_key(path.as_str()) {
                    None
                } else {
                    new_index_by_path.get(path.as_str()).copied()
                }
            })
            .collect();

        let mut merged: BTreeMap<String, Vec<Posting>> = BTreeMap::new();
        for (ident, list) in &self.postings {
            let mut kept = Vec::new();
            for p in list {
                if let Some(new_file) = old_to_new.get(p.file as usize).copied().flatten() {
                    kept.push(Posting {
                        file: new_file,
                        line: p.line,
                        kind: p.kind,
                    });
                }
            }
            if !kept.is_empty() {
                merged.insert(ident.clone(), kept);
            }
        }

        let mut extracted_changes: Vec<(u32, Vec<(String, u32, RelationKind)>)> = Vec::new();
        for (path, change) in changes {
            if let Some((text, symbols, file_is_test)) = change {
                let file_u32 = new_index_by_path[path.as_str()];
                extracted_changes.push((
                    file_u32,
                    extract_relations_with_test_flag(path, text, symbols, *file_is_test),
                ));
            }
        }
        let overlay_defined: HashSet<&str> = extracted_changes
            .iter()
            .flat_map(|(_, rels)| rels.iter())
            .filter(|(_, _, kind)| *kind == RelationKind::Definition)
            .map(|(ident, _, _)| ident.as_str())
            .collect();

        for (file_u32, rels) in &extracted_changes {
            for (ident, line, kind) in rels {
                if !self.postings.contains_key(ident.as_str())
                    && !self.overflow.contains(ident.as_str())
                    && !overlay_defined.contains(ident.as_str())
                {
                    continue;
                }
                merged.entry(ident.clone()).or_default().push(Posting {
                    file: *file_u32,
                    line: *line,
                    kind: *kind,
                });
            }
        }

        let mut postings: BTreeMap<String, Vec<Posting>> = BTreeMap::new();
        let mut overflow = self.overflow.clone();
        let mut total_postings = 0usize;
        let mut complete = self.complete;
        let mut truncated_files = self.truncated_files;

        for (ident, mut list) in merged {
            list.sort_by(|a, b| {
                a.file
                    .cmp(&b.file)
                    .then_with(|| a.line.cmp(&b.line))
                    .then_with(|| a.kind.cmp(&b.kind))
            });
            let was_overflow = self.overflow.contains(&ident);
            if was_overflow || list.len() > MAX_POSTINGS_PER_IDENT {
                list.truncate(MAX_POSTINGS_PER_IDENT);
                overflow.insert(ident.clone());
            }
            let remaining = MAX_POSTINGS_TOTAL.saturating_sub(total_postings);
            if remaining == 0 {
                complete = false;
                truncated_files = truncated_files.max(1);
                break;
            }
            if list.len() > remaining {
                list.truncate(remaining);
                complete = false;
                truncated_files = truncated_files.max(1);
            }
            total_postings += list.len();
            postings.insert(ident, list);
        }

        Self {
            extractor_version: self.extractor_version,
            policy_fingerprint: self.policy_fingerprint.clone(),
            files: files_vec,
            postings,
            overflow,
            truncated_files,
            complete,
        }
    }

    /// Return `true` only when the index matches the expected revision, fingerprint, and version.
    pub fn usable_for(
        &self,
        head_sha_expected: &str,
        snapshot_head: &str,
        fingerprint: &str,
    ) -> bool {
        !head_sha_expected.is_empty()
            && !snapshot_head.is_empty()
            && head_sha_expected == snapshot_head
            && self.policy_fingerprint == fingerprint
            && self.extractor_version == RELATION_EXTRACTOR_VERSION
    }

    /// Pure one-hop reverse-reference impact query.
    ///
    /// Does not read thread history, usage profile, `cochange_edges`, or `git_commits`
    /// (isolated-review safe).
    pub fn impact(
        &self,
        changed: &[ChangedSymbol],
        exclude_paths: &BTreeSet<String>,
        limit: usize,
    ) -> ImpactResult {
        let mut distinct_names: BTreeSet<&str> = BTreeSet::new();
        for sym in changed {
            let name = sym.name.trim();
            if !name.is_empty() {
                distinct_names.insert(name);
            }
        }

        let mut ambiguous = Vec::new();
        let mut overflowed = Vec::new();
        let mut file_matched_names: HashMap<u32, BTreeSet<&str>> = HashMap::new();
        let mut deduped: BTreeMap<(u32, u32), (RelationKind, &str)> = BTreeMap::new();

        for &name in &distinct_names {
            if self.overflow.contains(name) {
                overflowed.push(name.to_owned());
            }
            let Some(list) = self.postings.get(name) else {
                continue;
            };

            let mut def_files = BTreeSet::new();
            for p in list {
                if p.kind == RelationKind::Definition {
                    def_files.insert(p.file);
                } else {
                    let Some(path) = self.files.get(p.file as usize) else {
                        continue;
                    };
                    if exclude_paths.contains(path) {
                        continue;
                    }
                    file_matched_names.entry(p.file).or_default().insert(name);
                    deduped
                        .entry((p.file, p.line))
                        .and_modify(|(best_kind, best_sym)| {
                            if p.kind.impact_strength() > best_kind.impact_strength() {
                                *best_kind = p.kind;
                                *best_sym = name;
                            }
                        })
                        .or_insert((p.kind, name));
                }
            }
            if def_files.len() > 1 {
                ambiguous.push(name.to_owned());
            }
        }

        let mut candidates: Vec<(u32, u32, RelationKind, &str, usize)> = deduped
            .into_iter()
            .map(|((file, line), (kind, symbol))| {
                let name_count = file_matched_names.get(&file).map_or(0, BTreeSet::len);
                (file, line, kind, symbol, name_count)
            })
            .collect();

        candidates.sort_by(|a, b| {
            b.2.impact_strength()
                .cmp(&a.2.impact_strength())
                .then_with(|| b.4.cmp(&a.4))
                .then_with(|| self.files[a.0 as usize].cmp(&self.files[b.0 as usize]))
                .then_with(|| a.1.cmp(&b.1))
        });

        let total_candidates = candidates.len();
        let selected_indices: Vec<usize> = if limit == 0 {
            Vec::new()
        } else if candidates.len() <= limit {
            (0..candidates.len()).collect()
        } else if limit >= 2 {
            let has_test_in_top = candidates[..limit]
                .iter()
                .any(|c| c.2 == RelationKind::TestReference);
            if has_test_in_top {
                (0..limit).collect()
            } else if let Some(test_idx) = candidates[limit..]
                .iter()
                .position(|c| c.2 == RelationKind::TestReference)
                .map(|offset| offset + limit)
            {
                let mut idxs: Vec<usize> = (0..(limit - 1)).collect();
                idxs.push(test_idx);
                idxs
            } else {
                (0..limit).collect()
            }
        } else {
            (0..limit).collect()
        };

        let rows: Vec<ImpactRow> = selected_indices
            .into_iter()
            .map(|idx| {
                let (file, line, kind, symbol, _) = candidates[idx];
                ImpactRow {
                    path: self.files[file as usize].clone(),
                    line,
                    kind,
                    symbol: symbol.to_owned(),
                }
            })
            .collect();
        let omitted = total_candidates.saturating_sub(rows.len());

        ImpactResult {
            rows,
            omitted,
            ambiguous,
            overflowed,
            complete: self.complete,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry_points::extract_symbols;

    fn build_from_sources(files: &[(&str, &str)]) -> RelationIndex {
        let extracted: Vec<(&str, &str, Vec<SymbolSpan>, bool)> = files
            .iter()
            .map(|&(path, text)| {
                let syms = extract_symbols(path, text);
                (path, text, syms, is_test_file(path))
            })
            .collect();
        let cfg = EntryPointsConfig::default();
        let fp = policy_fingerprint("hash", &cfg);
        RelationIndex::build(
            extracted
                .iter()
                .map(|(p, t, s, is_t)| (*p, *t, s.as_slice(), *is_t)),
            fp,
        )
    }

    #[test]
    fn comments_and_literals_never_create_consumers() {
        let index = build_from_sources(&[
            ("def.rs", "fn Target() {}"),
            (
                "a.rs",
                "/* use Target; */ fn caller() { let x = r#\"Target\"#; }",
            ),
            ("a.ts", "import { Other /* Target */ } from 'Target';"),
            (
                "a.jsx",
                "// Target\nconst view = <div title='Target'>Target</div>;",
            ),
            ("a.py", "# import Target\nvalue = '''Target'''"),
            (
                "a.go",
                "package pkg\nimport \"Target\"\n// Target\nvar value = `Target`",
            ),
        ]);
        let postings = &index.postings["Target"];
        assert_eq!(postings.len(), 1);
        assert_eq!(postings[0].kind, RelationKind::Definition);
    }

    #[test]
    fn multiline_imports_use_identifier_lines() {
        for (path, source) in [
            ("a.rs", "use crate::foo::{\n Alpha,\n Beta,\n};"),
            ("a.ts", "import {\n Alpha,\n Beta,\n} from './a'"),
            ("a.mjs", "export {\n Alpha,\n Beta,\n} from './a'"),
            ("a.py", "from foo import (\n Alpha,\n Beta,\n)"),
            ("a.go", "package pkg\nimport (Alpha \"a\"\n Beta \"b\"\n)"),
        ] {
            let rows = extract_relations(path, source, &[]);
            for (name, line) in [("Alpha", 2), ("Beta", 3)] {
                assert!(
                    rows.contains(&(name.into(), line, RelationKind::Import)),
                    "{path} {rows:?}"
                );
            }
        }
    }

    #[test]
    fn nested_declarations_keep_complete_spans_and_test_scope() {
        let src = "#[cfg(test)]\nmod suite {\n impl Thing {\n fn check(\n &self\n ) { Target(); }\n }\n}\n#[tokio::test]\nasync fn second() {}\n#[async_std::test]\nasync fn third() {}\nfn normal() {}";
        let spans = extract_symbols("a.rs", src);
        assert_eq!(
            spans
                .iter()
                .map(|s| (s.name.as_str(), s.start_line, s.end_line, s.is_test))
                .collect::<Vec<_>>(),
            [
                ("impl Thing", 3, 7, true),
                ("fn check", 4, 6, true),
                ("fn second", 10, 10, true),
                ("fn third", 12, 12, true),
                ("fn normal", 13, 13, false)
            ]
        );
        assert!(extract_relations("a.rs", src, &spans).contains(&(
            "Target".into(),
            6,
            RelationKind::TestReference
        )));
    }

    #[test]
    fn recovered_tree_retains_declarations_and_calls() {
        let src = "fn first() { Alpha(); }\nfn broken() { let value = ; }\nfn last() { Beta(); }\nfn incomplete(";
        let symbols = extract_symbols("a.rs", src);
        let rows = extract_relations("a.rs", src, &symbols);
        for (name, call, line) in [("first", "Alpha", 1), ("last", "Beta", 3)] {
            assert!(rows.contains(&(name.into(), line, RelationKind::Definition)));
            assert!(rows.contains(&(call.into(), line, RelationKind::Lexical)));
        }
    }

    #[test]
    fn unsupported_grammars_retain_lexical_behavior() {
        for (path, src, names) in [
            ("a.toml", "[section]\nvalue = 'Target'", vec!["[section]"]),
            ("a.sh", "boot() {\n echo Target\n}", vec!["boot()"]),
            ("a.unknown", "heading\n# Target", vec![]),
        ] {
            let spans = extract_symbols(path, src);
            assert_eq!(
                spans.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
                names
            );
            assert!(extract_relations(path, src, &spans).contains(&(
                "Target".into(),
                2,
                RelationKind::Lexical
            )));
        }
    }

    #[test]
    fn mixed_grammar_index_is_byte_stable() {
        let files = [
            ("a.tsx", "export function Widget() { return <div/> }"),
            ("b.cts", "import { Widget } from './a'"),
            ("c.jsx", "const root = <Widget/>;"),
        ];
        let build = || serde_json::to_vec(&build_from_sources(&files)).unwrap();
        assert_eq!(build_from_sources(&files).postings["Widget"].len(), 3);
        assert_eq!(build(), build());
    }

    #[test]
    fn ambiguous_names_keep_all_consumers_and_report_ambiguous() {
        let index = build_from_sources(&[
            ("src/a.rs", "pub fn parse() {}\n"),
            ("src/b.rs", "pub fn parse() {}\n"),
            ("src/c.rs", "fn run() { parse(); }\n"),
            ("src/d.rs", "fn go() { parse(); }\n"),
        ]);
        let mut exclude = BTreeSet::new();
        exclude.insert("src/a.rs".to_owned());
        let res = index.impact(
            &[ChangedSymbol {
                name: "parse".into(),
                side: ChangeSide::New,
            }],
            &exclude,
            10,
        );
        assert_eq!(res.ambiguous, vec!["parse"]);
        let paths: Vec<&str> = res.rows.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, vec!["src/c.rs", "src/d.rs"]);
    }

    #[test]
    fn unchanged_consumer_import_ranks_and_excludes_changed_file() {
        let index = build_from_sources(&[
            ("src/a.rs", "pub fn load_config() {}\n"),
            ("src/b.rs", "use crate::a::load_config;\n"),
            ("src/c.rs", "fn main() { load_config(); }\n"),
        ]);
        let mut exclude = BTreeSet::new();
        exclude.insert("src/a.rs".to_owned());
        let res = index.impact(
            &[ChangedSymbol {
                name: "load_config".into(),
                side: ChangeSide::New,
            }],
            &exclude,
            10,
        );
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0].path, "src/b.rs");
        assert_eq!(res.rows[0].kind, RelationKind::Import);
        assert_eq!(res.rows[1].path, "src/c.rs");
        assert_eq!(res.rows[1].kind, RelationKind::Lexical);
    }

    #[test]
    fn test_only_reference_is_reserved_when_lexical_rows_exceed_limit() {
        let mut files = vec![
            ("src/a.rs", "pub fn target_fn() {}\n"),
            ("src/l1.rs", "fn f1() { target_fn(); }\n"),
            ("src/l2.rs", "fn f2() { target_fn(); }\n"),
            ("src/l3.rs", "fn f3() { target_fn(); }\n"),
            ("tests/x.rs", "fn test_it() { target_fn(); }\n"),
        ];
        // Ensure TestReference reservation works even if there were Import rows before it.
        files[1].1 = "use crate::a::target_fn;\n";
        files[2].1 = "use crate::a::target_fn;\n";
        let index = build_from_sources(&files);
        let mut exclude = BTreeSet::new();
        exclude.insert("src/a.rs".to_owned());
        let res = index.impact(
            &[ChangedSymbol {
                name: "target_fn".into(),
                side: ChangeSide::New,
            }],
            &exclude,
            2,
        );
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.omitted, 2);
        assert!(res
            .rows
            .iter()
            .any(|r| r.path == "tests/x.rs" && r.kind == RelationKind::TestReference));
    }

    #[test]
    fn deleted_definition_old_side_still_finds_consumers() {
        let index = build_from_sources(&[
            ("src/a.rs", "pub fn old_helper() {}\n"),
            ("src/c.rs", "fn caller() { old_helper(); }\n"),
        ]);
        let mut changes = BTreeMap::new();
        changes.insert("src/a.rs".to_owned(), None);
        let overlaid = index.with_overlay(&changes);
        let res = overlaid.impact(
            &[ChangedSymbol {
                name: "old_helper".into(),
                side: ChangeSide::Old,
            }],
            &BTreeSet::new(),
            10,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0].path, "src/c.rs");
        assert_eq!(res.rows[0].symbol, "old_helper");
    }

    #[test]
    fn rename_via_overlay_moves_postings_without_stale_rows() {
        let base = build_from_sources(&[
            ("src/old.rs", "pub fn moved_sym() {}\n"),
            ("src/consumer.rs", "fn use_it() { moved_sym(); }\n"),
        ]);
        let mut changes = BTreeMap::new();
        changes.insert("src/old.rs".to_owned(), None);
        let new_text = "pub fn moved_sym() {}\nfn extra() { moved_sym(); }\n".to_owned();
        let new_syms = extract_symbols("src/new.rs", &new_text);
        changes.insert("src/new.rs".to_owned(), Some((new_text, new_syms, false)));

        let overlaid = base.with_overlay(&changes);
        assert!(!overlaid.files.contains(&"src/old.rs".to_owned()));
        assert!(overlaid.files.contains(&"src/new.rs".to_owned()));

        let res = overlaid.impact(
            &[ChangedSymbol {
                name: "moved_sym".into(),
                side: ChangeSide::New,
            }],
            &BTreeSet::new(),
            10,
        );
        assert!(res.rows.iter().all(|r| r.path != "src/old.rs"));
        assert!(res.rows.iter().any(|r| r.path == "src/new.rs"));
        assert!(res.rows.iter().any(|r| r.path == "src/consumer.rs"));
    }

    #[test]
    fn dirty_overlay_adds_untracked_and_drops_deleted_files() {
        let base = build_from_sources(&[
            ("src/a.rs", "pub fn widget() {}\n"),
            ("src/b.rs", "fn dead() { widget(); }\n"),
        ]);
        let mut changes = BTreeMap::new();
        changes.insert("src/b.rs".to_owned(), None);
        let untracked = "fn fresh() { widget(); }\n".to_owned();
        let syms = extract_symbols("src/untracked.rs", &untracked);
        changes.insert(
            "src/untracked.rs".to_owned(),
            Some((untracked, syms, false)),
        );

        let overlaid = base.with_overlay(&changes);
        let mut exclude = BTreeSet::new();
        exclude.insert("src/a.rs".to_owned());
        let res = overlaid.impact(
            &[ChangedSymbol {
                name: "widget".into(),
                side: ChangeSide::New,
            }],
            &exclude,
            10,
        );
        let paths: Vec<&str> = res.rows.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, vec!["src/untracked.rs"]);
    }

    #[test]
    fn usable_for_rejects_stale_revision_or_fingerprint_mismatch() {
        let cfg = EntryPointsConfig::default();
        let fp = policy_fingerprint("hash1", &cfg);
        let index = RelationIndex::build(std::iter::empty(), fp.clone());

        assert!(index.usable_for("abc123", "abc123", &fp));
        assert!(!index.usable_for("abc123", "def456", &fp));
        assert!(!index.usable_for("", "abc123", &fp));
        assert!(!index.usable_for("abc123", "", &fp));
        assert!(!index.usable_for("abc123", "abc123", "other-fp"));

        let mut wrong_ver = index.clone();
        wrong_ver.extractor_version = RELATION_EXTRACTOR_VERSION + 1;
        assert!(!wrong_ver.usable_for("abc123", "abc123", &fp));
    }

    #[test]
    fn common_term_overflow_caps_at_64_and_reports_overflowed() {
        let mut body = String::from("pub fn common_sym() {}\n");
        for i in 0..80 {
            body.push_str(&format!("fn f{i}() {{ common_sym(); }}\n"));
        }
        let index = build_from_sources(&[
            ("src/many.rs", &body),
            ("src/other.rs", "fn caller() { common_sym(); }\n"),
        ]);
        assert!(index.overflow.contains("common_sym"));
        assert_eq!(index.postings["common_sym"].len(), MAX_POSTINGS_PER_IDENT);

        let res = index.impact(
            &[ChangedSymbol {
                name: "common_sym".into(),
                side: ChangeSide::New,
            }],
            &BTreeSet::new(),
            10,
        );
        assert_eq!(res.overflowed, vec!["common_sym"]);
    }

    #[test]
    fn deterministic_ordering_across_builds_and_shuffled_inputs() {
        let a = ("src/a.rs", "use crate::b::helper;\npub fn alpha() {}\n");
        let b = ("src/b.rs", "pub fn helper() {}\n");
        let c = ("tests/t.rs", "fn test_helper() { helper(); alpha(); }\n");

        let idx1 = build_from_sources(&[a, b, c]);
        let idx2 = build_from_sources(&[c, a, b]);
        let bytes1 = serde_json::to_vec(&idx1).unwrap();
        let bytes2 = serde_json::to_vec(&idx2).unwrap();
        assert_eq!(bytes1, bytes2);
    }

    #[test]
    fn overlay_removing_postings_from_overflowed_ident_preserves_overflow() {
        let mut many_body = String::from("pub fn hot_sym() {}\n");
        for i in 0..60 {
            many_body.push_str(&format!("fn f{i}() {{ hot_sym(); }}\n"));
        }
        let mut drop_body = String::new();
        for i in 0..10 {
            drop_body.push_str(&format!("fn d{i}() {{ hot_sym(); }}\n"));
        }
        let base =
            build_from_sources(&[("src/a_many.rs", &many_body), ("src/b_drop.rs", &drop_body)]);
        assert!(base.overflow.contains("hot_sym"));
        assert_eq!(base.postings["hot_sym"].len(), MAX_POSTINGS_PER_IDENT);

        let mut changes = BTreeMap::new();
        changes.insert("src/b_drop.rs".to_owned(), None);
        let overlaid = base.with_overlay(&changes);
        assert!(overlaid.postings["hot_sym"].len() < MAX_POSTINGS_PER_IDENT);
        assert!(overlaid.overflow.contains("hot_sym"));

        let res = overlaid.impact(
            &[ChangedSymbol {
                name: "hot_sym".into(),
                side: ChangeSide::New,
            }],
            &BTreeSet::new(),
            10,
        );
        assert_eq!(res.overflowed, vec!["hot_sym"]);
    }

    #[test]
    fn undefined_identifiers_produce_no_postings_while_repo_defined_does() {
        let index = build_from_sources(&[
            ("src/def.rs", "pub fn repo_defined() {}\n"),
            (
                "src/use_it.rs",
                "fn caller() {\n    let local_var = 1;\n    println!(\"{}\", local_var);\n    repo_defined();\n}\n",
            ),
        ]);
        assert!(!index.postings.contains_key("local_var"));
        assert!(!index.postings.contains_key("println"));
        assert!(index.postings.contains_key("repo_defined"));
        let res = index.impact(
            &[ChangedSymbol {
                name: "repo_defined".into(),
                side: ChangeSide::New,
            }],
            &BTreeSet::new(),
            10,
        );
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0].path, "src/use_it.rs");
        assert_eq!(res.rows[0].kind, RelationKind::Lexical);
    }

    #[test]
    fn posting_serializes_as_compact_array_and_round_trips() {
        let posting = Posting {
            file: 3,
            line: 10,
            kind: RelationKind::Lexical,
        };
        let json = serde_json::to_string(&posting).unwrap();
        assert_eq!(json, "[3,10,\"lexical\"]");
        let round_trip: Posting = serde_json::from_str(&json).unwrap();
        assert_eq!(round_trip, posting);
    }

    #[test]
    fn build_and_build_extracted_produce_identical_indexes() {
        let sources = [
            ("src/a.rs", "pub fn alpha() {}\n"),
            ("src/b.rs", "use crate::a::alpha;\nfn beta() { alpha(); }\n"),
        ];
        let cfg = EntryPointsConfig::default();
        let fp = policy_fingerprint("hash", &cfg);

        let via_build = build_from_sources(&sources);
        let extracted: Vec<(&str, Vec<(String, u32, RelationKind)>)> = sources
            .iter()
            .map(|&(path, text)| {
                let syms = extract_symbols(path, text);
                (path, extract_relations(path, text, &syms))
            })
            .collect();
        let via_extracted = RelationIndex::build_extracted(extracted.into_iter(), fp);
        assert_eq!(via_build, via_extracted);
    }

    #[test]
    #[ignore]
    fn benchmark_repo_relation_index_and_impact() {
        use crate::policy::{classify_path, PathPolicyStatus};
        use std::path::Path;
        use std::process::Command;
        use std::time::Instant;

        fn is_bench_policy_allowed(path: &str, ignore_paths: &[String]) -> bool {
            let lower = path.to_ascii_lowercase();
            let file_name = lower.rsplit('/').next().unwrap_or(&lower);
            let noisy = matches!(
                file_name,
                "cargo.lock" | "pnpm-lock.yaml" | "package-lock.json" | "yarn.lock"
            ) || file_name.ends_with(".min.js")
                || file_name.ends_with(".min.css")
                || file_name.ends_with(".map")
                || lower.starts_with("target/")
                || lower.contains("/target/")
                || lower.starts_with("web/dist/")
                || lower.contains("/web/dist/")
                || lower.starts_with("dist/")
                || lower.contains("/dist/");
            !path.is_empty()
                && !path.contains(['\\', '\0'])
                && !path.split('/').any(|part| {
                    part.is_empty()
                        || part == "."
                        || part == ".."
                        || part.eq_ignore_ascii_case(".git")
                        || part.to_ascii_lowercase().starts_with(".env")
                        || part.to_ascii_lowercase().contains(".min.")
                })
                && !lower.contains(".args0/state.db")
                && !noisy
                && classify_path(path, &[], ignore_paths) != PathPolicyStatus::Ignored
        }

        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let repo_root = manifest_dir.parent().unwrap().parent().unwrap();
        let project_cfg = crate::config::ProjectConfig::load_or_default(repo_root)
            .unwrap_or_else(|_| crate::config::ProjectConfig::default_for_project(repo_root));
        let cfg = &project_cfg.optimizer.entry_points;

        let ls_out = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["ls-tree", "-rlz", "HEAD"])
            .output()
            .expect("git ls-tree succeeds");
        assert!(ls_out.status.success(), "git ls-tree failed");

        let mut collected: Vec<(String, Vec<(String, u32, RelationKind)>)> = Vec::new();
        for row in ls_out.stdout.split(|&b| b == 0).filter(|r| !r.is_empty()) {
            let Ok(row) = std::str::from_utf8(row) else {
                continue;
            };
            let Some((header, rel)) = row.split_once('\t') else {
                continue;
            };
            if !is_bench_policy_allowed(rel, &project_cfg.ignore_paths) {
                continue;
            }
            let mut fields = header.split_ascii_whitespace();
            if !matches!(fields.next(), Some("100644" | "100755")) || fields.next() != Some("blob")
            {
                continue;
            }
            let _oid = fields.next();
            let Ok(size) = fields.next().unwrap_or("0").parse::<usize>() else {
                continue;
            };
            if size > cfg.max_file_bytes {
                continue;
            }
            let Ok(bytes) = std::fs::read(repo_root.join(rel)) else {
                continue;
            };
            if bytes.iter().take(8192).any(|&b| b == 0) {
                continue;
            }
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            let syms = extract_symbols(rel, &text);
            let rels = extract_relations(rel, &text, &syms);
            collected.push((rel.to_owned(), rels));
            if collected.len() == cfg.max_indexed_files {
                break;
            }
        }

        let fp = policy_fingerprint("bench", &cfg);
        let t0 = Instant::now();
        let index = RelationIndex::build_extracted(
            collected.iter().map(|(p, rels)| (p.as_str(), rels.clone())),
            fp,
        );
        let relations_build_ms = t0.elapsed().as_millis();
        let serialized_bytes = serde_json::to_vec(&index).unwrap().len();
        let postings_count: usize = index.postings.values().map(Vec::len).sum();
        let overflow_count = index.overflow.len();

        let keys: Vec<&String> = index.postings.keys().collect();
        let mut latencies_us = Vec::with_capacity(200);
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let exclude = BTreeSet::new();
        for _ in 0..200 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let sym = keys[(state as usize) % keys.len()].clone();
            let q0 = Instant::now();
            let _ = index.impact(
                &[ChangedSymbol {
                    name: sym,
                    side: ChangeSide::New,
                }],
                &exclude,
                20,
            );
            latencies_us.push(q0.elapsed().as_micros());
        }
        latencies_us.sort_unstable();
        let p50_us = latencies_us[latencies_us.len() / 2];
        let p95_us = latencies_us[(latencies_us.len() * 95) / 100];

        println!(
            "BENCHMARK files={} relations_build_ms={} serialized_relations_bytes={} postings_count={} overflow_count={} impact_p50_us={} impact_p95_us={}",
            index.files.len(),
            relations_build_ms,
            serialized_bytes,
            postings_count,
            overflow_count,
            p50_us,
            p95_us,
        );
    }
}
