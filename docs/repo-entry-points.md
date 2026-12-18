# args0 — Per-Repo Periodic Analysis, Deterministic Entry Points & Prepack Hygiene

**Status:** Original design, substantially implemented. See [Repository intelligence](repository-intelligence.md) for the proposed next phases.

**Scope:** `args0-core`, `args0-store`, `args0-acp`, `args0-server`, `web`

---

## 1. Motivation, Empirical Findings & Economic Model

Cold sessions in `args0` consistently spend their opening turns searching for where code lives, orienting themselves inside the repository, and hunting line ranges inside large source files. Even when the prompt or cited `#ID` references already contain strong structural signals—or when earlier turns in the same thread already opened the relevant files—each cold session starts from zero navigation context.

At the same time, thread `t-1676b8` (`#506`–`#509`) previously analyzed raw session transcripts and correctly flagged the **KV-cache multiplication trap**: in a multi-turn session, every token injected at Turn 0 stays in the prefix and is re-read on every subsequent turn (~`14×` input-equivalent cost over a long session). Blindly dumping 2,000-token raw command outputs (`git log`, raw `rg` output) costs far more on a miss than one exploratory round trip saves.

### 1.1 Empirical Findings From `args0` Production State (`state.db`)

Auditing real execution telemetry persisted in `args0`'s project databases (`args0-9af21df228f9`: **112 turns, 2,585 tool calls, $130.41** across `agy`, `claude-code`, `codex`, and `opencode`; `vedic-astro-bot-ebe2e28cc4f0`: **41 turns, 444 tool calls**) reveals five concrete, exploitable patterns:

1. **~50% of all opened files are unused exploratory reads:**
   - In `args0`: `253/507` (**49.9%**) of unique files read across observable turns were never edited and never cited in the turn's final response.
   - In `vedic-astro-bot`: `67/133` (**50.4%**) of unique files read were unused exploratory reads.
   - Cold worker turns average **36–41 tool calls** (with **28–37** calls before the first edit) vs. **12.1** for warm workers; delegated cold workers average **60.0** calls (47.0 pre-edit).
2. **Same-thread working set predicts ~90% of mid-thread cold targets:**
   - Across mid-thread cold turns (delegated `@Coder`, cold `@Reviewer`, TTL/ceiling rotations, binding switches), **89.4%** (`161/180` in `args0`) and **90.0%** (`36/40` in `vedic-astro-bot`) of eventually edited/cited target files were **already read, cited, or edited in earlier turns of the exact same conversation** (`75.6%` read overlap in `args0`, `54.5%` in `vedic-astro-bot`).
   - Mid-thread cold handoffs/rotations accounted for **$19.14 (14.7% of spend)** and **32.1 tool calls/turn** largely re-discovering the thread's active working set.
3. **Pure natural-language Turn-0 prompts correlate strongly with Code BM25 + Git History:**
   - In a **leakage-free historical backtest** across 14 real `args0` task prompts evaluated strictly at each turn's historical `base_commit`:

| Deterministic Signal (at exact `base_commit`) | Hit@1 | Hit@3 | Hit@5 | Mean Recall@5 | Mean Prec@5 |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **Identifier-split Code BM25** | 9/14 (64.3%) | **13/14 (92.9%)** | **13/14 (92.9%)** | 37.5% | 41.4% |
| **Recent `git log` subjects → co-changed files** | **10/14 (71.4%)** | 12/14 (85.7%) | 12/14 (85.7%) | 33.3% | 35.7% |
| **Filename / path tokens alone** | 4/14 (28.6%) | 6/14 (42.9%) | 7/14 (50.0%) | 13.1% | 18.6% |
| **Weighted RRF Fusion (BM25 + Path + Git)** | 8/14 (57.1%) | 11/14 (78.6%) | **13/14 (92.9%)** | **45.1%** | **47.1%** |

   - Recent commit subjects act as a live domain-vocabulary-to-file-cluster index (`"pairing"` → `d96288c`, `"MCP settings"` → `b3f1119`, `"questions"` → `9313a24`).
   - The 1 miss (`#437`, *"Agents keep calling `git status` ... failing with `not a git repository`"*), where the root error string originated from an external subprocess sandbox rather than repository source code, illustrates why the injected card must remain compact and cheap to ignore.
