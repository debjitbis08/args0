//! Deterministic, in-memory repository indexing and navigation hints.

mod ast;
mod query;
mod relations;
mod review;
mod symbols;
pub(crate) mod working_set;

pub use query::{
    extract_prompt_query, split_ident_tokens, stem_simple, FileAnchor, LineRange, PromptQuery,
};
pub use relations::{
    bare_symbol_name, extract_relations, policy_fingerprint, ChangeSide, ChangedSymbol, ImpactResult, ImpactRow,
    Posting, RelationIndex, RelationKind, MAX_POSTINGS_PER_IDENT, MAX_POSTINGS_TOTAL,
    RELATION_EXTRACTOR_VERSION,
};
pub use review::{append_relation_rows, build_strategy_review_card};
pub use symbols::{extract_symbols, is_test_file};
pub use working_set::{
    evidence_reads, build_thread_working_set, evaluate_entry_points, profile_repo_usage, score_turn_outcome,
    TargetBasis, ThreadWorkingFile, ThreadWorkingSet, TurnOutcomeMetrics, WorkingSetSource,
};

use crate::config::EntryPointsConfig;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

pub const REPO_ANALYSIS_SCHEMA_VERSION: u32 = 2;
pub const ENTRY_POINT_EXPERIMENT_HASH_VERSION: &str = "entry-points-v1";

/// Deterministic arm for a cold turn's entry-point experiment assignment.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EntryPointExperimentArm {
    Control,
    Shadow,
    Active,
    Disabled,
}

/// Hash the versioned length-delimited assignment inputs into `0..100`.
///
/// Each UTF-8 string is prefixed with its byte length as a big-endian `u64`.
pub fn entry_point_experiment_bucket(
    experiment_id: &str,
    project_id: &str,
    conversation_id: &str,
) -> u8 {
    let mut hasher = Sha256::new();
    for part in [
        ENTRY_POINT_EXPERIMENT_HASH_VERSION,
        experiment_id,
        project_id,
        conversation_id,
    ] {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let first_eight: [u8; 8] = digest[..8].try_into().expect("sha256 is 32 bytes");
    (u64::from_be_bytes(first_eight) % 100) as u8
}

/// Assign a conversation to control, shadow, active or disabled.
///
/// `entry_points.enabled = false` always wins. Invalid experiment settings
/// fail closed to `Disabled`. Control is allocated first, then shadow, with
/// the remaining bucket range on the active arm.
pub fn assign_entry_point_experiment(
    cfg: &EntryPointsConfig,
    project_id: &str,
    conversation_id: &str,
) -> EntryPointExperimentArm {
    if !cfg.enabled || cfg.experiment.validate().is_err() {
        return EntryPointExperimentArm::Disabled;
    }
    let bucket = u16::from(entry_point_experiment_bucket(
        &cfg.experiment.id,
        project_id,
        conversation_id,
    ));
    let control = u16::from(cfg.experiment.control_pct);
    let shadow = u16::from(cfg.experiment.shadow_pct);
    if bucket < control {
        EntryPointExperimentArm::Control
    } else if bucket < control + shadow {
        EntryPointExperimentArm::Shadow
    } else {
        EntryPointExperimentArm::Active
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SignalWeights {
    pub bm25: f32,     // default: 1.5
    pub git: f32,      // default: 1.3
    pub history: f32,  // default: 0.8
    pub path: f32,     // default: 0.5
    pub cochange: f32, // default: 0.3
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SymbolSpan {
    pub name: String,
    pub start_line: usize,
    pub end_line: usize,
    /// True inside `#[cfg(test)]`, `*.test.*`, `/tests/`, or test functions.
    pub is_test: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexedFile {
    pub path: String,
    pub line_count: usize,
    pub doc_len: usize,
    pub is_test_file: bool,
    pub is_doc_file: bool,
    pub is_hotspot: bool,
    pub path_tokens: Vec<String>,
    pub term_freqs: HashMap<String, u32>,
    pub test_term_freqs: HashMap<String, u32>,
    pub symbols: Vec<SymbolSpan>,
    /// Body terms keyed by the corresponding index in `symbols`.
    #[serde(default)]
    pub symbol_term_freqs: Vec<HashMap<String, u32>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexedCommit {
    pub sha_short: String,
    pub subject: String,
    pub subject_tokens: Vec<String>,
    pub changed_files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadHistoryExample {
    pub conversation_id: String,
    pub prompt_tokens: Vec<String>,
    pub target_files: Vec<String>,
    pub finished_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RepoUsageProfile {
    pub turns_analyzed: usize,
    pub unique_reads: usize,
    pub unused_reads: usize,
    pub unused_read_pct: f32,
    pub avg_pre_edit_calls_cold: f32,
    pub avg_pre_edit_calls_warm: f32,
    #[serde(default)]
    pub avg_pre_edit_calls_cold_without_hints: Option<f32>,
    pub chunk_hunted_files: Vec<(String, usize)>,
    pub top_opening_commands: Vec<(String, usize)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BacktestSummary {
    pub evaluated_tasks: usize,
    pub hit_at_1: usize,
    pub hit_at_3: usize,
    pub hit_at_5: usize,
    pub mean_recall_at_5: f32,
    pub mean_precision_at_5: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstructionFileInventory {
    pub agents_md: bool,
    pub claude_md: bool,
    pub args0_memory_md: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoAnalysisSnapshot {
    pub schema_version: u32,
    pub generated_at: i64,
    pub head_sha: String,
    pub repo_branch: Option<String>,
    pub ignore_paths_hash: String,
    pub state_db_watermark_msg_id: i64,
    pub repo_orientation: String,
    pub instruction_files: InstructionFileInventory,
    pub indexed_files: Vec<IndexedFile>,
    pub doc_freq: HashMap<String, u32>,
    pub avg_doc_len: f32,
    pub git_commits: Vec<IndexedCommit>,
    pub cochange_edges: HashMap<String, Vec<(String, f32)>>,
    pub thread_history: Vec<ThreadHistoryExample>,
    pub usage_profile: RepoUsageProfile,
    pub calibrated_weights: SignalWeights,
    pub backtest_summary: BacktestSummary,
    pub build_ms: u64,
    #[serde(default)]
    pub relations: Option<RelationIndex>,
    #[serde(default)]
    pub relations_build_ms: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EntryPointMode {
    Turn0Index,
    ThreadWorkingSet,
    ReviewerDiff,
    Abstained,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntryPointCandidate {
    pub path: String,
    pub score: f32,
    pub symbols: Vec<SymbolSpan>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntryPointPlan {
    pub mode: EntryPointMode,
    pub markdown: String,
    pub predicted_files: Vec<String>,
    pub build_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnEntryPointTelemetry {
    pub mode: EntryPointMode,
    pub chars: usize,
    pub build_ms: u64,
    pub predicted_files: Vec<String>,
    pub hit_read_count: usize,
    pub hit_target_count: usize,
    pub hit_at_5: bool,
    pub precision_at_k: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precision_at_5: Option<f32>,
    pub pre_edit_tool_calls: u32,
}

impl Default for SignalWeights {
    fn default() -> Self {
        Self {
            bm25: 1.5,
            git: 1.3,
            history: 0.8,
            path: 0.5,
            cochange: 0.3,
        }
    }
}

impl Default for RepoAnalysisSnapshot {
    fn default() -> Self {
        Self {
            schema_version: REPO_ANALYSIS_SCHEMA_VERSION,
            generated_at: 0,
            head_sha: String::new(),
            repo_branch: None,
            ignore_paths_hash: String::new(),
            state_db_watermark_msg_id: 0,
            repo_orientation: String::new(),
            instruction_files: InstructionFileInventory {
                agents_md: false,
                claude_md: false,
                args0_memory_md: false,
            },
            indexed_files: Vec::new(),
            doc_freq: HashMap::new(),
            avg_doc_len: 0.0,
            git_commits: Vec::new(),
            cochange_edges: HashMap::new(),
            thread_history: Vec::new(),
            usage_profile: RepoUsageProfile::default(),
            calibrated_weights: SignalWeights::default(),
            backtest_summary: BacktestSummary::default(),
            build_ms: 0,
            relations: None,
            relations_build_ms: 0,
        }
    }
}

impl IndexedCommit {
    pub fn new(sha_short: String, subject: String, changed_files: Vec<String>) -> Self {
        let subject_tokens = split_ident_tokens(&subject);
        Self {
            sha_short,
            subject,
            subject_tokens,
            changed_files,
        }
    }
}

type SignalScores = BTreeMap<usize, f32>;
type SignalRanks = [Vec<usize>; 5];

fn sorted_scores(scores: &SignalScores, files: &[&IndexedFile]) -> Vec<usize> {
    let mut sorted: Vec<_> = scores
        .iter()
        .filter(|(_, score)| **score > 0.0)
        .map(|(&idx, &score)| (idx, score))
        .collect();
    sorted.sort_unstable_by(|&(a, x), &(b, y)| {
        y.total_cmp(&x)
            .then_with(|| files[a].path.cmp(&files[b].path))
    });
    sorted.into_iter().map(|(idx, _)| idx).collect()
}

fn idf(n: usize, df: u32) -> f32 {
    let df = (df as usize).min(n) as f32;
    ((n as f32 - df + 0.5) / (df + 0.5) + 1.0).ln()
}

fn overlap(query: &BTreeMap<String, f32>, terms: &[String]) -> f32 {
    terms
        .iter()
        .map(String::as_str)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter_map(|term| query.get(term))
        .sum()
}

impl RepoAnalysisSnapshot {
    pub fn orientation(&self, cfg: &EntryPointsConfig) -> Option<&str> {
        let orientation = self.repo_orientation.trim();
        (cfg.enabled && cfg.include_repo_orientation && !orientation.is_empty())
            .then_some(orientation)
    }

    /// Recompute corpus statistics after replacing the indexed files or recent commits.
    pub fn rebuild_statistics(&mut self, cfg: &EntryPointsConfig) {
        self.doc_freq.clear();
        for file in &self.indexed_files {
            for term in file.term_freqs.keys().chain(
                file.test_term_freqs
                    .keys()
                    .filter(|&term| !file.term_freqs.contains_key(term)),
            ) {
                *self.doc_freq.entry(term.clone()).or_default() += 1;
            }
        }
        self.avg_doc_len = self
            .indexed_files
            .iter()
            .map(|file| file.doc_len as f32)
            .sum::<f32>()
            / self.indexed_files.len().max(1) as f32;

        self.cochange_edges.clear();
        if !cfg.include_git_history {
            return;
        }
        let indexed: HashSet<_> = self
            .indexed_files
            .iter()
            .filter(|f| !f.is_doc_file)
            .map(|f| f.path.as_str())
            .collect();
        let mut counts = HashMap::<&str, u32>::new();
        let mut pairs = BTreeMap::<(&str, &str), u32>::new();
        for commit in self.git_commits.iter().take(cfg.git_log_depth) {
            // Large sweeping commits do not establish meaningful co-change affinity.
            if commit.changed_files.len() > 50 {
                continue;
            }
            let files: Vec<_> = commit
                .changed_files
                .iter()
                .map(String::as_str)
                .filter(|path| indexed.contains(path))
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            for (i, &a) in files.iter().enumerate() {
                *counts.entry(a).or_default() += 1;
                for &b in &files[i + 1..] {
                    *pairs.entry((a, b)).or_default() += 1;
                }
            }
        }
        for ((a, b), both) in pairs {
            let affinity = both as f32 / (counts[a] + counts[b] - both) as f32;
            self.cochange_edges
                .entry(a.to_owned())
                .or_default()
                .push((b.to_owned(), affinity));
            self.cochange_edges
                .entry(b.to_owned())
                .or_default()
                .push((a.to_owned(), affinity));
        }
    }

    /// Store the selected profile and its backtest results in this snapshot.
    pub fn calibrate(&mut self, cfg: &EntryPointsConfig) {
        (self.calibrated_weights, self.backtest_summary) = calibrate_signal_weights(self, cfg);
    }

    pub fn view(&self) -> RepoAnalysisView<'_> {
        self.with_overrides(&BTreeMap::new())
    }

    /// Reuse the committed corpus and replace or remove only the paths seen in the checkout.
    pub fn with_overrides<'a>(
        &'a self,
        overrides: &BTreeMap<String, Option<&'a IndexedFile>>,
    ) -> RepoAnalysisView<'a> {
        let mut files = Vec::with_capacity(self.indexed_files.len() + overrides.len());
        let mut removed = Vec::new();
        let mut added = Vec::new();
        for file in &self.indexed_files {
            if overrides.contains_key(&file.path) {
                removed.push(file);
            } else {
                files.push(file);
            }
        }
        added.extend(overrides.values().filter_map(|file| *file));
        files.extend(added.iter().copied());
        let doc_len: usize = files.iter().map(|file| file.doc_len).sum();
        RepoAnalysisView {
            snapshot: self,
            files,
            avg_doc_len: doc_len as f32
                / (self.indexed_files.len() + added.len() - removed.len()).max(1) as f32,
            removed,
            added,
        }
    }

    pub fn rank(&self, query: &PromptQuery, cfg: &EntryPointsConfig) -> Vec<EntryPointCandidate> {
        self.view().rank(query, cfg)
    }

    pub fn build_pointer_card(
        &self,
        query: &PromptQuery,
        cfg: &EntryPointsConfig,
    ) -> EntryPointPlan {
        self.view().build_pointer_card(query, cfg)
    }

    pub fn build_working_set_card(
        &self,
        query: &PromptQuery,
        working_set: &ThreadWorkingSet,
        cfg: &EntryPointsConfig,
    ) -> EntryPointPlan {
        self.view().build_working_set_card(query, working_set, cfg)
    }
}

pub struct RepoAnalysisView<'a> {
    snapshot: &'a RepoAnalysisSnapshot,
    files: Vec<&'a IndexedFile>,
    avg_doc_len: f32,
    removed: Vec<&'a IndexedFile>,
    added: Vec<&'a IndexedFile>,
}

impl RepoAnalysisView<'_> {
    pub fn paths(&self) -> Vec<&str> {
        self.files.iter().map(|file| file.path.as_str()).collect()
    }

    fn document_frequency(&self, term: &str) -> u32 {
        let occurrences = |files: &[&IndexedFile]| {
            files
                .iter()
                .filter(|file| {
                    file.term_freqs.contains_key(term) || file.test_term_freqs.contains_key(term)
                })
                .count() as u32
        };
        self.snapshot
            .doc_freq
            .get(term)
            .copied()
            .unwrap_or(0)
            .saturating_sub(occurrences(&self.removed))
            + occurrences(&self.added)
    }

    fn term_idf(&self, term: &str) -> f32 {
        idf(self.files.len(), self.document_frequency(term))
    }

    fn signal_ranks(
        &self,
        query: &PromptQuery,
        cfg: &EntryPointsConfig,
        history_before: Option<i64>,
    ) -> SignalRanks {
        let files = &self.files;
        let indices: HashMap<_, _> = files
            .iter()
            .enumerate()
            .map(|(i, f)| (f.path.as_str(), i))
            .collect();
        let weighted_query: BTreeMap<_, _> = query
            .terms
            .iter()
            .map(|(t, w)| (t.clone(), w * self.term_idf(t)))
            .collect();
        let asks_for_tests = [
            "test", "tests", "testing", "spec", "specs", "fixture", "fixtures",
        ]
        .iter()
        .any(|word| query.terms.contains_key(*word));
        let asks_for_docs = [
            "doc",
            "docs",
            "documentation",
            "readme",
            "markdown",
            "manual",
        ]
        .iter()
        .any(|word| query.terms.contains_key(*word));

        let mut bm25 = SignalScores::new();
        let mut path_hits = BTreeMap::<&str, Vec<usize>>::new();
        for (i, file) in files.iter().enumerate() {
            let norm = 1.5 * (0.25 + 0.75 * file.doc_len as f32 / self.avg_doc_len.max(1.0));
            let mut score = 0.0;
            for (term, weight) in &weighted_query {
                let count = file.term_freqs.get(term).copied().unwrap_or(0) as f32
                    + 0.4 * file.test_term_freqs.get(term).copied().unwrap_or(0) as f32;
                score += weight * (count * 2.5 / (count + norm));
            }
            if score > 0.0 {
                if file.is_doc_file && !asks_for_docs {
                    score *= 0.3;
                }
                if file.is_test_file && !asks_for_tests {
                    score *= 0.5;
                }
                bm25.insert(i, score);
            }
            for term in file
                .path_tokens
                .iter()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>()
            {
                if query.terms.contains_key(term) {
                    path_hits.entry(term).or_default().push(i);
                }
            }
        }
        let mut path = SignalScores::new();
        for (term, matches) in path_hits {
            let score = query.terms[term] * idf(files.len(), matches.len() as u32);
            for i in matches {
                *path.entry(i).or_default() += score;
            }
        }

        let mut git = SignalScores::new();
        if cfg.include_git_history {
            for (age, commit) in self
                .snapshot
                .git_commits
                .iter()
                .take(cfg.git_log_depth)
                .enumerate()
            {
                let score =
                    overlap(&weighted_query, &commit.subject_tokens) / (1.0 + age as f32 / 25.0);
                if score <= 0.0 || commit.changed_files.is_empty() {
                    continue;
                }
                let share = score / (commit.changed_files.len() as f32).sqrt();
                for i in commit
                    .changed_files
                    .iter()
                    .filter_map(|p| indices.get(p.as_str()))
                {
                    if !files[*i].is_doc_file {
                        *git.entry(*i).or_default() += share;
                    }
                }
            }
        }
        let mut history = SignalScores::new();
        if cfg.include_thread_history {
            let mut examples: Vec<_> = self
                .snapshot
                .thread_history
                .iter()
                .filter(|e| history_before.is_none_or(|time| e.finished_at < time))
                .collect();
            examples.sort_by(|a, b| {
                b.finished_at
                    .cmp(&a.finished_at)
                    .then_with(|| a.conversation_id.cmp(&b.conversation_id))
            });
            for (age, example) in examples.into_iter().enumerate() {
                let score =
                    overlap(&weighted_query, &example.prompt_tokens) / (1.0 + age as f32 / 25.0);
                if score <= 0.0 || example.target_files.is_empty() {
                    continue;
                }
                let share = score / (example.target_files.len() as f32).sqrt();
                for i in example
                    .target_files
                    .iter()
                    .filter_map(|p| indices.get(p.as_str()))
                {
                    *history.entry(*i).or_default() += share;
                }
            }
        }
        let bm25 = sorted_scores(&bm25, files);
        let git = sorted_scores(&git, files);
        let mut cochange = SignalScores::new();
        if cfg.include_git_history && cfg.git_log_depth > 0 {
            let seeds: std::collections::BTreeSet<_> =
                bm25.iter().take(3).chain(git.iter().take(3)).collect();
            for i in seeds {
                if let Some(edges) = self.snapshot.cochange_edges.get(&files[*i].path) {
                    for (partner, affinity) in edges {
                        if let Some(j) = indices.get(partner.as_str()).filter(|j| *j != i) {
                            *cochange.entry(*j).or_default() += affinity;
                        }
                    }
                }
            }
        }
        [
            bm25,
            git,
            sorted_scores(&history, files),
            sorted_scores(&path, files),
            sorted_scores(&cochange, files),
        ]
    }

    /// Rank verified paths using five independent signals and weighted reciprocal rank fusion.
    /// An empty result indicates abstention.
    pub fn rank(&self, query: &PromptQuery, cfg: &EntryPointsConfig) -> Vec<EntryPointCandidate> {
        if !cfg.enabled
            || cfg.max_files == 0
            || (query.terms.is_empty() && query.anchors.is_empty())
        {
            return Vec::new();
        }
        let signals = self.signal_ranks(query, cfg, None);
        let (mut scores, mut reasons) = fuse(&signals, &self.snapshot.calibrated_weights);
        let anchors: HashSet<_> = query.anchors.iter().map(|a| a.path.as_str()).collect();
        let mut has_anchor = false;
        for (i, file) in self.files.iter().enumerate() {
            if anchors.contains(file.path.as_str()) {
                has_anchor = true;
                *scores.entry(i).or_default() += 3.0;
                reasons.entry(i).or_default().insert(0, "explicit path");
            }
        }
        let ranked = sorted_scores(&scores, &self.files);
        if !has_anchor
            && ranked
                .first()
                .is_none_or(|i| scores[i] < cfg.min_confidence)
        {
            return Vec::new();
        }
        ranked
            .into_iter()
            .take(cfg.max_files)
            .map(|i| {
                let file = self.files[i];
                EntryPointCandidate {
                    path: file.path.clone(),
                    score: scores[&i],
                    symbols: self.rank_symbols(file, query, cfg.max_symbols_per_file),
                    reason: reasons[&i].join(", "),
                }
            })
            .collect()
    }

    /// Select symbols for the first worker anchor using the same ranking as the card.
    pub fn worker_relation_symbols(
        &self,
        plan: &EntryPointPlan,
        query: &PromptQuery,
        working_set: &ThreadWorkingSet,
        cfg: &EntryPointsConfig,
    ) -> Vec<ChangedSymbol> {
        let Some(path) = plan.predicted_files.first() else {
            return Vec::new();
        };
        let Some(file) = self.files.iter().find(|f| &f.path == path) else {
            return Vec::new();
        };
        let mut selection = query.clone();
        if plan.mode == EntryPointMode::ThreadWorkingSet {
            if let Some(top) = working_set.files.first() {
                selection.anchors.extend(top.ranges.iter().take(cfg.max_symbols_per_file).map(
                    |range| FileAnchor {
                        path: path.clone(),
                        lines: Some(*range),
                    },
                ));
            }
        }
        self.rank_symbols(file, &selection, cfg.max_symbols_per_file)
            .into_iter()
            .filter(|s| !s.is_test)
            .filter_map(|s| {
                Some(ChangedSymbol {
                    name: bare_symbol_name(&s.name)?.to_owned(),
                    side: ChangeSide::New,
                })
            })
            .collect()
    }

    fn rank_symbols(
        &self,
        file: &IndexedFile,
        query: &PromptQuery,
        limit: usize,
    ) -> Vec<SymbolSpan> {
        let explicit: Vec<_> = query
            .anchors
            .iter()
            .filter(|a| a.path == file.path)
            .filter_map(|a| a.lines)
            .collect();
        let mut ranked: Vec<_> = file
            .symbols
            .iter()
            .enumerate()
            .map(|(i, symbol)| {
                let name: HashSet<_> = split_ident_tokens(&symbol.name).into_iter().collect();
                let body = file.symbol_term_freqs.get(i);
                let mut score = query
                    .terms
                    .iter()
                    .map(|(term, weight)| {
                        let in_name = name.contains(term);
                        let in_body = body.is_some_and(|terms| terms.contains_key(term));
                        let idf = if in_name || in_body {
                            self.term_idf(term)
                        } else {
                            0.0
                        };
                        weight * (idf + if in_name { 2.0 } else { 0.0 })
                    })
                    .sum::<f32>();
                if symbol.is_test {
                    score *= 0.2;
                }
                let anchored = explicit
                    .iter()
                    .any(|r| r.start_line <= symbol.end_line && r.end_line >= symbol.start_line);
                (symbol, anchored, score)
            })
            .filter(|(_, anchored, score)| *anchored || *score > 0.0)
            .collect();
        ranked.sort_by(|(a, anchored_a, x), (b, anchored_b, y)| {
            anchored_b
                .cmp(anchored_a)
                .then_with(|| y.total_cmp(x))
                .then_with(|| a.is_test.cmp(&b.is_test))
                .then_with(|| a.start_line.cmp(&b.start_line))
                .then_with(|| a.name.cmp(&b.name))
        });
        ranked
            .into_iter()
            .take(limit)
            .map(|(span, _, _)| span.clone())
            .collect()
    }

    fn related_commits(&self, query: &PromptQuery, cfg: &EntryPointsConfig) -> Vec<String> {
        if !cfg.include_git_history || cfg.max_commits == 0 {
            return Vec::new();
        }
        let terms = query
            .terms
            .iter()
            .map(|(term, w)| (term.clone(), w * self.term_idf(term)))
            .collect();
        let mut related: Vec<_> = self
            .snapshot
            .git_commits
            .iter()
            .take(cfg.git_log_depth)
            .enumerate()
            .map(|(age, commit)| {
                (
                    age,
                    commit,
                    overlap(&terms, &commit.subject_tokens) / (1.0 + age as f32 / 25.0),
                )
            })
            .filter(|(_, _, score)| *score > 0.0)
            .collect();
        related.sort_by(|(a, _, x), (b, _, y)| y.total_cmp(x).then_with(|| a.cmp(b)));
        let removed: HashSet<_> = self.removed.iter().map(|file| file.path.as_str()).collect();
        let replaced: HashSet<_> = self.added.iter().map(|file| file.path.as_str()).collect();
        related
            .into_iter()
            .take(cfg.max_commits)
            .map(|(_, c, _)| {
                let files = c
                    .changed_files
                    .iter()
                    .filter(|path| {
                        !removed.contains(path.as_str()) || replaced.contains(path.as_str())
                    })
                    .take(4)
                    .map(|p| inline_code(p.rsplit('/').next().unwrap_or(p)))
                    .collect::<Vec<_>>()
                    .join(", ");
                let subject = inline_code(&c.subject);
                let sha = inline_code(&c.sha_short);
                if files.is_empty() {
                    format!("- {sha} {subject}")
                } else {
                    format!("- {sha} {subject} ({files})")
                }
            })
            .collect()
    }

    pub fn build_pointer_card(
        &self,
        query: &PromptQuery,
        cfg: &EntryPointsConfig,
    ) -> EntryPointPlan {
        let started = Instant::now();
        let candidates = self.rank(query, cfg);
        let rows = candidates
            .iter()
            .map(|candidate| candidate_row(candidate, query, cfg))
            .collect();
        let base = &self.snapshot.head_sha;
        let heading = if base.is_empty() || base == "non-git" {
            "## Suggested Entry Points".to_owned()
        } else {
            let sha: String = base.chars().take(7).collect();
            format!("## Suggested Entry Points (base {})", inline_code(&sha))
        };
        let commits = self.related_commits(query, cfg);
        render_card(
            EntryPointMode::Turn0Index,
            &heading,
            rows,
            commits,
            cfg.max_chars,
            started,
        )
    }
}

/// A changed file and the symbols intersecting its live diff.
pub struct ReviewEntryFile {
    pub path: String,
    pub additions: u64,
    pub deletions: u64,
    pub symbols: Vec<SymbolSpan>,
    /// Declarations present only on the old side of the diff.
    pub removed_symbols: Vec<String>,
}

/// Render changed files in the order selected by the review planner.
pub fn build_review_card(
    files: Vec<ReviewEntryFile>,
    query: &PromptQuery,
    cfg: &EntryPointsConfig,
) -> EntryPointPlan {
    let started = Instant::now();
    render_card(
        EntryPointMode::ReviewerDiff,
        "## Review Entry Points (active diff symbols)",
        review_rows(files, query, cfg),
        Vec::new(),
        cfg.max_chars,
        started,
    )
}

fn review_rows(
    files: Vec<ReviewEntryFile>,
    query: &PromptQuery,
    cfg: &EntryPointsConfig,
) -> Vec<CardRow> {
    files
        .into_iter()
        .take(cfg.max_files)
        .map(|mut file| {
            let likelihood =
                |symbol: &SymbolSpan| overlap(&query.terms, &split_ident_tokens(&symbol.name));
            file.symbols.sort_by(|a, b| {
                likelihood(b)
                    .total_cmp(&likelihood(a))
                    .then_with(|| (a.end_line - a.start_line).cmp(&(b.end_line - b.start_line)))
                    .then_with(|| a.start_line.cmp(&b.start_line))
            });
            let label = format!(
                "- {} (+{}/-{})",
                inline_code(&file.path),
                file.additions,
                file.deletions
            );
            let mut row = candidate_row(
                &EntryPointCandidate {
                    path: file.path,
                    score: 0.0,
                    symbols: file
                        .symbols
                        .into_iter()
                        .take(cfg.max_symbols_per_file)
                        .collect(),
                    reason: String::new(),
                },
                &PromptQuery::default(),
                cfg,
            );
            row.label = label;
            row
        })
        .collect()
}

fn fuse(
    signals: &SignalRanks,
    weights: &SignalWeights,
) -> (SignalScores, BTreeMap<usize, Vec<&'static str>>) {
    let mut scores = SignalScores::new();
    let mut reasons = BTreeMap::<_, Vec<_>>::new();
    for ((rows, weight), label) in signals
        .iter()
        .zip([
            weights.bm25,
            weights.git,
            weights.history,
            weights.path,
            weights.cochange,
        ])
        .zip(["code", "git history", "thread history", "path", "co-change"])
    {
        if weight > 0.0 {
            for (rank, &i) in rows.iter().enumerate() {
                *scores.entry(i).or_default() += weight / (9.0 + rank as f32);
                reasons.entry(i).or_default().push(label);
            }
        }
    }
    (scores, reasons)
}

pub(super) fn inline_code(text: &str) -> String {
    let text: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let delimiter = "`".repeat(1 + text.split(|c| c != '`').map(str::len).max().unwrap_or(0));
    if text.starts_with('`') || text.ends_with('`') || text.starts_with(' ') || text.ends_with(' ')
    {
        format!("{delimiter} {text} {delimiter}")
    } else {
        format!("{delimiter}{text}{delimiter}")
    }
}

impl std::fmt::Display for LineRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.start_line == self.end_line {
            write!(f, "L{}", self.start_line)
        } else {
            write!(f, "L{}-{}", self.start_line, self.end_line)
        }
    }
}

struct CardRow {
    path: String,
    label: String,
    details: Vec<String>,
}

fn candidate_row(
    candidate: &EntryPointCandidate,
    query: &PromptQuery,
    cfg: &EntryPointsConfig,
) -> CardRow {
    let mut details: Vec<_> = candidate
        .symbols
        .iter()
        .map(|s| {
            format!(
                "{} ({})",
                inline_code(&s.name),
                LineRange {
                    start_line: s.start_line,
                    end_line: s.end_line
                }
            )
        })
        .collect();
    let lines = query
        .anchors
        .iter()
        .filter(|a| a.path == candidate.path)
        .filter_map(|a| a.lines)
        .filter(|r| {
            !candidate
                .symbols
                .iter()
                .any(|s| s.start_line <= r.start_line && s.end_line >= r.end_line)
        });
    details.splice(..0, lines.map(|range| range.to_string()));
    details.truncate(cfg.max_symbols_per_file);
    CardRow {
        path: candidate.path.clone(),
        label: format!("- {}", inline_code(&candidate.path)),
        details,
    }
}

fn render_card(
    mode: EntryPointMode,
    heading: &str,
    mut rows: Vec<CardRow>,
    mut commits: Vec<String>,
    max_chars: usize,
    started: Instant,
) -> EntryPointPlan {
    let mut markdown = String::new();
    while !rows.is_empty() {
        markdown.push_str(heading);
        for row in &rows {
            markdown.push('\n');
            markdown.push_str(&row.label);
            if !row.details.is_empty() {
                markdown.push_str(" — ");
                markdown.push_str(&row.details.join(", "));
            }
        }
        if !commits.is_empty() {
            markdown.push_str("\nRecent related commits:\n");
            markdown.push_str(&commits.join("\n"));
        }
        if markdown.chars().count() <= max_chars {
            break;
        }
        markdown.clear();
        if commits.pop().is_some() {
            continue;
        }
        if rows.last_mut().and_then(|row| row.details.pop()).is_none() {
            rows.pop();
        }
    }
    EntryPointPlan {
        mode: if rows.is_empty() {
            EntryPointMode::Abstained
        } else {
            mode
        },
        markdown,
        predicted_files: rows.into_iter().map(|row| row.path).collect(),
        build_ms: started.elapsed().as_millis() as u64,
    }
}

/// Backtest fixed profiles in chronological order. History for each evaluation uses only
/// completed examples older than that evaluation. Code and Git use the supplied snapshot.
pub fn calibrate_signal_weights(
    snapshot: &RepoAnalysisSnapshot,
    cfg: &EntryPointsConfig,
) -> (SignalWeights, BacktestSummary) {
    let mut examples: Vec<_> = snapshot
        .thread_history
        .iter()
        .filter(|e| !e.target_files.is_empty())
        .collect();
    let defaults = SignalWeights::default();
    if !cfg.enabled || !cfg.auto_calibrate_weights || examples.len() < 5 {
        return (defaults, BacktestSummary::default());
    }
    examples.sort_by(|a, b| {
        a.finished_at
            .cmp(&b.finished_at)
            .then_with(|| a.conversation_id.cmp(&b.conversation_id))
    });
    let view = snapshot.view();
    let evaluations: Vec<_> = examples
        .into_iter()
        .map(|e| {
            let query = PromptQuery {
                terms: e.prompt_tokens.iter().map(|t| (t.clone(), 1.0)).collect(),
                anchors: Vec::new(),
            };
            let ranks = view.signal_ranks(&query, cfg, Some(e.finished_at));
            (
                ranks,
                e.target_files
                    .iter()
                    .map(String::as_str)
                    .collect::<HashSet<_>>(),
            )
        })
        .collect();
    let profiles = [
        defaults.clone(),
        SignalWeights {
            bm25: 2.5,
            git: 0.7,
            ..defaults.clone()
        },
        SignalWeights {
            bm25: 0.8,
            git: 2.5,
            ..defaults.clone()
        },
        SignalWeights {
            bm25: 1.0,
            history: 2.4,
            ..defaults.clone()
        },
        SignalWeights {
            git: 0.8,
            path: 1.7,
            ..defaults.clone()
        },
        SignalWeights {
            cochange: 1.4,
            ..defaults.clone()
        },
        SignalWeights {
            bm25: 2.0,
            git: 1.8,
            history: 0.4,
            ..defaults.clone()
        },
        SignalWeights {
            history: 0.0,
            path: 1.1,
            ..defaults
        },
    ];
    let mut best = None;
    let n = evaluations.len() as f32;
    for weights in profiles {
        let mut summary = BacktestSummary {
            evaluated_tasks: evaluations.len(),
            ..Default::default()
        };
        for (signals, targets) in &evaluations {
            let (scores, _) = fuse(signals, &weights);
            let ranked = sorted_scores(&scores, &view.files);
            let mut hits = 0;
            let mut first = None;
            for (rank, i) in ranked.iter().take(5).enumerate() {
                if targets.contains(view.files[*i].path.as_str()) {
                    hits += 1;
                    first.get_or_insert(rank);
                }
            }
            if let Some(rank) = first {
                summary.hit_at_1 += usize::from(rank == 0);
                summary.hit_at_3 += usize::from(rank < 3);
                summary.hit_at_5 += 1;
            }
            summary.mean_recall_at_5 += hits as f32 / targets.len() as f32;
            summary.mean_precision_at_5 += hits as f32 / 5.0;
        }
        summary.mean_recall_at_5 /= n;
        summary.mean_precision_at_5 /= n;
        let objective = summary.hit_at_5 as f32 / n
            + 0.5 * summary.mean_recall_at_5
            + 0.25 * summary.hit_at_1 as f32 / n;
        if best.as_ref().is_none_or(|(score, _, _)| objective > *score) {
            best = Some((objective, weights, summary));
        }
    }
    let (_, weights, summary) = best.expect("calibration profiles include the defaults");
    (weights, summary)
}

#[cfg(test)]
mod tests;