4. **Opening greps reuse prompt/ref terms, followed by giant-file chunk-hunting:**
   - **83.6%** (`97/116` in `args0`) and **84.4%** (`27/32` in `vedic-astro-bot`) of opening `rg`/`grep` patterns in cold turns match terms or identifier stems already present in `prompt + refs`.
   - Once an agent locates a large file, it performs **3+ sequential chunk reads inside a single turn** to locate the relevant function/struct: `crates/args0-server/src/dispatch.rs` (**124** of 146 reads), `crates/args0-server/src/main.rs` (**71** of 87), `crates/args0-core/src/config.rs` (**40** of 55), `crates/args0-server/src/api.rs` (**38** of 76), `crates/args0-acp/src/client.rs` (**32** of 43); and in `vedic-astro-bot`, `apps/bot/src/service/gemini.ts` (**10** of 19).
   - Emitting top-ranked symbol spans `(Lstart-Lend)` (while downweighting `#[cfg(test)]` blocks so integration tests don't hijack rankings) lets the agent jump directly to the relevant range in one read.
5. **Cold reviewer prepack bypass & boilerplate leaks after commit `9e3ca66`:**
   - After `prepack_reviewer_diff` and `prepack_worker_diff` landed (`9e3ca66`), **14/15 (93.3%)** cold `@Reviewer` turns *still* ran `git status` / `git diff` in their first 3 tool calls, and `codex/sol` repeatedly ran `rg --files -g AGENTS.md`.
   - Inspection of `crates/args0-server/src/dispatch.rs` (`assemble_and_optimize_packet`) shows why: `if !ref_diffs.is_empty() { None }` **disables `prepack_reviewer_diff` entirely** whenever any cited `#ID` already carries a `diff_blob` (even if it is a stale partial diff from an earlier turn). And when a worktree diff *is* attached, `format_worktree_prepack` (`crates/args0-core/src/packet.rs`) does not state whether the attached diff is complete or truncated.

### 1.2 Context-Multiplication Math: Pointer Cards vs. Raw Dumps

Replacing 2,000-token raw tool outputs with a **≤ 350-token (`1,400`-char) Pointer Card** (`file — sym (Lstart-Lend)` + 2 related commit lines) flips the KV-cache economics:

| Strategy | Startup Injection Size | Worst-Case Miss Cost (60-turn session: `1.25 + 0.1×60 = 7.25×`) | Cost of 1 Exploratory Round Trip (re-read ~54k fixed prefix + tool output) |
| :--- | :---: | :---: | :---: |
| Raw `git log` / `rg` dump (`#506`) | ~2,000+ tok | ~14,500–28,000 tok | ~5,400+ tok (net **negative** on misses) |
| **Compact Pointer Card (this spec)** | **≤ 350 tok** (~250–350 tok) | **≤ 2,538 tok** | **~5,400+ tok** saved per avoided round trip + avoids compounding 4KB `rg`/chunk-read bloat |

Even a conservative 1–2 saved exploratory round trips per cold turn yields a clear net reduction in both input-equivalent tokens and time-to-first-edit—while remaining cheap on rare misses and abstaining completely on low-confidence prompts.

### 1.3 Design Goals & Explicit Non-Goals

#### Design Goals
- **Per-repo periodic analysis (`RepoAnalysisManager`):** Run deterministic, watermarked background analysis on a configurable interval per project (plus startup and post-merge wakeups), storing snapshots strictly outside the target Git repo under `${DATA_DIR}/repo-analysis.json`.
- **Zero dispatch-path latency:** Cold-turn packet assembly reads the precomputed in-memory `Arc<RepoAnalysisSnapshot>` in `< 1 ms`, applying only a fast overlay for dirty worktree files.
- **Settings-driven reviewer worktrees:** Support both `GitPolicy::Scratch` snapshots and shared `thread-<id>` worktrees (`git_policy = "review-gated"` / `worktree_scope = "thread"`) uniformly while strictly preserving `SEC-6` cold-reviewer chat/tool-history isolation.
- **Self-calibrating & measurable:** Automatically mine completed repo threads in `state.db` to calibrate signal weights per repository and log per-turn `Hit@5` / `Prec@5` / `pre_edit_tool_calls` to verify real-world savings.
- **Zero new Cargo dependencies & lightweight footprint:** Implemented in pure Rust using existing workspace dependencies (`serde`, `sha2`, `tokio`, `chrono`) and existing `git` CLI helpers.

#### Explicit Non-Goals (v1)
- **No pre-planning LLM classifier or throwaway scout model calls:** All indexing, ranking, symbol extraction, and calibration are 100% deterministic CPU logic.
- **No embedding models or external vector databases:** No Python sidecars, ONNX weights, or external services.
- **No raw file-body injection from BM25 guesses:** Only file paths, symbol line ranges, and 1-line commit summaries are emitted (≤ 1,400 chars total).
- **No committing analysis artifacts to target repos:** All analysis snapshots and telemetry stay under `${DATA_DIR}` (`DESIGN.md` §3.3, `SEC-5`).

---

## 2. Configuration & Core Data Model (`args0-core`)

### 2.1 `EntryPointsConfig` (`crates/args0-core/src/config.rs`)

Add `pub entry_points: EntryPointsConfig` onto `OptimizerConfig` (`crates/args0-core/src/config.rs`):

```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EntryPointsConfig {
    /// Enable deterministic entry-point packing and repo orientation (default: true).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Periodic background repo-analysis interval in minutes (default: 15; 0 disables timer).
    #[serde(default = "default_entry_points_analyze_interval_mins")]
    pub analyze_interval_mins: u64,
    /// Maximum entry-point files listed in a Pointer Card (default: 5).
    #[serde(default = "default_entry_points_max_files")]
    pub max_files: usize,
    /// Maximum symbol spans emitted per entry-point file (default: 3).
    #[serde(default = "default_entry_points_max_symbols")]
    pub max_symbols_per_file: usize,
    /// Maximum recent related commits listed in Turn-0 Pointer Cards (default: 2).
    #[serde(default = "default_entry_points_max_commits")]
    pub max_commits: usize,
    /// Hard UTF-8 character budget for the injected Pointer Card (default: 1400 ≈ 350 tokens).
    #[serde(default = "default_entry_points_max_chars")]
    pub max_chars: usize,
    /// Minimum top RRF/anchor score required to emit a Pointer Card (default: 0.08).
    #[serde(default = "default_entry_points_min_confidence")]
    pub min_confidence: f32,
    /// Inject cache-stable 1-line Repo Orientation into `system_prompt` on cold starts (default: true).
    #[serde(default = "default_true")]
    pub include_repo_orientation: bool,
    /// Use same-thread working set on mid-thread cold worker turns (default: true).
    #[serde(default = "default_true")]
    pub include_thread_working_set: bool,
    /// Include git log subject -> changed-files signal (default: true).
    #[serde(default = "default_true")]
    pub include_git_history: bool,
    /// Include mined completed-thread history from `state.db` (default: true).
    #[serde(default = "default_true")]
    pub include_thread_history: bool,
    /// Automatically calibrate signal weights via offline backtest when >= 5 completed threads exist (default: true).
    #[serde(default = "default_true")]
    pub auto_calibrate_weights: bool,
    /// Number of recent git commits scanned into `RepoAnalysisSnapshot` (default: 150).
    #[serde(default = "default_entry_points_git_log_depth")]
    pub git_log_depth: usize,
    /// Maximum tracked files indexed per repo (default: 5000).
    #[serde(default = "default_entry_points_max_indexed_files")]
    pub max_indexed_files: usize,
    /// Maximum size in bytes for an individual indexed text file (default: 262144 = 256 KiB).
    #[serde(default = "default_entry_points_max_file_bytes")]
    pub max_file_bytes: usize,
}
```

#### Example `.args0/config.toml`

```toml
[optimizer.entry_points]
enabled = true
analyze_interval_mins = 15
max_files = 5
max_symbols_per_file = 3
max_commits = 2
max_chars = 1400
min_confidence = 0.08
include_repo_orientation = true
include_thread_working_set = true
include_git_history = true
include_thread_history = true
auto_calibrate_weights = true
git_log_depth = 150
max_indexed_files = 5000
max_file_bytes = 262144
```

### 2.2 Core Snapshot, Query & Plan Types (`crates/args0-core/src/entry_points.rs`)

```rust
pub const REPO_ANALYSIS_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SignalWeights {
    pub bm25: f32,      // default: 1.5
    pub git: f32,       // default: 1.3
    pub history: f32,   // default: 0.8
    pub path: f32,      // default: 0.5
    pub cochange: f32,  // default: 0.3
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
    pub is_hotspot: bool,              // true when line_count > 500 or chunk-hunted in state.db
    pub path_tokens: Vec<String>,
    pub term_freqs: HashMap<String, u32>,
    pub test_term_freqs: HashMap<String, u32>,
    pub symbols: Vec<SymbolSpan>,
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
}
```

Runtime planning and telemetry structs:

```rust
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
    pub pre_edit_tool_calls: u32,
}
```

---

## 3. Deterministic Indexing, Symbol Scanning, Ranking & Self-Calibration (`crates/args0-core/src/entry_points.rs`)

### 3.1 Identifier-Aware Tokenizer & Stemmer

1. **Identifier splitting (`split_ident_tokens`):**
   - Scan ASCII alphanumeric/underscore tokens `[A-Za-z][A-Za-z0-9_]*`.
   - Split on underscores, path separators, and `camelCase` / `PascalCase` boundaries (`[A-Z]+(?=[A-Z][a-z]|\b) | [A-Z]?[a-z]+ | [0-9]+`).
   - Emit lowercased subtokens of length `>= 2`, plus the full lowercased compound token when `_` is present (e.g., `job_run` → `["job", "run", "job_run"]`).
2. **Lightweight suffix stemming (`stem_simple`):**
   - For tokens longer than `len(suffix) + 3`, strip standard suffixes (`ations`, `ation`, `ingly`, `edly`, `ments`, `ment`, `ness`, `ings`, `ing`, `ies`/`ied` → `y`, `ers`, `er`, `ed`, `es`, `s`).
   - Both the unstemmed subtoken and its stem (when different) are emitted so `"notifications"` matches `threadPending.ts` (`notif*`) and `"pairing"` matches `pair`.
3. **Stopword filtering:**
   - Drop English glue words (`the`, `and`, `for`, `with`, `this`, `that`, `should`, ...) and `args0` conversational verbs/role names (`planner`, `coder`, `reviewer`, `referee`, `proposer`, `runner`, `args0`, `please`, `fix`, `add`, `check`, `commit`, `feature`, `bug`, `issue`, `task`, `change`).

### 3.2 Prompt Query Extraction (`extract_prompt_query`)

`extract_prompt_query(prompt, cited_texts, known_files)` produces weighted query terms plus explicit file/line anchors:

1. Strip leading `@Role[:tier|[binding]]` directives and `#ID` citation markers.
2. Ignore fenced code blocks exceeding `200` chars so large pasted JSON payloads (e.g., `#520`) do not drown out the natural-language query.
3. Partition signals into three weight buckets:
   - **Explicit anchors (`weight = 3`):**
     - Repo-relative paths matching `known_files` (with optional `:line` or `:start-end`), verified basenames (`basename` unique or unambiguous in `known_files`), TOML table headers (`[acp.claude_code]`), and short backticked identifiers (`` `job_run` ``, `` `check_list` ``).
   - **Prompt terms (`weight = 1`):** Tokenized and stemmed content terms from the user instruction.
   - **Cited `#ID` terms (`weight = 0.6`):** High-specificity identifiers (`snake_case`, `camelCase`, paths, error strings) from cited `#ID` items only.

### 3.3 Single-Pass Multi-Language Symbol Boundary Scanner (`extract_symbols`)

Scans source text line-by-line (no AST parser or external crate required) to emit `Vec<SymbolSpan>`:

- **Rust (`.rs`):** Matches `fn`, `struct`, `enum`, `trait`, `const`, `type`, and `impl` headers; tracks brace depth inside `#[cfg(test)] mod ...` so every test module and `#[test]` helper is tagged `is_test = true`.
- **TypeScript / JavaScript (`.ts`, `.tsx`, `.js`, `.jsx`):** Matches `export` / `async` / top-level `function`, `class`, `interface`, `type`, `const <Name> =`.
- **Python (`.py`):** Matches `def`, `async def`, `class` (detecting `def test_*` as `is_test = true`).
- **Go (`.go`):** Matches `func`, `type ... struct/interface` (`func Test*` tagged `is_test = true`).
- **TOML (`.toml`):** Matches `[section]` and `[[array]]` headers.
- **Shell (`.sh`, `.bash`, `.zsh`):** Matches `fn_name()`.

Span end lines are bounded to the next symbol boundary (or EOF), and each file tracks separate `term_freqs` (production lines) and `test_term_freqs` (`is_test` lines) so `#[cfg(test)]` integration suites in `main.rs` or `client.rs` never dominate production matches.

### 3.4 Multi-Signal Ranking & Weighted RRF Fusion (`RepoAnalysisSnapshot::rank`)

For a `PromptQuery`, score candidate files `f` across five orthogonal deterministic signals:

1. **Code BM25 (`k1 = 1.5`, `b = 0.75`):**
   - Effective term count per file: `c = tf_prod[t] + 0.4 * tf_test[t]`.
   - `IDF(t) = ln((N - df[t] + 0.5) / (df[t] + 0.5) + 1.0)`.
   - Multiply file score by `0.3` for `is_doc_file` and `0.5` for `is_test_file` (unless the query explicitly mentions test/doc keywords).
2. **Git Commit History (`git_commits`, newest `git_log_depth` = 150 commits):**
   - For each commit `c` at age `a` (0 = newest):
     `commit_score = sum_{t in query ∩ c.subject_tokens} w_q * IDF(t) * (1 / (1 + a / 25.0))`
   - Distribute to each non-doc changed file `cf` in `c.changed_files` divided by `sqrt(c.changed_files.len())` (prevents sweeping formatting commits from flooding rankings).
3. **Mined `state.db` Thread History (`thread_history`):**
   - Same IDF-weighted overlap between `query` and completed threads' `(title + Turn-0 prompt_tokens)`, decaying by thread recency and normalized by `sqrt(target_files.len())`.
4. **Path / Filename IDF:**
   - IDF computed strictly over `path_tokens` across `indexed_files`, matching query tokens and explicit path/basename anchors.
5. **Co-Change Affinity (1-hop expansion):**
   - Using `cochange_edges` mined from `git_commits` (weighted Jaccard/co-occurrence between non-mega-commit file pairs), boost 1-hop co-change partners of the top-3 BM25/Git files.

**Weighted Reciprocal Rank Fusion:**

```text
rrf(f) = w.bm25     / (8.0 + rank_bm25(f))
       + w.git      / (8.0 + rank_git(f))
       + w.history  / (8.0 + rank_history(f))
       + w.path     / (8.0 + rank_path(f))
       + w.cochange / (8.0 + rank_cochange(f))
       + anchor_bonus(f)
```

- **Confidence gate:** If no explicit verified path anchor is present and `max(rrf) < cfg.min_confidence`, **abstain** (`EntryPointMode::Abstained`, emit empty markdown).
- **Symbol localization inside top `max_files`:** For each selected file `f`, score every `SymbolSpan` by IDF overlap of `span.name + span_lines` plus `+2.0` per matching token in `span.name`, scaled by `0.2` if `span.is_test`. Emit up to `max_symbols_per_file` spans (`fn name (Lstart-Lend)`).
- **Hard budget enforcement:** Assemble the Markdown Pointer Card and enforce `<= cfg.max_chars` (`1,400` chars) by dropping trailing commits first, then trailing symbols/files cleanly at line boundaries—never truncating mid-identifier or mid-UTF-8 codepoint.

### 3.5 Same-Thread Working Set (`ThreadWorkingSet`)

For mid-thread cold worker turns (delegated `@Coder`, TTL/context-ceiling rotations, model binding switches), `build_thread_working_set` scans prior `MessageKind::Result` rows in `conversation_id` ordered chronologically (with recency decay `1 / (1 + turns_ago * 0.25)`):

- `meta_json.diff_files`: weight `3.0` (tagged `edited`)
- Verified repo-relative paths cited in result text: weight `2.0` (tagged `cited`)
- Verified read paths and `(StartLine..EndLine)` extracted from `meta_json.tool_calls` (supporting `agy` `Path`/`StartLine`/`EndLine`, `claude-code` `sed -n`/`cat`, `codex` shell/read, `opencode` titles): weight `1.0` (tagged `read`), merging overlapping/adjacent line ranges (`gap <= 10` lines) into compact spans (`L120-260, L610-690`).

**Topic-shift blending:** Compute high-IDF terms in the new prompt that have zero matches in the working set's files. If a substantial topic shift is detected (e.g., `#439`/`#441`/`#455`), allocate up to 2 of the `max_files` slots to top `RepoAnalysisSnapshot::rank` hits while keeping the top active working-set files, all within `max_chars`.

### 3.6 Deterministic Per-Repo Weight Calibration (`calibrate_signal_weights`)

When `cfg.auto_calibrate_weights == true` and `thread_history` contains `>= 5` completed task turns with recorded `diff_files`:

- Run a deterministic leave-one-out / chronological self-backtest across a small fixed candidate grid (e.g., 8 weight vectors spanning balanced `(1.5, 1.3, 0.8, 0.5, 0.3)`, BM25-heavy, Git-heavy, History-heavy, and Path-boosted profiles) against `git_commits` + `indexed_files` available for that repo.
- Maximize `Hit@5 + 0.5 * MeanRecall@5 + 0.25 * Hit@1` (breaking ties toward balanced defaults).
- Record `calibrated_weights` and `backtest_summary` (`evaluated_tasks`, `hit_at_1`, `hit_at_3`, `hit_at_5`, `mean_recall_at_5`, `mean_precision_at_5`) in `RepoAnalysisSnapshot`. When `< 5` tasks exist, preserve `SignalWeights::default()`.

---

## 4. Per-Repo Periodic Analysis Manager & Lifecycle (`crates/args0-server`)

### 4.1 Architecture: `RepoAnalysisManager` & `ProjectEntry`

Mirror `BackupManager` (`crates/args0-server/src/backup.rs`) so every open project in single-project or multi-project daemon mode (`crates/args0-server/src/daemon.rs`) maintains its own independent periodic analyzer:

- **`AppState` (`crates/args0-server/src/state.rs`):** Add `pub repo_analysis: Arc<RepoAnalysisManager>`.
- **`ProjectEntry` (`crates/args0-server/src/daemon.rs`):** Store `analysis_scheduler: tokio::task::JoinHandle<()>` alongside `backup_scheduler`.
  - Spawned in `DaemonState::open_project`.
  - Aborted cleanly in `DaemonState::remove_project` and `DaemonState::shutdown_all` (alongside `backup_scheduler` and `services.shutdown_all()`).
- **External persistence (`SEC-5`):** Saved exclusively to `${DATA_DIR}/repo-analysis.json` (same `${DATA_DIR}` holding `state.db`, `blobs/`, and `backups/`). Target Git repositories are never mutated.

### 4.2 Startup, Interval Schedule & Event Wakeups

1. **Startup:**
   - During `AppState` / `RepoAnalysisManager` construction, attempt a fast synchronous load of `${DATA_DIR}/repo-analysis.json` (rejecting mismatched `schema_version` or invalid JSON fail-open). The very first cold turn after daemon restart gets warm entry points immediately.
   - `spawn_scheduler` waits an initial staggered delay (`5s + (project_id_hash % 10)s` so multi-project daemons don't spike simultaneously) before performing the first watermark check.
2. **Interval & wakeup loop (`tokio::select!`):**
   - Sleeps `Duration::from_secs(cfg.analyze_interval_mins * 60)` (default `15` min; if `0`, parks on `notify.notified().await`).
   - Wakes early via `Notify` (debounced by 3 seconds) when:
     - Review Console / API merges or resets `repo_branch`,
     - Project config (`ignore_paths` or `[optimizer.entry_points]`) is updated, or
     - A user/CLI triggers `POST /api/optimizer/repo-analysis/refresh` or `args0 optimizer analyze --refresh`.

### 4.3 Two-Tier Watermark Short-Circuit & Incremental Rebuild

Before doing any I/O or indexing work, a tick executes a `< 1 ms` watermark check:

1. Read current `head_sha` (`git rev-parse HEAD` in `project_root`, or `"non-git"` fallback), `ignore_paths_hash` (SHA-256 of `cfg.ignore_paths`), and `max_msg_id` (`SELECT COALESCE(MAX(id), 0) FROM messages` in `state.db`).
2. **Tier 0 — Idle / Unchanged (`head_sha`, `ignore_paths_hash`, and `max_msg_id` all match):**
   - **No-op.** Updates `last_checked_at` and `next_run_at` in runtime state and returns immediately (zero disk writes, zero CPU).
3. **Tier 1 — Same Codebase (`head_sha` + `ignore_paths_hash` match), New Activity (`max_msg_id` increased):**
   - **Store-only incremental refresh** (`spawn_blocking`): re-mines `state.db` (`thread_history`, `usage_profile`, `calibrated_weights`, `backtest_summary`) and reuses the existing `indexed_files`, `doc_freq`, `git_commits`, and `cochange_edges` in memory without touching `git` or the filesystem.
4. **Tier 2 — Codebase Changed (`head_sha` or `ignore_paths_hash` changed, or no snapshot exists):**
   - **Full rebuild** inside `tokio::task::spawn_blocking`:
     1. Enumerate files via `git ls-tree -r --name-only HEAD` (or safe directory walk for non-git repos).
     2. Filter strictly through containment & noise guards: reject `.git/`, `.env` / `.env.*`, `.args0/state.db*`, `cfg.ignore_paths`, `args0_acp::files::is_noisy_generated_path` (`Cargo.lock`, `pnpm-lock.yaml`, `target/`, `web/dist/`, `*.min.*`, `*.map`), binaries (NUL byte in first 8 KiB), escaping symlinks (`resolve_safe_path`), files `> max_file_bytes` (256 KiB), capped at `max_indexed_files` (5,000).
     3. Build `IndexedFile` entries, `doc_freq`, `repo_orientation`, `instruction_files`, `git_commits` (`git log -n <git_log_depth> --name-only`), `cochange_edges`, `state.db` mining, and calibrated weights.
     4. Atomically write `${DATA_DIR}/repo-analysis.json` (`.tmp` + `sync_all` + `rename`) and swap `Arc<RepoAnalysisSnapshot>` under `RwLock`.

**Single-flight & fail-open:** A `running: bool` guard ensures concurrent ticks or manual triggers never overlap (manual callers wait or receive `"analysis already running"`), and any I/O or `git` error leaves the previous valid `Arc<RepoAnalysisSnapshot>` active while recording `last_error`.

### 4.4 Query-Time Worktree Overlay & Remote Runner Behavior

- **Local turns (`worktree_root = Some(wt_path)`):** When `dispatch_single_role` resolves entry points at dispatch time (`< 1 ms` read lock on `Arc<RepoAnalysisSnapshot>`), it checks `worktrees.porcelain_status_in(wt_path)` (or dirty file list from worktree state) and re-tokenizes only the dirty/untracked files in `wt_path` (typically 0–10 files, `< 2 ms`), applying containment + `is_noisy_generated_path` filters before ranking.
- **Remote runner turns (`worktree_root = None`, `crates/args0-server/src/dispatch.rs:2563`):** Packet assembly runs on the hub without a local checkout; `EntryPointEngine` cleanly queries the hub's `RepoAnalysisSnapshot` directly with zero remote round trips.

---

## 5. Cold-Turn Packet Assembly, Settings-Driven Reviewer Worktrees & Prepack Fixes

### 5.1 Cache-Stable `Repo Orientation` in `system_prompt` (`crates/args0-core/src/packet.rs`)

When `include_system == true` and `cfg.optimizer.entry_points.include_repo_orientation == true`, `assemble_packet_with_options` (via `PacketAssembleOptions`) appends a compact 1-line orientation pinned to `repo_branch` `HEAD`:

```text
Repo layout: crates/{args0-acp,args0-core,args0-kernel,args0-server,args0-store}, web/src, scripts | Instruction files: AGENTS.md=none, CLAUDE.md=none
```

- Because it depends only on the snapshot's `HEAD` layout (not on per-turn dirty diffs or prompts), every role and thread shares an **identical cacheable prefix** until `repo_branch` advances.
- Telling agents upfront whether `AGENTS.md` / `CLAUDE.md` exist eliminates `rg --files -g AGENTS.md` and `ls -la` opening calls.

### 5.2 Three Cold-Turn Entry-Point Modes (Hard Cap: `max_chars = 1,400`)

Injected into `packet.user_prompt` (alongside prepack, never mutating `system_prompt`) only when `include_system == true`:

1. **Mode 1 — Turn 0 / New Task (`EntryPointMode::Turn0Index`):**
   Used when no prior `result` turns exist in `conversation_id` (or when `include_thread_working_set == false`):
   ```markdown
   ## Suggested Entry Points (base b3f1119)
   - `.args0/config.toml` — `[acp.claude_code]` (L33-36)
   - `crates/args0-core/src/config.rs` — `struct AcpConfig` (L268-290), `struct ProjectConfig` (L15-66)
   - `crates/args0-server/src/api.rs` — `fn set_provider_spec` (L2118-2128), `fn collect_configured_providers` (L2133-2150)
   Recent related commits:
   - `537943e` feat: enforce ACP tool isolation across sessions (client.rs, config.rs, models.rs, packet.rs)
   ```
2. **Mode 2 — Mid-Thread Cold Worker (`EntryPointMode::ThreadWorkingSet`):**
   Used on cold turns for `RoleClass::Worker` when prior `result` turns exist in `conversation_id` (delegated `@Coder`, TTL/ceiling rotation, binding switch). Also feeds the touched-files list into `build_compact_handoff_turns` (`crates/args0-server/src/dispatch.rs:3922`):
   ```markdown
   ## Thread Working Set (prior turns in this thread)
   - `crates/args0-server/src/routing.rs` [edited] — L1-300, L801-1120
   - `crates/args0-server/src/dispatch.rs` [cited] — `fn acquire_or_spawn_session` (L3964-4190)
   - `crates/args0-core/src/config.rs` [read] — `[optimizer.session]` (L500-590)
   ```
   When the prompt shifts to a topic whose high-IDF terms are absent from the working set, blends up to 2 `Turn0Index` candidates within the same `1,400`-char cap.
3. **Mode 3 — Cold Reviewer (`EntryPointMode::ReviewerDiff`, `SEC-6` Strict):**
   Used for `RoleClass::Reviewer` (regardless of whether `git_policy` is `Scratch` or shared `Thread`):
   ```markdown
   ## Review Entry Points (active diff symbols)
   - `crates/args0-server/src/dispatch.rs` (+42/-18) — `fn assemble_and_optimize_packet` (L2993-3095)
   - `crates/args0-core/src/packet.rs` (+19/-3) — `fn format_worktree_prepack` (L555-592)
   ```
   **Hard isolation boundary:** Mode 3 builds pointers **strictly** from (a) the active worktree's changed files and enclosing symbols at `wt_root`, and (b) the reviewer's prompt + explicitly cited `#ID` items. It **never** reads parent-thread conversation messages or worker `tool_calls`.

### 5.3 Settings-Driven Reviewer Worktrees (`Scratch` vs. Shared `Thread`)

Users can configure `@Reviewer` in `.args0/config.toml` (or Role Studio) with either:
- `git_policy = "scratch"` (isolated ephemeral snapshot `scratch-*`), **or**
- `git_policy = "review-gated"` + `worktree_scope = "thread"` (sharing `thread-<id>` directly to avoid scratch-snapshot creation/hydration overhead).

All prepack, check-summary, and entry-point paths treat both uniformly without assuming `GitPolicy::Scratch`:

1. **Worktree diff & entry points:** Computed directly against `wt_root` vs. `wt_ctx.repo_branch` regardless of `git_policy`.
2. **Check-run freshness & inheritance (`build_worktree_prepack`, `crates/args0-server/src/dispatch.rs:2942`):**
   - If `@Reviewer` shares `thread-<id>`, `state.store.latest_check_runs(&wt_ctx.slug)` already finds the thread's check runs directly.
   - If `@Reviewer` runs in `GitPolicy::Scratch` and `latest_check_runs(&wt_ctx.slug)` is empty, inspect `wt_ctx.snapshot_from_worktree` (`src_slug`) and inherit `latest_check_runs(src_slug)` **only when** each run's `tree_sha` equals the scratch worktree's live `to_tree` SHA (guaranteeing checks are never falsely reported as passing on a drifted tree).
3. **Workflow instruction (`build_worktree_workflow_instruction`, `crates/args0-core/src/packet.rs:119`):**
   - Currently `GitPolicy::ReviewGated` tells every role *"Edit files without creating commits"*. Add a `is_reviewer` flag (`RoleClass::Reviewer` / `WorktreeContext.is_reviewer`) so a reviewer configured to share `thread-<id>` receives read-only review guidance:
     *"You are reviewing in the shared thread worktree `{slug}` (`{branch}`). Inspect files and run checks read-only; do not modify tracked files or create commits unless explicitly asked."*
4. **`SEC-6` invariant preserved:** Sharing the filesystem worktree never shares the worker's ACP session or `ThreadWorkingSet`; cold reviewers remain `SessionMode::Fresh` with `cold_reviewer_enforced = true` and see only the live worktree state, cited `#ID`s, and `ReviewerDiff` entry points.

### 5.4 Fixing the `9e3ca66` Cold-Reviewer Prepack Bypass (`dispatch.rs` & `packet.rs`)

Fix the two root causes that kept **93.3%** of cold reviewers running `git status` / `git diff` after commit `9e3ca66`:

1. **Remove the `ref_diffs` suppression in `crates/args0-server/src/dispatch.rs:3048-3057`:**
   - Replace `if !ref_diffs.is_empty() { None }` for reviewers with:
     - Always run `build_worktree_prepack(state, cfg, wt_ctx, wt_root, true)` on cold reviewer turns (`include_system && session_cfg.prepack_reviewer_diff`) so the reviewer **always** receives live `diff_stat`, `checks_summary`, and authoritative worktree `unified_diff`.
     - When live `prepack.unified_diff` covers the current worktree state and `!is_reviewer` isn't asking for historical turn comparisons, avoid duplicating redundant per-turn `ref_diffs` for files already covered by the authoritative worktree diff (keeping full `#ID` verdicts/prose intact).
   - Keep `prepack_worker_diff` behavior gated gracefully when `ref_diffs` is already inlined for a non-reviewer worker.
2. **Add explicit completeness / omission signaling in `format_worktree_prepack` (`crates/args0-core/src/packet.rs:555-585`):**
   - Pass/compute truncation metadata so the prepack explicitly tells the model whether it needs `git diff` at all:
     - If untruncated: `_Complete worktree diff attached (all N changed file(s)); skip git status / git diff --stat._`
     - If truncated: `_Diff truncated (X bytes omitted; run git diff -- <file> only for unshown files: a.rs, b.rs)._`

---

## 6. Closed-Loop Telemetry, CLI, API & Web UI Surface

### 6.1 Per-Turn Accuracy Tracking (`crates/args0-server/src/dispatch.rs`)

In `finalize_turn_output`, whenever an `EntryPointPlan` was produced for the turn (`Turn0Index`, `ThreadWorkingSet`, `ReviewerDiff`, or `Abstained`), evaluate predictions locally against the turn's actual `tool_calls`, `turn_diff` (`diff_files`), and cited response paths, and store under `messages.meta_json["entry_points"]`:

```json
{
  "mode": "turn0_index",
  "chars": 1162,
  "build_ms": 1,
  "predicted_files": ["web/src/App.tsx", "web/src/utils/threadPending.ts"],
  "hit_read_count": 2,
  "hit_target_count": 2,
  "hit_at_5": true,
  "precision_at_k": 0.4,
  "pre_edit_tool_calls": 4
}
```

### 6.2 HTTP API & WebSocket Events (`crates/args0-server/src/api.rs`)

All new routes sit inside the existing authenticated project router (`SEC-1` / `SEC-2`):

1. **`GET /api/optimizer/repo-analysis`:**
   - Returns runtime scheduler state (`enabled`, `interval_mins`, `running`, `last_run_at`, `last_checked_at`, `next_run_at`, `last_error`), snapshot summary (`head_sha`, `generated_at`, `indexed_files`, `indexed_symbols`, `git_commits`, `threads_mined`, `build_ms`, `repo_orientation`, `instruction_files`), `usage_profile`, `calibrated_weights`, `backtest_summary`, and live closed-loop `entry_points` accuracy aggregates (`turns_with_hints`, `abstained_turns`, `live_hit_at_5_pct`, `mean_precision_at_5`, `avg_pre_edit_calls_with_hints` vs. `baseline`).
2. **`POST /api/optimizer/repo-analysis/refresh`:**
   - Triggers an immediate Tier-2 rebuild (respecting single-flight mutex) and returns the updated `RepoAnalysisStatusView`.
3. **`GET /api/optimizer/metrics` (`optimizer_metrics_api`):**
   - Extend `TokenMetricsDashboard` (`crates/args0-store/src/db.rs`) with numeric entry-point rollups (`entry_point_hints_shown`, `entry_point_hit_rate`, `avg_pre_edit_tool_calls`).
4. **WebSocket broadcast:**
   - Emit `{"type": "repo_analysis_updated", "status": ...}` on completed background or manual refreshes (filtered behind authentication alongside `backup_completed` / `check_updated`).

### 6.3 CLI (`crates/args0-server/src/main.rs`)

Extend `OptimizerCommands` with `Analyze`:

```text
args0 optimizer analyze [--project <dir>] [--refresh] [--json]
```

- Without `--refresh`, loads `${DATA_DIR}/repo-analysis.json` (or runs an initial build if missing/stale). With `--refresh`, forces a full rebuild against current `HEAD` + `state.db` and writes the updated snapshot.
- Prints human-readable summary (or full JSON with `--json`): `HEAD`, indexed file/symbol counts, orientation line, empirical waste baseline (`unused_read_pct`, chunk-hunted hotspots, cold vs. warm pre-edit calls), calibrated weights, and self-backtest `Hit@1 / Hit@3 / Hit@5`.

### 6.4 Web UI (`web/src/components/OptimizerPanel.tsx`)

Add a **Repo Analysis & Entry Points** section inside `OptimizerPanel.tsx` (in the `metrics` view):

- **Scheduler Status Strip:** `Last run`, `Next run`, `Interval (15m)`, indexed files/commits/threads, `HEAD` short SHA, and an **Analyze Now** button (`POST /api/optimizer/repo-analysis/refresh`).
- **Accuracy & Exploration Metrics Cards:**
  - **Live Hit@5 / Mean Precision@5** (from `messages.meta_json["entry_points"]`)
  - **Pre-Edit Tool Calls** (cold turns with entry points vs. historical baseline)
  - **Repo Waste Profile** (`unused_read_pct`, top chunk-hunted hotspot files, calibrated signal weights, backtest `Hit@1/3/5`).

---

## 7. Security & Invariant Alignment (`SECURITY.md`)

| Invariant | How This Design Preserves It | Verification / Proof Obligation |
| :--- | :--- | :--- |
| **`SEC-1` / `SEC-2`** | `GET /api/optimizer/repo-analysis`, `POST /api/optimizer/repo-analysis/refresh`, and `repo_analysis_updated` WS events live behind existing bearer-auth middleware, `Host`/`Origin` allowlists, and WS auth filtering. | Route-table auth test asserts `401` unauthenticated on both endpoints and verifies unauthenticated WS sockets receive no `repo_analysis_updated` events. |
| **`SEC-5`** | `RepoAnalysisManager` indexes only repo-contained paths, rejecting `.git`, `.env*`, `.args0/state.db*`, `ignore_paths`, `is_noisy_generated_path`, and symlinks escaping `project_root` / `wt_root`. Persisted state lives strictly in project-scoped `${DATA_DIR}/repo-analysis.json` (zero cross-project leakage, never committed to repo). | Unit/integration tests verify symlink escapes, `.env`, and `.args0/state.db*` are excluded from `RepoAnalysisSnapshot` and from dirty worktree overlays. |
| **`SEC-6`** | Cold `@Reviewer` / `@Referee` turns (`RoleClass::Reviewer` or `SessionMode::Fresh`)—whether using `GitPolicy::Scratch` or sharing `thread-<id>`—**never** read parent-thread `messages`, worker `tool_calls`, or `ThreadWorkingSet`. Mode 3 derives entry points solely from the active worktree diff and cited `#ID`s. `ToolIsolationConfig` and role capability flags remain unchanged. | Extend `crates/args0-server/tests/security_isolation.rs` to assert that a cold reviewer packet (both `Scratch` and shared `Thread`) contains zero files/symbols present only in parent worker `tool_calls`. |
| **`SEC-8`** | `GET /api/optimizer/metrics` exposes only aggregate numeric counters (`hit_at_5`, `precision_at_k`, `pre_edit_tool_calls`, `unused_read_pct`). Prompt tokens, file paths, symbol names, commit subjects, and `repo-analysis.json` remain strictly local to the node. | Relay/API payload checks assert no repo file paths or symbol strings appear in aggregate numeric rollups. |

---

## 8. Phased Implementation Plan & Verification

### Phase 1 — Core Engine, Config & Packet Primitives (`args0-core`)
- Add `crates/args0-core/src/entry_points.rs`: identifier tokenizer + stemmer, `extract_prompt_query`, multi-language `#[cfg(test)]`-aware `extract_symbols`, `RepoAnalysisSnapshot` + BM25/Git/History/Path/Co-change RRF ranker, confidence abstinence gate, UTF-8-safe Pointer Card builder (`<= 1,400` chars), `ThreadWorkingSet` extractor/range-merger, and deterministic `calibrate_signal_weights`.
- Add `EntryPointsConfig` to `crates/args0-core/src/config.rs` under `OptimizerConfig`.
- Update `crates/args0-core/src/packet.rs`: cache-stable `repo_orientation` in `system_prompt`, `is_reviewer` read-only workflow guidance for shared-worktree reviewers in `build_worktree_workflow_instruction`, and explicit completeness/truncation footer in `format_worktree_prepack`.
- **Verification:** `cargo test -p args0-core` covering tokenization, symbol spans, `#[cfg(test)]` downweighting, RRF ranking, abstinence threshold, UTF-8 truncation, `ThreadWorkingSet` line-range merging, and weight calibration.

### Phase 2 — Per-Repo Periodic Manager, Dispatch & Reviewer Prepack Fix (`args0-server`)
- Add `crates/args0-server/src/repo_index.rs` (`RepoAnalysisManager`, two-tier watermark refresh, `spawn_blocking` builder, atomic `${DATA_DIR}/repo-analysis.json` persistence, `spawn_scheduler`, `Notify` wakeups).
- Wire `repo_analysis: Arc<RepoAnalysisManager>` into `AppState` (`crates/args0-server/src/state.rs`) and `analysis_scheduler` into `ProjectEntry` (`crates/args0-server/src/daemon.rs`), with clean abort on `remove_project` / `shutdown_all` and early wakeup on merges/config changes.
- Wire Modes 1–3, dirty worktree overlay, `build_compact_handoff_turns` enrichment, shared-or-scratch reviewer `tree_sha`-matched check inheritance, and the `ref_diffs` prepack bypass fix into `crates/args0-server/src/dispatch.rs`.
- **Verification:** Integration & security tests (`cargo test -p args0-server`) for scheduler watermark short-circuiting, atomic snapshot reload, `SEC-5` exclusion of secrets/escaping symlinks, `SEC-6` isolation across both `Scratch` and shared `Thread` reviewers, and cold-reviewer prepack inclusion when `ref_diffs` are present.

### Phase 3 — Closed-Loop Telemetry, CLI & Web UI (`args0-store`, `args0-server`, `web`)
- Record `messages.meta_json["entry_points"]` in `finalize_turn_output` (`crates/args0-server/src/dispatch.rs`) and aggregate numeric metrics in `query_token_metrics` (`crates/args0-store/src/db.rs`).
- Add `args0 optimizer analyze [--refresh] [--json]` (`crates/args0-server/src/main.rs`), `GET /api/optimizer/repo-analysis` + `POST /api/optimizer/repo-analysis/refresh` (`crates/args0-server/src/api.rs`), and `repo_analysis_updated` WebSocket broadcasts.
- Add the **Repo Analysis & Entry Points** card and live accuracy metrics to `web/src/components/OptimizerPanel.tsx`.
- **Verification:** Full `cargo test --workspace`, `cargo test --test 'security_*'`, `pnpm --dir web test`, `pnpm --dir web exec tsc --noEmit`, and `pnpm --dir web build`.
