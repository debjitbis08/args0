mod evidence;
use anyhow::{bail, Context, Result};
use args0_core::checks::{CheckRun, CheckStatus};
use args0_core::config::OptimizerConfig;
use args0_core::models::{Conversation, Message, MessageKind, TokenUsage, Turn, Verdict};
use args0_core::optimizer::{OptimizationReport, StageMetric};
use chrono::{TimeZone, Utc};
use rusqlite::{params, params_from_iter, types::Value as SqlValue, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationAttachmentRef {
    pub blob_hash: String,
    pub filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

impl ConversationAttachmentRef {
    /// Returns `<id>-<filename>` when `id` is present, otherwise `<filename>`.
    pub fn staged_filename(&self) -> String {
        match self.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => format!("{id}-{}", self.filename),
            None => self.filename.clone(),
        }
    }
}

pub fn extract_attachment_refs_from_meta(meta_json: &str) -> Vec<ConversationAttachmentRef> {
    let Ok(val) = serde_json::from_str::<Value>(meta_json) else {
        return Vec::new();
    };
    let Some(arr) = val.get("attachments").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let hash = obj
            .get("sha256")
            .or_else(|| obj.get("blob_hash"))
            .or_else(|| obj.get("hash"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(blob_hash) = hash else {
            continue;
        };
        let filename = obj
            .get("name")
            .or_else(|| obj.get("filename"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(blob_hash)
            .to_owned();
        let id = obj
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        out.push(ConversationAttachmentRef {
            blob_hash: blob_hash.to_owned(),
            filename,
            id,
        });
    }
    out
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchFilter {
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub kinds: Vec<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub verdict: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub has_diff: Option<bool>,
    #[serde(default)]
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub message: Message,
    pub snippet: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LedgerCounts {
    pub total: usize,
    pub records: usize,
    pub citations: usize,
    pub knowledge: usize,
    pub verdicts: usize,
    pub diffs: usize,
}

fn default_binding_id() -> String {
    "default".to_string()
}

fn normalize_binding_key(binding_id: &str) -> String {
    let trimmed = binding_id.trim();
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_ascii_lowercase()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedAgentSession {
    pub conversation_id: String,
    pub role: String,
    #[serde(default = "default_binding_id")]
    pub binding_id: String,
    pub provider: String,
    #[serde(default)]
    pub model: Option<String>,
    pub acp_session_id: String,
    pub worktree_path: String,
    pub updated_at: i64,
    #[serde(default)]
    pub last_input_tokens: Option<u64>,
    #[serde(default)]
    pub sent_ref_hashes_json: Option<String>,
    #[serde(default)]
    pub config_signature: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenLedgerEntry {
    pub id: i64,
    pub message_id: Option<i64>,
    pub conversation_id: String,
    pub role: String,
    pub provider: String,
    pub model: Option<String>,
    pub runner_node: String,
    pub session_mode: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub chars_before: usize,
    pub chars_after: usize,
    pub saved_tokens_estimate: u64,
    pub history_turns_before: usize,
    pub history_turns_after: usize,
    pub cache_prefix_hash: Option<String>,
    pub cache_prefix_reused: bool,
    pub stages: Vec<StageMetric>,
    pub external_plugin_used: bool,
    pub external_plugin_fallback: bool,
    pub cost_equivalent_usd: f64,
    pub saved_cost_equivalent_usd: f64,
    #[serde(default)]
    pub parent_run_id: Option<String>,
    #[serde(default)]
    pub delegated_by_message_id: Option<i64>,
    #[serde(default)]
    pub delegation_depth: usize,
    #[serde(default)]
    pub chain_id: Option<String>,
    #[serde(default)]
    pub binding_id: Option<String>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub family: Option<String>,
    #[serde(default)]
    pub selection_reason: Option<String>,
    /// Tool calls in this run that outlasted the provider prompt-cache lifetime.
    #[serde(default)]
    pub cold_resume_count: u64,
    /// Estimated prefill tokens re-sent across those cold resumes.
    #[serde(default)]
    pub cold_resume_est_prefill_tokens: u64,
    /// Instruction packs active for the role, as `name@rev7` labels.
    #[serde(default)]
    pub packs: Vec<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenMetricsTotals {
    pub runs: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub saved_tokens_estimate: u64,
    pub chars_before: u64,
    pub chars_after: u64,
    pub compaction_ratio_pct: f64,
    pub cache_hit_rate_pct: f64,
    pub cache_prefix_stability_pct: f64,
    pub cost_equivalent_usd: f64,
    pub saved_cost_equivalent_usd: f64,
    pub external_plugin_runs: u64,
    pub external_plugin_fallbacks: u64,
    pub today_tokens: u64,
    pub daily_token_budget: Option<u64>,
    pub budget_used_pct: Option<f64>,
    pub budget_status: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoleTokenStats {
    pub role: String,
    pub provider: String,
    pub runs: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub saved_tokens_estimate: u64,
    pub cost_equivalent_usd: f64,
    pub saved_cost_equivalent_usd: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DailyTokenStats {
    pub date: String,
    pub runs: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub saved_tokens_estimate: u64,
    pub cost_equivalent_usd: f64,
    pub saved_cost_equivalent_usd: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StageTokenStats {
    pub name: String,
    pub runs: u64,
    pub chars_saved: u64,
    pub tokens_saved: u64,
    pub avg_duration_ms: f64,
    pub error_count: u64,
    pub external: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionHygieneSummary {
    pub cold_cache_rotations: u64,
    pub context_ceiling_rotations: u64,
    pub estimated_uncached_prefill_avoided: u64,
    pub circuit_breaker_hits: u64,
    pub thinking_step_downs: u64,
}

/// Per-role usage split by the instruction packs that were active, for pack A/B comparison.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PackTokenStats {
    pub role: String,
    /// Comma-joined pack labels, or empty when no pack was active.
    pub packs: String,
    pub runs: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cost_equivalent_usd: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BindingTokenStats {
    pub role: String,
    pub binding_id: String,
    pub tier: Option<String>,
    pub provider: String,
    pub model: Option<String>,
    pub runs: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub saved_tokens_estimate: u64,
    pub cost_equivalent_usd: f64,
    pub saved_cost_equivalent_usd: f64,
    #[serde(default)]
    pub cold_resume_count: u64,
    #[serde(default)]
    pub cold_resume_est_prefill_tokens: u64,
}

/// Numeric-only summary. Prediction paths remain in the originating result.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EntryPointAccuracy {
    pub turns_with_hints: u64,
    pub abstained_turns: u64,
    pub live_hit_at_5_pct: Option<f64>,
    pub mean_precision_at_5: Option<f64>,
    pub avg_pre_edit_calls_with_hints: Option<f64>,
    /// Results with legacy hint metrics but no versioned observation. Their
    /// metrics mix exposure states and cannot be assigned to an arm.
    #[serde(default)]
    pub legacy_unobserved_turns: u64,
    /// Versioned observations grouped by experiment cohort. Every assigned
    /// turn is counted, including abstentions and dropped cards.
    #[serde(default)]
    pub cohorts: Vec<EntryPointCohortRow>,
}

/// One cohort of `entry_point_observation` records. Denominators are explicit
/// so unknown targets never masquerade as misses.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EntryPointCohortRow {
    pub experiment_id: String,
    pub arm: String,
    pub exposure: String,
    pub role_class: String,
    pub cold: Option<bool>,
    pub candidate_mode: Option<String>,
    pub turns: u64,
    pub target_known_turns: u64,
    pub target_unknown_turns: u64,
    pub scored_turns: u64,
    pub mean_recall_at_5: Option<f64>,
    pub mean_precision_at_5: Option<f64>,
    pub avg_context_lookup_calls: Option<f64>,
    pub avg_navigation_calls: Option<f64>,
    pub avg_total_calls: Option<f64>,
    pub edit_turns: u64,
    pub avg_calls_before_edit: Option<f64>,
    pub avg_acquisition_ms: Option<f64>,
    pub cost_known_turns: u64,
    pub avg_input_tokens: Option<f64>,
    pub avg_cost_usd: Option<f64>,
    #[serde(default)]
    pub conversations: u64,
    #[serde(default)]
    pub p50_acquisition_ms: Option<f64>,
    #[serde(default)]
    pub p95_acquisition_ms: Option<f64>,
}

/// Human-adjudicated review disposition persisted for P1/P6 quality tracking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewDispositionRow {
    pub id: String,
    pub conversation_id: String,
    pub message_id: Option<i64>,
    pub reviewer: String,
    pub strategy: String,
    pub confirmed: Vec<String>,
    pub false_positives: u64,
    pub created_at: i64,
}

/// Ranked deterministic offload opportunity aggregated from completed results.
///
/// Aggregates are anonymous counts (no conversation IDs, paths, commands, or secrets);
/// when a conversation is deleted, its prior contribution is not subtracted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OffloadOpportunityRow {
    pub sequence: String,
    pub role_class: String,
    pub session_kind: String,
    pub occurrences: u64,
    pub results: u64,
    pub avg_calls_in_pattern: f64,
    pub estimated_avoidable_calls: u64,
    pub cost_known_results: u64,
    pub cost_coverage: f64,
    pub avg_input_tokens: Option<f64>,
    pub avg_cost_usd: Option<f64>,
    pub first_seen: i64,
    pub last_seen: i64,
    pub candidate_replacement: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenMetricsDashboard {
    pub days: u32,
    pub conversation_id: Option<String>,
    pub totals: TokenMetricsTotals,
    pub by_role: Vec<RoleTokenStats>,
    #[serde(default)]
    pub by_binding: Vec<BindingTokenStats>,
    #[serde(default)]
    pub by_pack: Vec<PackTokenStats>,
    pub by_day: Vec<DailyTokenStats>,
    pub by_stage: Vec<StageTokenStats>,
    pub recent_runs: Vec<TokenLedgerEntry>,
    #[serde(default)]
    pub hygiene: SessionHygieneSummary,
    #[serde(default)]
    pub entry_point_hints_shown: u64,
    #[serde(default)]
    pub entry_point_hit_rate: f64,
    #[serde(default)]
    pub avg_pre_edit_tool_calls: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScratchpadItem {
    pub id: String,
    pub text: String,
    pub done: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

/// External SQLite store (WAL + FTS5) — strictly outside the target Git repository.
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
    db_path: PathBuf,
}

impl Store {
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self> {
        let db_path = db_path.as_ref().to_path_buf();
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&db_path)
            .with_context(|| format!("failed opening sqlite at {}", db_path.display()))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS conversations (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                group_name TEXT,
                created_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS evidence_pointers (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                project_id TEXT NOT NULL,
                conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
                role_scope TEXT NOT NULL DEFAULT 'worker' CHECK(role_scope='worker'),
                path TEXT NOT NULL,
                start_line INTEGER NOT NULL CHECK(start_line>0),
                end_line INTEGER NOT NULL CHECK(end_line>=start_line),
                content_sha256 TEXT NOT NULL,
                file_sha256 TEXT NOT NULL,
                policy_fingerprint TEXT NOT NULL,
                extractor_version INTEGER NOT NULL,
                tree_sha TEXT,
                origin_result_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
                created_at INTEGER NOT NULL,
                last_used_at INTEGER NOT NULL,
                bytes INTEGER NOT NULL,
                UNIQUE(conversation_id,role_scope,path,start_line,end_line,project_id)
            );
            CREATE INDEX IF NOT EXISTS evidence_lru ON evidence_pointers(project_id,last_used_at,id);

            CREATE TABLE IF NOT EXISTS scratch_generations (
                slug TEXT PRIMARY KEY,
                generation INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                conversation_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                role TEXT,
                content TEXT NOT NULL,
                refs_json TEXT NOT NULL DEFAULT '[]',
                verdict_json TEXT,
                diff_blob TEXT,
                usage_json TEXT,
                meta_json TEXT NOT NULL DEFAULT '{}',
                created_at INTEGER NOT NULL,
                parent_run_id TEXT,
                delegated_by_message_id INTEGER,
                delegation_depth INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS agent_sessions (
                conversation_id TEXT NOT NULL,
                role TEXT NOT NULL,
                binding_id TEXT NOT NULL DEFAULT 'default',
                provider TEXT NOT NULL,
                model TEXT,
                acp_session_id TEXT NOT NULL,
                worktree_path TEXT NOT NULL,
                updated_at INTEGER NOT NULL,
                last_input_tokens INTEGER,
                sent_ref_hashes_json TEXT,
                config_signature TEXT,
                PRIMARY KEY (conversation_id, role, binding_id)
            );

            CREATE TABLE IF NOT EXISTS token_ledger (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                message_id INTEGER,
                conversation_id TEXT NOT NULL,
                role TEXT NOT NULL,
                provider TEXT NOT NULL,
                model TEXT,
                runner_node TEXT NOT NULL DEFAULT 'local',
                session_mode TEXT NOT NULL,
                input_tokens INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                cached_tokens INTEGER NOT NULL DEFAULT 0,
                chars_before INTEGER NOT NULL DEFAULT 0,
                chars_after INTEGER NOT NULL DEFAULT 0,
                saved_tokens_estimate INTEGER NOT NULL DEFAULT 0,
                history_turns_before INTEGER NOT NULL DEFAULT 0,
                history_turns_after INTEGER NOT NULL DEFAULT 0,
                cache_prefix_hash TEXT,
                cache_prefix_reused INTEGER NOT NULL DEFAULT 0,
                stages_json TEXT NOT NULL DEFAULT '[]',
                external_plugin_used INTEGER NOT NULL DEFAULT 0,
                external_plugin_fallback INTEGER NOT NULL DEFAULT 0,
                cost_equivalent_usd REAL NOT NULL DEFAULT 0.0,
                saved_cost_equivalent_usd REAL NOT NULL DEFAULT 0.0,
                parent_run_id TEXT,
                delegated_by_message_id INTEGER,
                delegation_depth INTEGER NOT NULL DEFAULT 0,
                chain_id TEXT,
                binding_id TEXT,
                tier TEXT,
                family TEXT,
                selection_reason TEXT,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_token_ledger_created ON token_ledger(created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_token_ledger_role ON token_ledger(role);

            CREATE TABLE IF NOT EXISTS check_runs (
                id TEXT PRIMARY KEY,
                worktree TEXT NOT NULL,
                name TEXT NOT NULL,
                cmd TEXT NOT NULL,
                required INTEGER NOT NULL DEFAULT 1,
                tree_sha TEXT,
                status TEXT NOT NULL,
                exit_code INTEGER,
                created_at INTEGER NOT NULL,
                started_at INTEGER,
                finished_at INTEGER,
                duration_ms INTEGER,
                output TEXT NOT NULL DEFAULT '',
                output_truncated INTEGER NOT NULL DEFAULT 0,
                triggered_by TEXT NOT NULL DEFAULT '',
                error TEXT,
                spec_fingerprint TEXT,
                source_run_id TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_check_runs_wt_name ON check_runs(worktree, name, created_at DESC);

            -- Result metadata kept after its thread is hard-deleted, so usage analytics
            -- (session hygiene, entry-point accuracy) still count those runs. Metadata
            -- only: message content is not retained.
            CREATE TABLE IF NOT EXISTS deleted_result_telemetry (
                message_id INTEGER PRIMARY KEY,
                conversation_id TEXT NOT NULL,
                role TEXT,
                meta_json TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS offload_watermark (
                project_id TEXT PRIMARY KEY,
                last_message_id INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS offload_patterns (
                project_id TEXT NOT NULL,
                sequence TEXT NOT NULL,
                role_class TEXT NOT NULL,
                session_kind TEXT NOT NULL,
                occurrences INTEGER NOT NULL,
                results INTEGER NOT NULL,
                total_calls INTEGER NOT NULL,
                cost_known_results INTEGER NOT NULL,
                sum_input_tokens INTEGER NOT NULL,
                sum_cost_usd REAL NOT NULL,
                first_seen INTEGER NOT NULL,
                last_seen INTEGER NOT NULL,
                PRIMARY KEY(project_id, sequence, role_class, session_kind)
            );

            CREATE TABLE IF NOT EXISTS job_followups (
                run_id TEXT PRIMARY KEY,
                conversation_id TEXT NOT NULL,
                conversation_incarnation TEXT NOT NULL DEFAULT '',
                role TEXT NOT NULL,
                binding_id TEXT,
                scratch_slug TEXT,
                scratch_generation INTEGER,
                created_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS review_dispositions (
                id TEXT PRIMARY KEY,
                conversation_id TEXT NOT NULL,
                message_id INTEGER,
                reviewer TEXT NOT NULL,
                strategy TEXT NOT NULL,
                confirmed_json TEXT NOT NULL,
                false_positives INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_review_dispositions_conv
                ON review_dispositions(conversation_id, created_at DESC);

            CREATE TABLE IF NOT EXISTS scratchpad_items (
                id TEXT PRIMARY KEY,
                text TEXT NOT NULL,
                done INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_scratchpad_items_order
                ON scratchpad_items(done ASC, created_at DESC);

            CREATE TABLE IF NOT EXISTS project_settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            ",
        )?;

        Self::ensure_conversation_columns(&conn)?;
        Self::ensure_delegation_columns(&conn)?;
        Self::ensure_fts_schema(&conn)?;
        Self::ensure_token_ledger_backfill(&conn)?;
        Self::ensure_check_run_columns(&conn)?;
        Self::ensure_agent_session_columns(&conn)?;
        Self::ensure_job_followup_columns(&conn)?;

        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path,
        };
        store.ensure_default_conversation()?;
        Ok(store)
    }

    fn ensure_job_followup_columns(conn: &Connection) -> Result<()> {
        let mut cols = Vec::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(job_followups)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for col in rows {
                cols.push(col?);
            }
        }
        if !cols.iter().any(|c| c == "conversation_incarnation") {
            conn.execute(
                "ALTER TABLE job_followups ADD COLUMN conversation_incarnation TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        if !cols.iter().any(|c| c == "scratch_slug") {
            conn.execute("ALTER TABLE job_followups ADD COLUMN scratch_slug TEXT", [])?;
        }
        if !cols.iter().any(|c| c == "scratch_generation") {
            conn.execute("ALTER TABLE job_followups ADD COLUMN scratch_generation INTEGER", [])?;
        }
        Ok(())
    }

    fn ensure_conversation_columns(conn: &Connection) -> Result<()> {
        let mut conv_cols = Vec::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(conversations)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for col in rows {
                conv_cols.push(col?);
            }
        }
        if !conv_cols.iter().any(|c| c == "group_name") {
            conn.execute("ALTER TABLE conversations ADD COLUMN group_name TEXT", [])?;
        }
        if !conv_cols.iter().any(|c| c == "incarnation") {
            conn.execute("ALTER TABLE conversations ADD COLUMN incarnation TEXT NOT NULL DEFAULT ''", [])?;
        }
        if !conv_cols.iter().any(|c| c == "auto_title") {
            conn.execute("ALTER TABLE conversations ADD COLUMN auto_title INTEGER NOT NULL DEFAULT 0", [])?;
        }
        if !conv_cols.iter().any(|c| c == "last_activity_at") {
            conn.execute(
                "ALTER TABLE conversations ADD COLUMN last_activity_at INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
            conn.execute(
                "UPDATE conversations SET last_activity_at = MAX(created_at, COALESCE(
                    (SELECT MAX(m.created_at) FROM messages m WHERE m.conversation_id = conversations.id),
                    0))",
                [],
            )?;
        }
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_conversations_activity ON conversations(last_activity_at DESC, id DESC)",
            [],
        )?;
        let mut stmt = conn.prepare("SELECT id FROM conversations WHERE incarnation = ''")?;
        let ids = stmt.query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in ids {
            conn.execute("UPDATE conversations SET incarnation = ?1 WHERE id = ?2 AND incarnation = ''",
                params![uuid::Uuid::new_v4().to_string(), id])?;
        }
        Ok(())
    }

    fn ensure_agent_session_columns(conn: &Connection) -> Result<()> {
        let mut cols = Vec::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(agent_sessions)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for col in rows {
                cols.push(col?);
            }
        }
        if !cols.iter().any(|c| c == "binding_id") {
            let has_last_input = cols.iter().any(|c| c == "last_input_tokens");
            let has_sent_refs = cols.iter().any(|c| c == "sent_ref_hashes_json");
            let last_input_expr = if has_last_input {
                "last_input_tokens"
            } else {
                "NULL"
            };
            let sent_refs_expr = if has_sent_refs {
                "sent_ref_hashes_json"
            } else {
                "NULL"
            };
            let migrate_sql = format!(
                "BEGIN IMMEDIATE;
                 CREATE TABLE agent_sessions_v2 (
                     conversation_id TEXT NOT NULL,
                     role TEXT NOT NULL,
                     binding_id TEXT NOT NULL DEFAULT 'default',
                     provider TEXT NOT NULL,
                     model TEXT,
                     acp_session_id TEXT NOT NULL,
                     worktree_path TEXT NOT NULL,
                     updated_at INTEGER NOT NULL,
                     last_input_tokens INTEGER,
                     sent_ref_hashes_json TEXT,
                     config_signature TEXT,
                     PRIMARY KEY (conversation_id, role, binding_id)
                 );
                 INSERT INTO agent_sessions_v2 (
                     conversation_id, role, binding_id, provider, model,
                     acp_session_id, worktree_path, updated_at,
                     last_input_tokens, sent_ref_hashes_json, config_signature
                 )
                 SELECT conversation_id, role, 'default', provider, NULL,
                        acp_session_id, worktree_path, updated_at,
                        {last_input_expr}, {sent_refs_expr}, NULL
                 FROM agent_sessions;
                 DROP TABLE agent_sessions;
                 ALTER TABLE agent_sessions_v2 RENAME TO agent_sessions;
                 COMMIT;"
            );
            conn.execute_batch(&migrate_sql)?;
            return Ok(());
        }
        if !cols.iter().any(|c| c == "model") {
            conn.execute("ALTER TABLE agent_sessions ADD COLUMN model TEXT", [])?;
        }
        if !cols.iter().any(|c| c == "last_input_tokens") {
            conn.execute(
                "ALTER TABLE agent_sessions ADD COLUMN last_input_tokens INTEGER",
                [],
            )?;
        }
        if !cols.iter().any(|c| c == "sent_ref_hashes_json") {
            conn.execute(
                "ALTER TABLE agent_sessions ADD COLUMN sent_ref_hashes_json TEXT",
                [],
            )?;
        }
        if !cols.iter().any(|c| c == "config_signature") {
            conn.execute(
                "ALTER TABLE agent_sessions ADD COLUMN config_signature TEXT",
                [],
            )?;
        }
        Ok(())
    }

    fn ensure_delegation_columns(conn: &Connection) -> Result<()> {
        let mut msg_cols = Vec::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(messages)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for col in rows {
                msg_cols.push(col?);
            }
        }
        if !msg_cols.iter().any(|c| c == "parent_run_id") {
            conn.execute("ALTER TABLE messages ADD COLUMN parent_run_id TEXT", [])?;
        }
        if !msg_cols.iter().any(|c| c == "delegated_by_message_id") {
            conn.execute(
                "ALTER TABLE messages ADD COLUMN delegated_by_message_id INTEGER",
                [],
            )?;
        }
        if !msg_cols.iter().any(|c| c == "delegation_depth") {
            conn.execute(
                "ALTER TABLE messages ADD COLUMN delegation_depth INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }

        let mut tl_cols = Vec::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(token_ledger)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for col in rows {
                tl_cols.push(col?);
            }
        }
        if !tl_cols.iter().any(|c| c == "parent_run_id") {
            conn.execute("ALTER TABLE token_ledger ADD COLUMN parent_run_id TEXT", [])?;
        }
        if !tl_cols.iter().any(|c| c == "delegated_by_message_id") {
            conn.execute(
                "ALTER TABLE token_ledger ADD COLUMN delegated_by_message_id INTEGER",
                [],
            )?;
        }
        if !tl_cols.iter().any(|c| c == "delegation_depth") {
            conn.execute(
                "ALTER TABLE token_ledger ADD COLUMN delegation_depth INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !tl_cols.iter().any(|c| c == "chain_id") {
            conn.execute("ALTER TABLE token_ledger ADD COLUMN chain_id TEXT", [])?;
        }
        if !tl_cols.iter().any(|c| c == "binding_id") {
            conn.execute("ALTER TABLE token_ledger ADD COLUMN binding_id TEXT", [])?;
        }
        if !tl_cols.iter().any(|c| c == "tier") {
            conn.execute("ALTER TABLE token_ledger ADD COLUMN tier TEXT", [])?;
        }
        if !tl_cols.iter().any(|c| c == "family") {
            conn.execute("ALTER TABLE token_ledger ADD COLUMN family TEXT", [])?;
        }
        if !tl_cols.iter().any(|c| c == "selection_reason") {
            conn.execute("ALTER TABLE token_ledger ADD COLUMN selection_reason TEXT", [])?;
        }
        if !tl_cols.iter().any(|c| c == "cold_resume_count") {
            conn.execute(
                "ALTER TABLE token_ledger ADD COLUMN cold_resume_count INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !tl_cols.iter().any(|c| c == "packs") {
            conn.execute("ALTER TABLE token_ledger ADD COLUMN packs TEXT", [])?;
        }
        if !tl_cols.iter().any(|c| c == "cold_resume_est_prefill_tokens") {
            conn.execute(
                "ALTER TABLE token_ledger ADD COLUMN cold_resume_est_prefill_tokens INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }

        conn.execute_batch(
            "
            CREATE INDEX IF NOT EXISTS idx_messages_delegated_by ON messages(delegated_by_message_id);
            CREATE INDEX IF NOT EXISTS idx_messages_parent_run ON messages(parent_run_id);
            CREATE INDEX IF NOT EXISTS idx_token_ledger_chain ON token_ledger(chain_id);
            ",
        )?;
        Ok(())
    }

    fn ensure_fts_schema(conn: &Connection) -> Result<()> {
        let existing_sql: Option<String> = match conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='messages_fts'",
            [],
            |r| r.get(0),
        ) {
            Ok(s) => s,
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(e.into()),
        };

        let needs_rebuild = match existing_sql {
            Some(ref sql) => !sql.contains("verdict_json") || !sql.contains("meta_json"),
            None => true,
        };

        if needs_rebuild {
            conn.execute_batch(
                "
                DROP TRIGGER IF EXISTS messages_ai;
                DROP TRIGGER IF EXISTS messages_ad;
                DROP TRIGGER IF EXISTS messages_au;
                DROP TABLE IF EXISTS messages_fts;

                CREATE VIRTUAL TABLE messages_fts USING fts5(
                    content,
                    role,
                    kind,
                    verdict_json,
                    meta_json,
                    content='messages',
                    content_rowid='id'
                );

                CREATE TRIGGER messages_ai AFTER INSERT ON messages BEGIN
                    INSERT INTO messages_fts(rowid, content, role, kind, verdict_json, meta_json)
                    VALUES (
                        new.id,
                        new.content,
                        coalesce(new.role, ''),
                        new.kind,
                        coalesce(new.verdict_json, ''),
                        coalesce(new.meta_json, '{}')
                    );
                END;

                CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, content, role, kind, verdict_json, meta_json)
                    VALUES (
                        'delete',
                        old.id,
                        old.content,
                        coalesce(old.role, ''),
                        old.kind,
                        coalesce(old.verdict_json, ''),
                        coalesce(old.meta_json, '{}')
                    );
                END;

                CREATE TRIGGER messages_au AFTER UPDATE ON messages BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, content, role, kind, verdict_json, meta_json)
                    VALUES (
                        'delete',
                        old.id,
                        old.content,
                        coalesce(old.role, ''),
                        old.kind,
                        coalesce(old.verdict_json, ''),
                        coalesce(old.meta_json, '{}')
                    );
                    INSERT INTO messages_fts(rowid, content, role, kind, verdict_json, meta_json)
                    VALUES (
                        new.id,
                        new.content,
                        coalesce(new.role, ''),
                        new.kind,
                        coalesce(new.verdict_json, ''),
                        coalesce(new.meta_json, '{}')
                    );
                END;

                INSERT INTO messages_fts(messages_fts) VALUES('rebuild');
                ",
            )?;
        } else {
            conn.execute_batch(
                "
                CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
                    INSERT INTO messages_fts(rowid, content, role, kind, verdict_json, meta_json)
                    VALUES (
                        new.id,
                        new.content,
                        coalesce(new.role, ''),
                        new.kind,
                        coalesce(new.verdict_json, ''),
                        coalesce(new.meta_json, '{}')
                    );
                END;

                CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, content, role, kind, verdict_json, meta_json)
                    VALUES (
                        'delete',
                        old.id,
                        old.content,
                        coalesce(old.role, ''),
                        old.kind,
                        coalesce(old.verdict_json, ''),
                        coalesce(old.meta_json, '{}')
                    );
                END;

                CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE ON messages BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, content, role, kind, verdict_json, meta_json)
                    VALUES (
                        'delete',
                        old.id,
                        old.content,
                        coalesce(old.role, ''),
                        old.kind,
                        coalesce(old.verdict_json, ''),
                        coalesce(old.meta_json, '{}')
                    );
                    INSERT INTO messages_fts(rowid, content, role, kind, verdict_json, meta_json)
                    VALUES (
                        new.id,
                        new.content,
                        coalesce(new.role, ''),
                        new.kind,
                        coalesce(new.verdict_json, ''),
                        coalesce(new.meta_json, '{}')
                    );
                END;
                ",
            )?;
        }

        Ok(())
    }

    fn ensure_token_ledger_backfill(conn: &Connection) -> Result<()> {
        let existing: i64 =
            conn.query_row("SELECT COUNT(*) FROM token_ledger", [], |r| r.get(0))?;
        if existing > 0 {
            return Ok(());
        }

        let mut stmt = conn.prepare(
            "SELECT id, conversation_id, role, usage_json, meta_json, created_at,
                    parent_run_id, delegated_by_message_id, delegation_depth
             FROM messages
             WHERE usage_json IS NOT NULL
             ORDER BY id ASC",
        )?;
        let rows: Vec<(
            i64,
            String,
            Option<String>,
            String,
            String,
            i64,
            Option<String>,
            Option<i64>,
            i64,
        )> = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(stmt);

        if rows.is_empty() {
            return Ok(());
        }

        let default_opt = OptimizerConfig::default();
        for (
            msg_id,
            conv_id,
            role_opt,
            usage_raw,
            meta_raw,
            created_at,
            parent_run_id,
            delegated_by_message_id,
            delegation_depth,
        ) in rows
        {
            let Ok(usage) = serde_json::from_str::<TokenUsage>(&usage_raw) else {
                continue;
            };
            let meta: HashMap<String, Value> =
                serde_json::from_str(&meta_raw).unwrap_or_default();
            let role = role_opt.unwrap_or_else(|| "Agent".to_string());
            let provider = meta
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let model = meta
                .get("model")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let runner_node = meta
                .get("runner_node")
                .and_then(Value::as_str)
                .unwrap_or("local")
                .to_string();
            let session_mode = meta
                .get("session_mode")
                .and_then(Value::as_str)
                .unwrap_or("continue")
                .to_string();
            let chain_id = meta
                .get("chain_id")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let opt_report = meta
                .get("optimization")
                .and_then(|v| serde_json::from_value::<OptimizationReport>(v.clone()).ok());
            let chars_before = opt_report
                .as_ref()
                .map(|r| r.chars_before)
                .or_else(|| {
                    meta.get("packet_chars_before")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                })
                .unwrap_or(0);
            let chars_after = opt_report
                .as_ref()
                .map(|r| r.chars_after)
                .or_else(|| {
                    meta.get("packet_chars_after")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                })
                .unwrap_or(0);
            let stages_json = opt_report
                .as_ref()
                .and_then(|r| serde_json::to_string(&r.stage_metrics).ok())
                .unwrap_or_else(|| "[]".to_string());
            let (cost_usd, saved_usd) =
                default_opt.estimate_cost_usd(&provider, model.as_deref(), &usage);

            conn.execute(
                "INSERT INTO token_ledger (
                    message_id, conversation_id, role, provider, model, runner_node, session_mode,
                    input_tokens, output_tokens, cached_tokens, chars_before, chars_after,
                    saved_tokens_estimate, history_turns_before, history_turns_after,
                    cache_prefix_hash, cache_prefix_reused, stages_json,
                    external_plugin_used, external_plugin_fallback,
                    cost_equivalent_usd, saved_cost_equivalent_usd,
                    parent_run_id, delegated_by_message_id, delegation_depth, chain_id, created_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27)",
                params![
                    msg_id,
                    conv_id,
                    role,
                    provider,
                    model,
                    runner_node,
                    session_mode,
                    usage.input_tokens as i64,
                    usage.output_tokens as i64,
                    usage.cached_tokens as i64,
                    chars_before as i64,
                    chars_after as i64,
                    usage.saved_tokens_estimate as i64,
                    opt_report.as_ref().map(|r| r.history_turns_before as i64).unwrap_or(0),
                    opt_report.as_ref().map(|r| r.history_turns_after as i64).unwrap_or(0),
                    opt_report.as_ref().and_then(|r| r.cache_prefix_hash.clone()),
                    if opt_report.as_ref().is_some_and(|r| r.cache_prefix_reused) { 1i64 } else { 0i64 },
                    stages_json,
                    if opt_report.as_ref().is_some_and(|r| r.external_plugin_used) { 1i64 } else { 0i64 },
                    if opt_report.as_ref().is_some_and(|r| r.external_plugin_fallback) { 1i64 } else { 0i64 },
                    cost_usd,
                    saved_usd,
                    parent_run_id,
                    delegated_by_message_id,
                    delegation_depth,
                    chain_id,
                    created_at,
                ],
            )?;
        }

        Ok(())
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn ensure_default_conversation(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0))?;
        if count == 0 {
            conn.execute(
                "INSERT INTO conversations (id, title, created_at, incarnation, last_activity_at) VALUES (?1, ?2, ?3, ?4, ?3)",
                params!["main", "Main Research Stream", Utc::now().timestamp(), uuid::Uuid::new_v4().to_string()],
            )?;
        }
        Ok(())
    }

    /// All conversations: `main` first, then newest activity first.
    pub fn list_conversations(&self) -> Result<Vec<Conversation>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, group_name, created_at, incarnation, last_activity_at FROM conversations
             ORDER BY (id = 'main') DESC, last_activity_at DESC, id DESC",
        )?;
        let rows = stmt.query_map([], row_to_conversation)?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// One page of non-main conversations, newest activity first. `after` is the
    /// `(last_activity_at, id)` of the last row of the previous page. Returns the page
    /// and the cursor for the next one (`None` when this was the last page).
    pub fn list_conversations_page(
        &self,
        limit: usize,
        after: Option<(i64, &str)>,
    ) -> Result<(Vec<Conversation>, Option<(i64, String)>)> {
        let limit = limit.clamp(1, 500);
        let conn = self.conn.lock().unwrap();
        let (cursor_ts, cursor_id) = match after {
            Some((ts, id)) => (Some(ts), Some(id)),
            None => (None, None),
        };
        let mut stmt = conn.prepare(
            "SELECT id, title, group_name, created_at, incarnation, last_activity_at FROM conversations
             WHERE id != 'main'
               AND (?1 IS NULL OR last_activity_at < ?1 OR (last_activity_at = ?1 AND id < ?2))
             ORDER BY last_activity_at DESC, id DESC
             LIMIT ?3",
        )?;
        let mut rows = stmt
            .query_map(params![cursor_ts, cursor_id, (limit + 1) as i64], row_to_conversation)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let next = if rows.len() > limit {
            rows.truncate(limit);
            rows.last().map(|c| (c.last_activity_at, c.id.clone()))
        } else {
            None
        };
        Ok((rows, next))
    }

    pub fn get_conversation(&self, id: &str) -> Result<Option<Conversation>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, group_name, created_at, incarnation, last_activity_at FROM conversations WHERE id = ?1",
        )?;
        match stmt.query_row(params![id], row_to_conversation) {
            Ok(c) => Ok(Some(c)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn create_conversation(&self, id: Option<&str>, title: &str) -> Result<Conversation> {
        self.create_conversation_in_group(id, title, None)
    }

    pub fn create_conversation_in_group(
        &self,
        id: Option<&str>,
        title: &str,
        group_name: Option<&str>,
    ) -> Result<Conversation> {
        // A blank title means "name it for me": store a placeholder and let the first
        // prompt rename it (see `auto_title_conversation`).
        let auto_title = title.trim().is_empty();
        let clean_title = if auto_title { UNTITLED_CONVERSATION_TITLE } else { title.trim() };
        let clean_group = validate_group_name(group_name)?;
        let conn = self.conn.lock().unwrap();
        let conv_id = match id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(explicit) => {
                let slug = sanitize_conv_id(explicit);
                if slug.is_empty() {
                    bail!("conversation id cannot be empty");
                }
                let exists: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM conversations WHERE id = ?1",
                    params![slug],
                    |r| r.get(0),
                )?;
                if exists > 0 {
                    bail!("conversation `{slug}` already exists");
                }
                slug
            }
            None if auto_title => loop {
                // The placeholder title would slug to the same id every time, so pick a
                // short random id instead; it also names the thread's worktree.
                let candidate = format!("t-{}", &uuid::Uuid::new_v4().simple().to_string()[..6]);
                let exists: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM conversations WHERE id = ?1",
                    params![candidate],
                    |r| r.get(0),
                )?;
                if exists == 0 {
                    break candidate;
                }
            },
            None => {
                let base = sanitize_conv_id(clean_title);
                let base = if base.is_empty() {
                    "thread".to_string()
                } else {
                    base.chars().take(24).collect::<String>()
                };
                let mut candidate = base.clone();
                let mut n = 2u32;
                loop {
                    let exists: i64 = conn.query_row(
                        "SELECT COUNT(*) FROM conversations WHERE id = ?1",
                        params![candidate],
                        |r| r.get(0),
                    )?;
                    if exists == 0 {
                        break candidate;
                    }
                    candidate = format!("{base}-{n}");
                    n += 1;
                }
            }
        };

        let created_at = Utc::now().timestamp();
        let incarnation = uuid::Uuid::new_v4().to_string();
        conn.execute(
            "INSERT INTO conversations (id, title, group_name, created_at, incarnation, auto_title, last_activity_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?4)",
            params![
                conv_id,
                clean_title,
                clean_group,
                created_at,
                incarnation,
                if auto_title { AUTO_TITLE_UNTITLED } else { AUTO_TITLE_PINNED }
            ],
        )?;
        Ok(Conversation {
            incarnation,
            id: conv_id,
            title: clean_title.to_string(),
            group_name: clean_group,
            created_at,
            last_activity_at: created_at,
        })
    }

    pub fn rename_conversation(&self, id: &str, title: &str) -> Result<Option<Conversation>> {
        self.update_conversation(id, Some(title), None)
    }

    pub fn update_conversation(
        &self,
        id: &str,
        title: Option<&str>,
        group_name: Option<Option<&str>>,
    ) -> Result<Option<Conversation>> {
        let next_title = match title {
            Some(raw) => {
                let clean = raw.trim();
                if clean.is_empty() {
                    bail!("conversation title cannot be empty");
                }
                Some(clean.to_string())
            }
            None => None,
        };
        let next_group = match group_name {
            Some(raw) => Some(validate_group_name(raw)?),
            None => None,
        };

        let conn = self.conn.lock().unwrap();
        let existing = match conn.query_row(
            "SELECT id, title, group_name, created_at, incarnation, last_activity_at FROM conversations WHERE id = ?1",
            params![id],
            row_to_conversation,
        ) {
            Ok(c) => c,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
            Err(e) => return Err(e.into()),
        };

        let title_edited = next_title.is_some();
        let final_title = next_title.unwrap_or(existing.title);
        let final_group = next_group.unwrap_or(existing.group_name);
        // An explicit title edit pins the name; the first prompt no longer renames it.
        conn.execute(
            "UPDATE conversations SET title = ?1, group_name = ?2, \
             auto_title = CASE WHEN ?4 THEN ?5 ELSE auto_title END WHERE id = ?3",
            params![final_title, final_group, id, title_edited, AUTO_TITLE_PINNED],
        )?;
        Ok(Some(Conversation {
            incarnation: existing.incarnation,
            id: existing.id,
            title: final_title,
            group_name: final_group,
            created_at: existing.created_at,
            last_activity_at: existing.last_activity_at,
        }))
    }

    /// Gives a still-untitled conversation a provisional title cut from `prompt` (its
    /// first user message), so the sidebar shows something while the AI title is being
    /// generated. Returns the updated conversation only on that first transition;
    /// `None` when the thread is already named or `prompt` has no text.
    pub fn provisional_title_conversation(&self, id: &str, prompt: &str) -> Result<Option<Conversation>> {
        let Some(title) = derive_conversation_title(prompt) else {
            return Ok(None);
        };
        self.set_title_where_auto(id, &title, &[AUTO_TITLE_UNTITLED], AUTO_TITLE_PROVISIONAL)
    }

    /// Stores the AI-generated title unless the user renamed the thread meanwhile.
    pub fn apply_ai_conversation_title(&self, id: &str, title: &str) -> Result<Option<Conversation>> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(None);
        }
        self.set_title_where_auto(
            id,
            title,
            &[AUTO_TITLE_UNTITLED, AUTO_TITLE_PROVISIONAL],
            AUTO_TITLE_PINNED,
        )
    }

    fn set_title_where_auto(
        &self,
        id: &str,
        title: &str,
        from_states: &[i64],
        to_state: i64,
    ) -> Result<Option<Conversation>> {
        let conn = self.conn.lock().unwrap();
        let mut updated = 0;
        for from in from_states {
            updated += conn.execute(
                "UPDATE conversations SET title = ?1, auto_title = ?2 WHERE id = ?3 AND auto_title = ?4",
                params![title, to_state, id, from],
            )?;
        }
        if updated == 0 {
            return Ok(None);
        }
        let conv = conn.query_row(
            "SELECT id, title, group_name, created_at, incarnation, last_activity_at FROM conversations WHERE id = ?1",
            params![id],
            row_to_conversation,
        )?;
        Ok(Some(conv))
    }

    pub fn rename_conversation_group(
        &self,
        old_name: &str,
        new_name: Option<&str>,
    ) -> Result<usize> {
        let clean_old = old_name.trim();
        if clean_old.is_empty() {
            bail!("group name cannot be empty");
        }
        let next_group = validate_group_name(new_name)?;
        let conn = self.conn.lock().unwrap();
        let updated = conn.execute(
            "UPDATE conversations SET group_name = ?1 WHERE group_name = ?2",
            params![next_group, clean_old],
        )?;
        Ok(updated)
    }

    pub fn get_scratch_generation(&self, slug: &str) -> Result<u64> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row(
            "SELECT generation FROM scratch_generations WHERE slug = ?1",
            params![slug],
            |row| row.get(0),
        ).optional()?.unwrap_or(0))
    }

    pub fn increment_scratch_generation(&self, slug: &str) -> Result<u64> {
        self.advance_scratch_generation(slug, 1)
    }

    pub fn advance_scratch_generation(&self, slug: &str, min_next: u64) -> Result<u64> {
        let min_next = min_next.max(1);
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let generation = tx.query_row(
            "INSERT INTO scratch_generations (slug, generation) VALUES (?1, ?2)
             ON CONFLICT(slug) DO UPDATE SET generation = MAX(generation + 1, ?2)
             RETURNING generation",
            params![slug, min_next],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(generation)
    }

    pub fn conversation_matches_incarnation(
        &self,
        conversation_id: &str,
        incarnation: &str,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Self::matches_incarnation(&conn, conversation_id, incarnation)
    }

    fn matches_incarnation(conn: &Connection, conversation_id: &str, incarnation: &str) -> Result<bool> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1 AND incarnation = ?2)",
            params![conversation_id, incarnation],
            |row| row.get(0),
        )?)
    }

    pub fn delete_conversation(&self, id: &str) -> Result<Option<String>> {
        if id == "main" {
            bail!("cannot delete the main conversation");
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let incarnation = tx.query_row(
            "SELECT incarnation FROM conversations WHERE id = ?1",
            params![id],
            |row| row.get(0),
        ).optional()?;
        tx.execute(
            "DELETE FROM agent_sessions WHERE conversation_id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM job_followups WHERE conversation_id = ?1",
            params![id],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO deleted_result_telemetry (message_id, conversation_id, role, meta_json, created_at)
             SELECT id, conversation_id, role, meta_json, created_at FROM messages
             WHERE conversation_id = ?1 AND kind = 'result' AND meta_json IS NOT NULL AND meta_json != '{}'",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM messages WHERE conversation_id = ?1",
            params![id],
        )?;
        tx.execute("DELETE FROM conversations WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(incarnation)
    }

    /// Returns all canonical attachment blob hashes referenced by any live message in SQLite.
    pub fn list_referenced_attachment_blobs(&self) -> Result<std::collections::HashSet<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT meta_json FROM messages WHERE meta_json IS NOT NULL AND meta_json != '{}' AND meta_json LIKE '%attachments%'",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut hashes = std::collections::HashSet::new();
        for row in rows {
            let meta_json = row?;
            for att in extract_attachment_refs_from_meta(&meta_json) {
                hashes.insert(att.blob_hash);
            }
        }
        Ok(hashes)
    }

    /// Returns all attachment references recorded on messages in a specific conversation
    /// (deduplicated by `(blob_hash, filename)`), used to re-materialize evicted staged files.
    pub fn list_conversation_attachment_refs(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<ConversationAttachmentRef>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT meta_json FROM messages WHERE conversation_id = ?1 AND meta_json IS NOT NULL AND meta_json != '{}' AND meta_json LIKE '%attachments%' ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![conversation_id], |row| row.get::<_, String>(0))?;
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for row in rows {
            let meta_json = row?;
            for att in extract_attachment_refs_from_meta(&meta_json) {
                let key = (att.blob_hash.clone(), att.staged_filename());
                if seen.insert(key) {
                    out.push(att);
                }
            }
        }
        Ok(out)
    }

    pub fn insert_message_with_incarnation(
        &self,
        conversation_id: &str,
        kind: MessageKind,
        role: Option<&str>,
        content: &str,
        refs: &[i64],
        verdict: Option<&Verdict>,
        diff_blob: Option<&str>,
        usage: Option<&TokenUsage>,
        meta: &HashMap<String, serde_json::Value>,
    ) -> Result<Option<(Message, String)>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(incarnation) = tx
            .query_row(
                "SELECT incarnation FROM conversations WHERE id = ?1",
                params![conversation_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let message = Self::insert_message_on(
            &tx,
            conversation_id,
            kind,
            role,
            content,
            refs,
            verdict,
            diff_blob,
            usage,
            meta,
        )?;
        tx.commit()?;
        Ok(Some((message, incarnation)))
    }

    pub fn insert_message(
        &self,
        conversation_id: &str,
        kind: MessageKind,
        role: Option<&str>,
        content: &str,
        refs: &[i64],
        verdict: Option<&Verdict>,
        diff_blob: Option<&str>,
        usage: Option<&TokenUsage>,
        meta: &HashMap<String, serde_json::Value>,
    ) -> Result<Message> {
        let conn = self.conn.lock().unwrap();
        Self::insert_message_on(&conn, conversation_id, kind, role, content, refs, verdict, diff_blob, usage, meta)
    }

    pub fn insert_message_for_incarnation(
        &self,
        conversation_id: &str,
        incarnation: &str,
        kind: MessageKind,
        role: Option<&str>,
        content: &str,
        refs: &[i64],
        verdict: Option<&Verdict>,
        diff_blob: Option<&str>,
        usage: Option<&TokenUsage>,
        meta: &HashMap<String, serde_json::Value>,
    ) -> Result<Option<Message>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !Self::matches_incarnation(&tx, conversation_id, incarnation)? {
            return Ok(None);
        }
        let message = Self::insert_message_on(&tx, conversation_id, kind, role, content, refs, verdict, diff_blob, usage, meta)?;
        tx.commit()?;
        Ok(Some(message))
    }

    fn insert_message_on(
        conn: &Connection,
        conversation_id: &str,
        kind: MessageKind,
        role: Option<&str>,
        content: &str,
        refs: &[i64],
        verdict: Option<&Verdict>,
        diff_blob: Option<&str>,
        usage: Option<&TokenUsage>,
        meta: &HashMap<String, serde_json::Value>,
    ) -> Result<Message> {
        let now = Utc::now().timestamp();
        let kind_str = serde_json::to_value(&kind)?
            .as_str()
            .unwrap_or("note")
            .to_string();
        let refs_json = serde_json::to_string(refs)?;
        let verdict_json = verdict.map(serde_json::to_string).transpose()?;
        let usage_json = usage.map(serde_json::to_string).transpose()?;
        let meta_json = serde_json::to_string(meta)?;
        let parent_run_id = meta
            .get("parent_run_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let delegated_by_message_id = meta.get("delegated_by_message_id").and_then(Value::as_i64);
        let delegation_depth = meta
            .get("delegation_depth")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;

        conn.execute(
            "INSERT INTO messages (conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                conversation_id,
                kind_str,
                role,
                content,
                refs_json,
                verdict_json,
                diff_blob,
                usage_json,
                meta_json,
                now,
                parent_run_id,
                delegated_by_message_id,
                delegation_depth as i64
            ],
        )?;
        let id = conn.last_insert_rowid();
        conn.execute(
            "UPDATE conversations SET last_activity_at = MAX(last_activity_at, ?2) WHERE id = ?1",
            params![conversation_id, now],
        )?;
        Ok(Message {
            id,
            conversation_id: conversation_id.to_string(),
            kind,
            role: role.map(ToString::to_string),
            content: content.to_string(),
            refs: refs.to_vec(),
            verdict: verdict.cloned(),
            diff_blob: diff_blob.map(ToString::to_string),
            usage: usage.cloned(),
            meta: meta.clone(),
            parent_run_id,
            delegated_by_message_id,
            delegation_depth,
            created_at: now,
        })
    }

    pub fn get_message(&self, id: i64) -> Result<Option<Message>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
             FROM messages WHERE id = ?1",
        )?;
        match stmt.query_row(params![id], row_to_message) {
            Ok(msg) => Ok(Some(msg)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn get_messages_by_ids(&self, ids: &[i64]) -> Result<Vec<Message>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::with_capacity(ids.len());
        let mut stmt = conn.prepare(
            "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
             FROM messages WHERE id = ?1",
        )?;
        for id in ids {
            if let Ok(msg) = stmt.query_row(params![id], row_to_message) {
                out.push(msg);
            }
        }
        Ok(out)
    }

    pub fn list_messages(&self, conversation_id: Option<&str>, limit: usize) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        if let Some(cid) = conversation_id {
            let mut stmt = conn.prepare(
                "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
                 FROM messages WHERE conversation_id = ?1 ORDER BY id DESC LIMIT ?2",
            )?;
            let mut items: Vec<Message> = stmt
                .query_map(params![cid, limit as i64], row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            items.reverse();
            Ok(items)
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
                 FROM messages ORDER BY id DESC LIMIT ?1",
            )?;
            let mut items: Vec<Message> = stmt
                .query_map(params![limit as i64], row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            items.reverse();
            Ok(items)
        }
    }

    /// High-water mark for project-local analysis.
    pub fn max_message_id(&self) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row("SELECT COALESCE(MAX(id), 0) FROM messages", [], |r| r.get(0))?)
    }

    /// Returns the most recent results at the selected watermark in chronological order.
    pub fn recent_results(
        &self,
        conversation_id: Option<&str>,
        through_id: i64,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let columns = "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth FROM messages";
        let sql = if conversation_id.is_some() {
            format!("{columns} WHERE conversation_id = ?3 AND kind = 'result' AND id <= ?1 ORDER BY id DESC LIMIT ?2")
        } else {
            format!("{columns} WHERE kind = 'result' AND id <= ?1 ORDER BY id DESC LIMIT ?2")
        };
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = match conversation_id {
            Some(id) => stmt.query(params![through_id, limit as i64, id])?,
            None => stmt.query(params![through_id, limit as i64])?,
        };
        let mut messages = Vec::new();
        while let Some(row) = rows.next()? {
            messages.push(row_to_message(row)?);
        }
        messages.reverse();
        Ok(messages)
    }

    /// Lists messages that produced a captured diff blob, ordered most recent first.
    pub fn list_messages_with_diffs(
        &self,
        conversation_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        if let Some(cid) = conversation_id {
            let mut stmt = conn.prepare(
                "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
                 FROM messages
                 WHERE conversation_id = ?1 AND diff_blob IS NOT NULL
                 ORDER BY id DESC LIMIT ?2",
            )?;
            let items = stmt
                .query_map(params![cid, limit as i64], row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(items)
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
                 FROM messages
                 WHERE diff_blob IS NOT NULL
                 ORDER BY id DESC LIMIT ?1",
            )?;
            let items = stmt
                .query_map(params![limit as i64], row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(items)
        }
    }

    /// Returns chronological invocation/result turns for a `(conversation_id, role)` pair.
    pub fn list_role_turns(
        &self,
        conversation_id: &str,
        role: &str,
        limit: usize,
    ) -> Result<Vec<Turn>> {
        let conn = self.conn.lock().unwrap();
        let role_lower = role.to_ascii_lowercase();
        let turns = if limit == 0 {
            let mut stmt = conn.prepare(
                "SELECT kind, content
                 FROM messages
                 WHERE conversation_id = ?1
                   AND LOWER(COALESCE(role, '')) = ?2
                   AND kind IN ('invocation', 'result')
                 ORDER BY id ASC",
            )?;
            let items = stmt
                .query_map(params![conversation_id, role_lower], |r| {
                    let kind: String = r.get(0)?;
                    let content: String = r.get(1)?;
                    let turn_role = if kind == "invocation" {
                        "user"
                    } else {
                        "assistant"
                    };
                    Ok(Turn {
                        role: turn_role.to_string(),
                        content,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            items
        } else {
            let mut stmt = conn.prepare(
                "SELECT kind, content
                 FROM messages
                 WHERE conversation_id = ?1
                   AND LOWER(COALESCE(role, '')) = ?2
                   AND kind IN ('invocation', 'result')
                 ORDER BY id DESC
                 LIMIT ?3",
            )?;
            let mut items = stmt
                .query_map(params![conversation_id, role_lower, limit as i64], |r| {
                    let kind: String = r.get(0)?;
                    let content: String = r.get(1)?;
                    let turn_role = if kind == "invocation" {
                        "user"
                    } else {
                        "assistant"
                    };
                    Ok(Turn {
                        role: turn_role.to_string(),
                        content,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            items.reverse();
            items
        };
        Ok(turns)
    }

    pub fn upsert_agent_session(&self, session: &SavedAgentSession) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        Self::upsert_agent_session_on(&conn, session)
    }

    pub fn upsert_agent_session_for_incarnation(
        &self,
        session: &SavedAgentSession,
        incarnation: &str,
    ) -> Result<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !Self::matches_incarnation(&tx, &session.conversation_id, incarnation)? {
            return Ok(false);
        }
        Self::upsert_agent_session_on(&tx, session)?;
        tx.commit()?;
        Ok(true)
    }

    fn upsert_agent_session_on(conn: &Connection, session: &SavedAgentSession) -> Result<()> {
        let role_key = session.role.to_ascii_lowercase();
        let binding_key = normalize_binding_key(&session.binding_id);
        let last_input_tokens = session.last_input_tokens.map(|v| v as i64);
        conn.execute(
            "INSERT INTO agent_sessions (conversation_id, role, binding_id, provider, model, acp_session_id, worktree_path, updated_at, last_input_tokens, sent_ref_hashes_json, config_signature)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(conversation_id, role, binding_id) DO UPDATE SET
                 provider = excluded.provider,
                 model = excluded.model,
                 acp_session_id = excluded.acp_session_id,
                 worktree_path = excluded.worktree_path,
                 updated_at = excluded.updated_at,
                 last_input_tokens = COALESCE(excluded.last_input_tokens, agent_sessions.last_input_tokens),
                 sent_ref_hashes_json = COALESCE(excluded.sent_ref_hashes_json, agent_sessions.sent_ref_hashes_json),
                 config_signature = COALESCE(excluded.config_signature, agent_sessions.config_signature)",
            params![
                session.conversation_id,
                role_key,
                binding_key,
                session.provider,
                session.model,
                session.acp_session_id,
                session.worktree_path,
                session.updated_at,
                last_input_tokens,
                session.sent_ref_hashes_json,
                session.config_signature,
            ],
        )?;
        Ok(())
    }

    pub fn get_agent_session(
        &self,
        conversation_id: &str,
        role: &str,
        binding_id: &str,
    ) -> Result<Option<SavedAgentSession>> {
        let conn = self.conn.lock().unwrap();
        let role_key = role.to_ascii_lowercase();
        let binding_key = normalize_binding_key(binding_id);
        let mut stmt = conn.prepare(
            "SELECT conversation_id, role, binding_id, provider, model, acp_session_id, worktree_path, updated_at, last_input_tokens, sent_ref_hashes_json, config_signature
             FROM agent_sessions
             WHERE conversation_id = ?1 AND role = ?2 AND binding_id = ?3",
        )?;
        match stmt.query_row(params![conversation_id, role_key, binding_key], |r| {
            let last_input_tokens: Option<i64> = r.get(8)?;
            Ok(SavedAgentSession {
                conversation_id: r.get(0)?,
                role: r.get(1)?,
                binding_id: r.get(2)?,
                provider: r.get(3)?,
                model: r.get(4)?,
                acp_session_id: r.get(5)?,
                worktree_path: r.get(6)?,
                updated_at: r.get(7)?,
                last_input_tokens: last_input_tokens.and_then(|v| u64::try_from(v).ok()),
                sent_ref_hashes_json: r.get(9)?,
                config_signature: r.get(10)?,
            })
        }) {
            Ok(s) => Ok(Some(s)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn list_agent_sessions(
        &self,
        conversation_id: &str,
        role: &str,
    ) -> Result<Vec<SavedAgentSession>> {
        let conn = self.conn.lock().unwrap();
        let role_key = role.to_ascii_lowercase();
        let mut stmt = conn.prepare(
            "SELECT conversation_id, role, binding_id, provider, model, acp_session_id, worktree_path, updated_at, last_input_tokens, sent_ref_hashes_json, config_signature
             FROM agent_sessions
             WHERE conversation_id = ?1 AND role = ?2
             ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map(params![conversation_id, role_key], |r| {
            let last_input_tokens: Option<i64> = r.get(8)?;
            Ok(SavedAgentSession {
                conversation_id: r.get(0)?,
                role: r.get(1)?,
                binding_id: r.get(2)?,
                provider: r.get(3)?,
                model: r.get(4)?,
                acp_session_id: r.get(5)?,
                worktree_path: r.get(6)?,
                updated_at: r.get(7)?,
                last_input_tokens: last_input_tokens.and_then(|v| u64::try_from(v).ok()),
                sent_ref_hashes_json: r.get(9)?,
                config_signature: r.get(10)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn delete_agent_session(
        &self,
        conversation_id: &str,
        role: &str,
        binding_id: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        Self::delete_agent_session_on(&conn, conversation_id, role, binding_id)
    }

    pub fn delete_agent_session_for_incarnation(
        &self,
        conversation_id: &str,
        incarnation: &str,
        role: &str,
        binding_id: Option<&str>,
    ) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if Self::matches_incarnation(&tx, conversation_id, incarnation)? {
            Self::delete_agent_session_on(&tx, conversation_id, role, binding_id)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn delete_agent_session_on(
        conn: &Connection,
        conversation_id: &str,
        role: &str,
        binding_id: Option<&str>,
    ) -> Result<()> {
        let role_key = role.to_ascii_lowercase();
        if let Some(bid) = binding_id {
            let binding_key = normalize_binding_key(bid);
            conn.execute(
                "DELETE FROM agent_sessions WHERE conversation_id = ?1 AND role = ?2 AND binding_id = ?3",
                params![conversation_id, role_key, binding_key],
            )?;
        } else {
            conn.execute(
                "DELETE FROM agent_sessions WHERE conversation_id = ?1 AND role = ?2",
                params![conversation_id, role_key],
            )?;
        }
        Ok(())
    }

    pub fn delete_agent_sessions_for_role(&self, role: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let role_key = role.to_ascii_lowercase();
        conn.execute(
            "DELETE FROM agent_sessions WHERE role = ?1",
            params![role_key],
        )?;
        Ok(())
    }

    pub fn delete_agent_sessions_for_role_binding(&self, role: &str, binding_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let role_key = role.to_ascii_lowercase();
        let binding_key = normalize_binding_key(binding_id);
        conn.execute(
            "DELETE FROM agent_sessions WHERE role = ?1 AND binding_id = ?2",
            params![role_key, binding_key],
        )?;
        Ok(())
    }

    /// Returns distinct lowercase model families (most-recent-first) that authored diff-bearing
    /// worker results in `conversation_id` since the latest passing reviewer verdict.
    pub fn recent_thread_author_families(
        &self,
        conversation_id: &str,
        reviewer_roles: &[String],
        limit: usize,
    ) -> Result<Vec<String>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().unwrap();
        let scan_limit = (limit.max(10) * 5) as i64;
        // Routing needs provider identity only. Do not deserialize a worker's tool-call data.
        let mut stmt = conn.prepare(
            "SELECT role, verdict_json, diff_blob,
                    CASE json_type(meta, '$.family') WHEN 'text' THEN json_extract(meta, '$.family') END,
                    CASE json_type(meta, '$.provider') WHEN 'text' THEN json_extract(meta, '$.provider') END,
                    CASE json_type(meta, '$.model') WHEN 'text' THEN json_extract(meta, '$.model') END
             FROM (
                SELECT id, role, verdict_json, diff_blob,
                       CASE WHEN json_valid(meta_json) THEN meta_json ELSE '{}' END AS meta
                FROM messages
                WHERE conversation_id = ?1 AND kind = 'result'
                ORDER BY id DESC LIMIT ?2
             ) ORDER BY id DESC",
        )?;
        let rows = stmt.query_map(params![conversation_id, scan_limit], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;

        let mut families: Vec<String> = Vec::new();
        for row in rows {
            let (role_opt, verdict_json, diff_blob, family, provider, model) = row?;
            if let Some(ref vj) = verdict_json {
                if let Ok(verdict) = serde_json::from_str::<Verdict>(vj) {
                    if verdict.verdict.is_passing() {
                        break;
                    }
                }
            }
            if let Some(ref role_name) = role_opt {
                if reviewer_roles
                    .iter()
                    .any(|r| r.eq_ignore_ascii_case(role_name))
                {
                    continue;
                }
            }
            if !diff_blob
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            {
                continue;
            }
            let explicit_family = family.as_deref().map(str::trim)
                .filter(|s| !s.is_empty()).map(str::to_ascii_lowercase);
            let family = explicit_family.or_else(|| {
                let provider_str = provider.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
                let provider = match provider_str.to_ascii_lowercase().as_str() {
                    "agy" => args0_core::models::AcpProvider::Agy,
                    "claude-code" => args0_core::models::AcpProvider::ClaudeCode,
                    "codex" => args0_core::models::AcpProvider::Codex,
                    other => args0_core::models::AcpProvider::Custom(other.to_string()),
                };
                Some(args0_core::models::infer_model_family(&provider, model.as_deref()))
            });
            if let Some(fam) = family {
                if !families.iter().any(|existing| existing == &fam) {
                    families.push(fam);
                    if families.len() >= limit {
                        break;
                    }
                }
            }
        }
        Ok(families)
    }

    pub fn delete_agent_sessions_for_worktree_path(&self, worktree_path: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM agent_sessions WHERE worktree_path = ?1",
            params![worktree_path],
        )?;
        Ok(())
    }

    pub fn update_message(
        &self,
        id: i64,
        kind: Option<MessageKind>,
        content: &str,
        refs: &[i64],
        verdict: Option<&Verdict>,
        update_verdict: bool,
        meta: &HashMap<String, Value>,
    ) -> Result<Option<Message>> {
        let conn = self.conn.lock().unwrap();
        let current = {
            let mut stmt = conn.prepare(
                "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
                 FROM messages WHERE id = ?1",
            )?;
            match stmt.query_row(params![id], row_to_message) {
                Ok(m) => m,
                Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        };

        let next_kind = kind.unwrap_or(current.kind);
        let kind_str = serde_json::to_value(&next_kind)?
            .as_str()
            .unwrap_or("note")
            .to_string();
        let refs_json = serde_json::to_string(refs)?;
        let next_verdict = if update_verdict {
            verdict.cloned()
        } else {
            current.verdict.clone()
        };
        let verdict_json = next_verdict.as_ref().map(serde_json::to_string).transpose()?;
        let meta_json = serde_json::to_string(meta)?;

        conn.execute(
            "UPDATE messages
             SET kind = ?1, content = ?2, refs_json = ?3, verdict_json = ?4, meta_json = ?5
             WHERE id = ?6",
            params![kind_str, content, refs_json, verdict_json, meta_json, id],
        )?;

        let mut stmt = conn.prepare(
            "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
             FROM messages WHERE id = ?1",
        )?;
        Ok(Some(stmt.query_row(params![id], row_to_message)?))
    }

    pub fn set_message_verdict(&self, id: i64, verdict: Option<&Verdict>) -> Result<Option<Message>> {
        let conn = self.conn.lock().unwrap();
        let verdict_json = verdict.map(serde_json::to_string).transpose()?;
        let changed = conn.execute(
            "UPDATE messages SET verdict_json = ?1 WHERE id = ?2",
            params![verdict_json, id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let mut stmt = conn.prepare(
            "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
             FROM messages WHERE id = ?1",
        )?;
        Ok(Some(stmt.query_row(params![id], row_to_message)?))
    }

    pub fn merge_message_meta(
        &self,
        id: i64,
        patch: &HashMap<String, Value>,
    ) -> Result<Option<Message>> {
        let conn = self.conn.lock().unwrap();
        let mut msg = {
            let mut stmt = conn.prepare(
                "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
                 FROM messages WHERE id = ?1",
            )?;
            match stmt.query_row(params![id], row_to_message) {
                Ok(m) => m,
                Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        };
        for (k, v) in patch {
            msg.meta.insert(k.clone(), v.clone());
        }
        let meta_json = serde_json::to_string(&msg.meta)?;
        conn.execute(
            "UPDATE messages SET meta_json = ?1 WHERE id = ?2",
            params![meta_json, id],
        )?;
        Ok(Some(msg))
    }

    pub fn set_message_pinned(&self, id: i64, pinned: bool) -> Result<Option<Message>> {
        let conn = self.conn.lock().unwrap();
        let mut msg = {
            let mut stmt = conn.prepare(
                "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
                 FROM messages WHERE id = ?1",
            )?;
            match stmt.query_row(params![id], row_to_message) {
                Ok(m) => m,
                Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        };
        if pinned {
            if msg.meta.get("pinned_at").and_then(Value::as_i64).is_none() {
                msg.meta
                    .insert("pinned_at".into(), Value::from(Utc::now().timestamp_millis()));
            }
        } else {
            msg.meta.remove("pinned_at");
        }
        let meta_json = serde_json::to_string(&msg.meta)?;
        conn.execute(
            "UPDATE messages SET meta_json = ?1 WHERE id = ?2",
            params![meta_json, id],
        )?;
        Ok(Some(msg))
    }

    pub fn list_pinned_messages(
        &self,
        conversation_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        if let Some(cid) = conversation_id {
            let mut stmt = conn.prepare(
                "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
                 FROM messages
                 WHERE conversation_id = ?1
                   AND json_valid(meta_json)
                   AND json_extract(meta_json, '$.pinned_at') IS NOT NULL
                 ORDER BY CAST(json_extract(meta_json, '$.pinned_at') AS INTEGER) DESC, id DESC
                 LIMIT ?2",
            )?;
            let items: Vec<Message> = stmt
                .query_map(params![cid, limit as i64], row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(items)
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
                 FROM messages
                 WHERE json_valid(meta_json)
                   AND json_extract(meta_json, '$.pinned_at') IS NOT NULL
                 ORDER BY CAST(json_extract(meta_json, '$.pinned_at') AS INTEGER) DESC, id DESC
                 LIMIT ?1",
            )?;
            let items: Vec<Message> = stmt
                .query_map(params![limit as i64], row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(items)
        }
    }

    /// Ids of messages in a conversation produced under `parent_run_id` (a delegated child's
    /// invocation or result) that aren't linked to a parent message yet.
    pub fn list_unlinked_child_ids(
        &self,
        conversation_id: &str,
        parent_run_id: &str,
    ) -> Result<Vec<i64>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id FROM messages
             WHERE conversation_id = ?1 AND parent_run_id = ?2 AND delegated_by_message_id IS NULL
             ORDER BY id",
        )?;
        let ids = stmt
            .query_map(params![conversation_id, parent_run_id], |row| row.get(0))?
            .collect::<std::result::Result<Vec<i64>, _>>()?;
        Ok(ids)
    }

    pub fn update_delegated_by_message(
        &self,
        child_message_id: i64,
        parent_message_id: i64,
    ) -> Result<Option<Message>> {
        let conn = self.conn.lock().unwrap();
        let mut msg = {
            let mut stmt = conn.prepare(
                "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
                 FROM messages WHERE id = ?1",
            )?;
            match stmt.query_row(params![child_message_id], row_to_message) {
                Ok(m) => m,
                Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        };
        msg.delegated_by_message_id = Some(parent_message_id);
        msg.meta.insert(
            "delegated_by_message_id".into(),
            Value::from(parent_message_id),
        );
        let meta_json = serde_json::to_string(&msg.meta)?;
        conn.execute(
            "UPDATE messages SET delegated_by_message_id = ?1, meta_json = ?2 WHERE id = ?3",
            params![parent_message_id, meta_json, child_message_id],
        )?;
        conn.execute(
            "UPDATE token_ledger SET delegated_by_message_id = ?1 WHERE message_id = ?2",
            params![parent_message_id, child_message_id],
        )?;
        Ok(Some(msg))
    }

    pub fn delete_message(&self, id: i64) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let deleted = conn.execute("DELETE FROM messages WHERE id = ?1", params![id])?;
        Ok(deleted > 0)
    }

    pub fn find_verdicts_referencing(
        &self,
        message_ids: &[i64],
        limit: usize,
    ) -> Result<Vec<Message>> {
        if message_ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
             FROM messages
             WHERE verdict_json IS NOT NULL
             ORDER BY id DESC",
        )?;
        let rows = stmt
            .query_map([], row_to_message)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut out = Vec::new();
        for msg in rows {
            if msg.refs.iter().any(|r| message_ids.contains(r)) {
                out.push(msg);
                if limit > 0 && out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    pub fn list_diff_messages_for_worktree(
        &self,
        slug: &str,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
             FROM messages
             WHERE diff_blob IS NOT NULL
             ORDER BY id DESC",
        )?;
        let rows = stmt
            .query_map([], row_to_message)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut out = Vec::new();
        for msg in rows {
            if msg.meta.get("worktree").and_then(Value::as_str) == Some(slug) {
                out.push(msg);
                if limit > 0 && out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Full-text search across all research messages/records/verdicts via FTS5.
    pub fn search_messages(&self, query: &str, limit: usize) -> Result<Vec<Message>> {
        let Some(fts_query) = build_safe_fts_query(query) else {
            return Ok(Vec::new());
        };
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT m.id, m.conversation_id, m.kind, m.role, m.content, m.refs_json, m.verdict_json, m.diff_blob, m.usage_json, m.meta_json, m.created_at, m.parent_run_id, m.delegated_by_message_id, m.delegation_depth
             FROM messages_fts f
             JOIN messages m ON m.id = f.rowid
             WHERE messages_fts MATCH ?1
             ORDER BY bm25(messages_fts)
             LIMIT ?2",
        )?;
        let items = stmt
            .query_map(params![fts_query, limit.max(1) as i64], row_to_message)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(items)
    }

    /// Filtered research ledger & message search with safe FTS5 query construction.
    pub fn search_filtered(&self, filter: &SearchFilter) -> Result<Vec<SearchHit>> {
        let effective_limit = if filter.limit == 0 {
            100
        } else {
            filter.limit.min(500)
        };
        let needs_rust_post_filter = filter
            .tag
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty())
            || filter
                .verdict
                .as_deref()
                .is_some_and(|v| !v.trim().is_empty() && !v.eq_ignore_ascii_case("any"));
        let sql_limit = if needs_rust_post_filter {
            (effective_limit * 5).max(500)
        } else {
            effective_limit
        };

        let raw_trimmed = filter.query.trim();
        let direct_id = raw_trimmed
            .strip_prefix('#')
            .unwrap_or(raw_trimmed)
            .parse::<i64>()
            .ok();
        let fts_query = build_safe_fts_query(raw_trimmed);

        let conn = self.conn.lock().unwrap();
        let mut hits = Vec::new();

        if let Some(id) = direct_id {
            let mut stmt = conn.prepare(
                "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at, parent_run_id, delegated_by_message_id, delegation_depth
                 FROM messages WHERE id = ?1",
            )?;
            if let Ok(msg) = stmt.query_row(params![id], row_to_message) {
                if message_matches_filter(&msg, filter) {
                    hits.push(SearchHit {
                        message: msg,
                        snippet: None,
                    });
                }
            }
        }

        if raw_trimmed.is_empty() {
            let mut sql = String::from(
                "SELECT m.id, m.conversation_id, m.kind, m.role, m.content, m.refs_json, m.verdict_json, m.diff_blob, m.usage_json, m.meta_json, m.created_at, m.parent_run_id, m.delegated_by_message_id, m.delegation_depth
                 FROM messages m WHERE 1=1",
            );
            let mut sql_params: Vec<SqlValue> = Vec::new();
            append_sql_filters(&mut sql, &mut sql_params, filter, "m");
            sql_params.push(SqlValue::Integer(sql_limit as i64));
            sql.push_str(&format!(" ORDER BY m.id DESC LIMIT ?{}", sql_params.len()));

            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(params_from_iter(sql_params), row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for msg in rows {
                if message_matches_filter(&msg, filter) && !hits.iter().any(|h| h.message.id == msg.id) {
                    hits.push(SearchHit {
                        message: msg,
                        snippet: None,
                    });
                }
            }
        } else if let Some(ref fts) = fts_query {
            let mut sql = String::from(
                "SELECT m.id, m.conversation_id, m.kind, m.role, m.content, m.refs_json, m.verdict_json, m.diff_blob, m.usage_json, m.meta_json, m.created_at, m.parent_run_id, m.delegated_by_message_id, m.delegation_depth,
                        snippet(messages_fts, 0, '«', '»', '…', 24)
                 FROM messages_fts
                 JOIN messages m ON m.id = messages_fts.rowid
                 WHERE messages_fts MATCH ?1",
            );
            let mut sql_params: Vec<SqlValue> = vec![SqlValue::Text(fts.clone())];
            append_sql_filters(&mut sql, &mut sql_params, filter, "m");
            sql_params.push(SqlValue::Integer(sql_limit as i64));
            sql.push_str(&format!(
                " ORDER BY bm25(messages_fts), m.id DESC LIMIT ?{}",
                sql_params.len()
            ));

            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(params_from_iter(sql_params), |r| {
                    let msg = row_to_message(r)?;
                    let snip: Option<String> = r.get(14)?;
                    Ok((msg, snip))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for (msg, snip) in rows {
                if message_matches_filter(&msg, filter) && !hits.iter().any(|h| h.message.id == msg.id) {
                    let cleaned_snip = snip.filter(|s| !s.trim().is_empty());
                    hits.push(SearchHit {
                        message: msg,
                        snippet: cleaned_snip,
                    });
                }
            }
        }

        hits.truncate(effective_limit);
        Ok(hits)
    }

    pub fn ledger_counts(&self, conversation_id: Option<&str>) -> Result<LedgerCounts> {
        let conn = self.conn.lock().unwrap();
        let (sql, p): (&str, Vec<SqlValue>) = if let Some(cid) = conversation_id {
            (
                "SELECT
                    COUNT(*),
                    COALESCE(SUM(CASE WHEN kind = 'record' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN kind = 'citation' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN kind = 'knowledge' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN verdict_json IS NOT NULL THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN diff_blob IS NOT NULL THEN 1 ELSE 0 END), 0)
                 FROM messages WHERE conversation_id = ?1",
                vec![SqlValue::Text(cid.to_string())],
            )
        } else {
            (
                "SELECT
                    COUNT(*),
                    COALESCE(SUM(CASE WHEN kind = 'record' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN kind = 'citation' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN kind = 'knowledge' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN verdict_json IS NOT NULL THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN diff_blob IS NOT NULL THEN 1 ELSE 0 END), 0)
                 FROM messages",
                Vec::new(),
            )
        };
        let counts = conn.query_row(sql, params_from_iter(p), |r| {
            Ok(LedgerCounts {
                total: r.get::<_, i64>(0)? as usize,
                records: r.get::<_, i64>(1)? as usize,
                citations: r.get::<_, i64>(2)? as usize,
                knowledge: r.get::<_, i64>(3)? as usize,
                verdicts: r.get::<_, i64>(4)? as usize,
                diffs: r.get::<_, i64>(5)? as usize,
            })
        })?;
        Ok(counts)
    }

    pub fn insert_token_ledger(&self, entry: &TokenLedgerEntry) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        Self::insert_token_ledger_on(&conn, entry)
    }

    pub fn insert_token_ledger_for_incarnation(
        &self,
        entry: &TokenLedgerEntry,
        incarnation: &str,
    ) -> Result<Option<i64>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !Self::matches_incarnation(&tx, &entry.conversation_id, incarnation)? {
            return Ok(None);
        }
        let id = Self::insert_token_ledger_on(&tx, entry)?;
        tx.commit()?;
        Ok(Some(id))
    }

    fn insert_token_ledger_on(conn: &Connection, entry: &TokenLedgerEntry) -> Result<i64> {
        let stages_json = serde_json::to_string(&entry.stages)?;
        let created_at = if entry.created_at > 0 {
            entry.created_at
        } else {
            Utc::now().timestamp()
        };
        conn.execute(
            "INSERT INTO token_ledger (
                message_id, conversation_id, role, provider, model, runner_node, session_mode,
                input_tokens, output_tokens, cached_tokens, chars_before, chars_after,
                saved_tokens_estimate, history_turns_before, history_turns_after,
                cache_prefix_hash, cache_prefix_reused, stages_json,
                external_plugin_used, external_plugin_fallback,
                cost_equivalent_usd, saved_cost_equivalent_usd,
                parent_run_id, delegated_by_message_id, delegation_depth, chain_id,
                binding_id, tier, family, selection_reason,
                cold_resume_count, cold_resume_est_prefill_tokens, created_at, packs
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33, ?34)",
            params![
                entry.message_id,
                entry.conversation_id,
                entry.role,
                entry.provider,
                entry.model,
                entry.runner_node,
                entry.session_mode,
                entry.input_tokens as i64,
                entry.output_tokens as i64,
                entry.cached_tokens as i64,
                entry.chars_before as i64,
                entry.chars_after as i64,
                entry.saved_tokens_estimate as i64,
                entry.history_turns_before as i64,
                entry.history_turns_after as i64,
                entry.cache_prefix_hash,
                if entry.cache_prefix_reused { 1i64 } else { 0i64 },
                stages_json,
                if entry.external_plugin_used { 1i64 } else { 0i64 },
                if entry.external_plugin_fallback { 1i64 } else { 0i64 },
                entry.cost_equivalent_usd,
                entry.saved_cost_equivalent_usd,
                entry.parent_run_id,
                entry.delegated_by_message_id,
                entry.delegation_depth as i64,
                entry.chain_id,
                entry.binding_id,
                entry.tier,
                entry.family,
                entry.selection_reason,
                entry.cold_resume_count as i64,
                entry.cold_resume_est_prefill_tokens as i64,
                created_at,
                (!entry.packs.is_empty()).then(|| entry.packs.join(",")),
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn chain_usage_totals(&self, chain_id: &str) -> Result<(usize, u64)> {
        let conn = self.conn.lock().unwrap();
        let (runs, tokens): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(input_tokens + output_tokens), 0)
             FROM token_ledger
             WHERE chain_id = ?1",
            params![chain_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((runs.max(0) as usize, tokens.max(0) as u64))
    }

    /// Lists result messages carrying turn-end question prompts (`meta.questions`) that were
    /// posted after their conversation's latest human invocation, oldest first. Human
    /// invocations follow the same rule as [`Self::role_pair_delegations_since_human`]. Whether
    /// each prompt is still unanswered (`meta.qa_interactions`) is left to the caller.
    pub fn list_turn_end_question_messages_since_human(&self) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "WITH last_human AS (
                 SELECT conversation_id, MAX(id) AS id FROM messages
                 WHERE kind = 'invocation'
                   AND json_extract(meta_json, '$.delegated_by_role') IS NULL
                   AND content NOT LIKE '[args0 %'
                 GROUP BY conversation_id
             )
             SELECT m.id, m.conversation_id, m.kind, m.role, m.content, m.refs_json, m.verdict_json,
                    m.diff_blob, m.usage_json, m.meta_json, m.created_at, m.parent_run_id,
                    m.delegated_by_message_id, m.delegation_depth
             FROM messages m
             LEFT JOIN last_human h ON h.conversation_id = m.conversation_id
             WHERE m.kind = 'result'
               AND json_array_length(json_extract(m.meta_json, '$.questions')) > 0
               AND m.id > COALESCE(h.id, 0)
             ORDER BY m.id ASC",
        )?;
        let rows = stmt.query_map([], row_to_message)?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Counts delegated invocations between roles `a` and `b` (either direction) in a
    /// conversation since its latest human invocation. Human invocations are those without
    /// `delegated_by_role` that are not args0-generated follow-ups (`[args0 ...]` header).
    pub fn role_pair_delegations_since_human(
        &self,
        conversation_id: &str,
        a: &str,
        b: &str,
    ) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "WITH last_human AS (
                 SELECT COALESCE(MAX(id), 0) AS id FROM messages
                 WHERE conversation_id = ?1
                   AND kind = 'invocation'
                   AND json_extract(meta_json, '$.delegated_by_role') IS NULL
                   AND content NOT LIKE '[args0 %'
             )
             SELECT COUNT(*) FROM messages, last_human
             WHERE conversation_id = ?1
               AND kind = 'invocation'
               AND messages.id > last_human.id
               AND json_extract(meta_json, '$.delegated_by_role') IS NOT NULL
               AND (
                    (LOWER(json_extract(meta_json, '$.delegated_by_role')) = LOWER(?2)
                     AND LOWER(COALESCE(role, '')) = LOWER(?3))
                 OR (LOWER(json_extract(meta_json, '$.delegated_by_role')) = LOWER(?3)
                     AND LOWER(COALESCE(role, '')) = LOWER(?2))
               )",
            params![conversation_id, a, b],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    pub fn chain_light_cycles_for_role(&self, chain_id: &str, role: &str) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*)
             FROM token_ledger
             WHERE chain_id = ?1
               AND LOWER(role) = LOWER(?2)
               AND LOWER(COALESCE(tier, '')) = 'light'",
            params![chain_id, role],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    pub fn last_cache_prefix_hash(
        &self,
        conversation_id: &str,
        role: &str,
    ) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT cache_prefix_hash
             FROM token_ledger
             WHERE conversation_id = ?1
               AND LOWER(role) = LOWER(?2)
               AND cache_prefix_hash IS NOT NULL
             ORDER BY id DESC
             LIMIT 1",
        )?;
        match stmt.query_row(params![conversation_id, role], |r| r.get::<_, Option<String>>(0)) {
            Ok(h) => Ok(h),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn today_tokens_total(&self) -> Result<u64> {
        let conn = self.conn.lock().unwrap();
        today_tokens_total_locked(&conn)
    }

    pub fn query_entry_point_accuracy(&self) -> Result<EntryPointAccuracy> {
        let conn = self.conn.lock().unwrap();
        entry_point_accuracy(&conn, 0, None)
    }

    pub fn entry_point_promotion_report(
        &self,
        cutoff: Option<i64>,
        conversation_id: Option<&str>,
    ) -> Result<args0_core::eval_promotion::PromotionReport> {
        use args0_core::eval_promotion::{
            evaluate_promotion, CohortObservation, PromotionThresholds, ReviewSafetySummary,
        };
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "WITH src AS (
                SELECT id AS message_id, meta_json, created_at, conversation_id
                FROM messages WHERE kind = 'result'
                UNION ALL
                SELECT message_id, meta_json, created_at, conversation_id FROM deleted_result_telemetry
             ), obs AS (
                SELECT message_id, conversation_id, json_extract(meta_json, '$.entry_point_observation') AS o
                FROM src
                WHERE json_valid(meta_json)
                  AND json_type(meta_json, '$.entry_point_observation') = 'object'
                  AND (?1 IS NULL OR created_at >= ?1)
                  AND (?2 IS NULL OR conversation_id = ?2)
             ), cost AS (
                SELECT message_id,
                       CAST(SUM(input_tokens) AS REAL) AS input_tokens,
                       SUM(cost_equivalent_usd) AS cost_usd
                FROM token_ledger WHERE message_id IS NOT NULL GROUP BY message_id
             )
             SELECT obs.conversation_id,
                    COALESCE(json_extract(o, '$.experiment_id'), ''),
                    COALESCE(json_extract(o, '$.arm'), 'unknown'),
                    COALESCE(json_extract(o, '$.role_class'), 'unknown'),
                    json_extract(o, '$.cold'),
                    json_extract(o, '$.candidate_mode'),
                    json_extract(o, '$.outcome.navigation_calls'),
                    cost.input_tokens,
                    cost.cost_usd,
                    json_extract(o, '$.acquisition_ms'),
                    json_extract(o, '$.outcome.recall_at_5'),
                    json_extract(o, '$.outcome.verified_outcome'),
                    json_extract(o, '$.outcome.first_check_passed'),
                    json_extract(o, '$.outcome.rework_turns')
             FROM obs LEFT JOIN cost USING (message_id)",
        )?;
        let observations = stmt
            .query_map(params![cutoff, conversation_id], |row| {
                Ok(CohortObservation {
                    conversation_id: row.get(0)?,
                    experiment_id: row.get(1)?,
                    arm: row.get(2)?,
                    role_class: row.get(3)?,
                    cold: row.get::<_, Option<i64>>(4)?.map(|v| v != 0),
                    candidate_mode: row.get(5)?,
                    navigation_calls: row.get(6)?,
                    input_tokens: row.get(7)?,
                    cost_usd: row.get(8)?,
                    acquisition_ms: row.get(9)?,
                    recall_at_5: row.get(10)?,
                    verified_outcome: row.get::<_, Option<i64>>(11)?.map(|v| v != 0),
                    first_check_passed: row.get::<_, Option<i64>>(12)?.map(|v| v != 0),
                    rework_turns: row.get(13)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(evaluate_promotion(
            &observations,
            ReviewSafetySummary::default(),
            PromotionThresholds::default(),
        ))
    }

    pub fn record_review_disposition(
        &self,
        conversation_id: &str,
        message_id: Option<i64>,
        reviewer: &str,
        strategy: &str,
        confirmed: &[String],
        false_positives: u64,
    ) -> Result<ReviewDispositionRow> {
        let conn = self.conn.lock().unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let created_at = Utc::now().timestamp();
        let confirmed_json = serde_json::to_string(confirmed)?;
        conn.execute(
            "INSERT INTO review_dispositions
                (id, conversation_id, message_id, reviewer, strategy, confirmed_json, false_positives, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id,
                conversation_id,
                message_id,
                reviewer,
                strategy,
                confirmed_json,
                false_positives as i64,
                created_at
            ],
        )?;
        Ok(ReviewDispositionRow {
            id,
            conversation_id: conversation_id.to_string(),
            message_id,
            reviewer: reviewer.to_string(),
            strategy: strategy.to_string(),
            confirmed: confirmed.to_vec(),
            false_positives,
            created_at,
        })
    }

    pub fn list_review_dispositions(
        &self,
        conversation_id: Option<&str>,
    ) -> Result<Vec<ReviewDispositionRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, conversation_id, message_id, reviewer, strategy, confirmed_json, false_positives, created_at
             FROM review_dispositions
             WHERE (?1 IS NULL OR conversation_id = ?1)
             ORDER BY created_at DESC, id DESC",
        )?;
        let rows = stmt
            .query_map(params![conversation_id], |row| {
                let confirmed_json: String = row.get(5)?;
                let confirmed: Vec<String> =
                    serde_json::from_str(&confirmed_json).unwrap_or_default();
                let fp: i64 = row.get(6)?;
                Ok(ReviewDispositionRow {
                    id: row.get(0)?,
                    conversation_id: row.get(1)?,
                    message_id: row.get(2)?,
                    reviewer: row.get(3)?,
                    strategy: row.get(4)?,
                    confirmed,
                    false_positives: fp.max(0) as u64,
                    created_at: row.get(7)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Local, untracked per-project runtime setting (never written to `.args0/config.toml`).
    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn
            .query_row(
                "SELECT value FROM project_settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO project_settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn list_scratchpad_items(&self) -> Result<Vec<ScratchpadItem>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, text, done, created_at, updated_at
             FROM scratchpad_items
             ORDER BY done ASC, created_at DESC, rowid DESC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let done_int: i64 = row.get(2)?;
                Ok(ScratchpadItem {
                    id: row.get(0)?,
                    text: row.get(1)?,
                    done: done_int != 0,
                    created_at: row.get(3)?,
                    updated_at: row.get(4)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn create_scratchpad_item(&self, text: &str) -> Result<ScratchpadItem> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            bail!("scratchpad item text cannot be empty");
        }
        let conn = self.conn.lock().unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let now = Utc::now().timestamp();
        conn.execute(
            "INSERT INTO scratchpad_items (id, text, done, created_at, updated_at)
             VALUES (?1, ?2, 0, ?3, ?4)",
            params![id, trimmed, now, now],
        )?;
        Ok(ScratchpadItem {
            id,
            text: trimmed.to_string(),
            done: false,
            created_at: now,
            updated_at: now,
        })
    }

    pub fn update_scratchpad_item(
        &self,
        id: &str,
        text: Option<&str>,
        done: Option<bool>,
    ) -> Result<Option<ScratchpadItem>> {
        let next_text = match text {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    bail!("scratchpad item text cannot be empty");
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        let conn = self.conn.lock().unwrap();
        let existing: Option<ScratchpadItem> = conn
            .query_row(
                "SELECT id, text, done, created_at, updated_at
                 FROM scratchpad_items
                 WHERE id = ?1",
                params![id],
                |row| {
                    let done_int: i64 = row.get(2)?;
                    Ok(ScratchpadItem {
                        id: row.get(0)?,
                        text: row.get(1)?,
                        done: done_int != 0,
                        created_at: row.get(3)?,
                        updated_at: row.get(4)?,
                    })
                },
            )
            .optional()?;
        let Some(mut item) = existing else {
            return Ok(None);
        };
        if let Some(t) = next_text {
            item.text = t;
        }
        if let Some(d) = done {
            item.done = d;
        }
        item.updated_at = Utc::now().timestamp();
        conn.execute(
            "UPDATE scratchpad_items
             SET text = ?1, done = ?2, updated_at = ?3
             WHERE id = ?4",
            params![
                item.text,
                if item.done { 1_i64 } else { 0_i64 },
                item.updated_at,
                item.id
            ],
        )?;
        Ok(Some(item))
    }

    pub fn delete_scratchpad_item(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let deleted = conn.execute("DELETE FROM scratchpad_items WHERE id = ?1", params![id])?;
        Ok(deleted > 0)
    }

    pub fn clear_done_scratchpad_items(&self) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let deleted = conn.execute("DELETE FROM scratchpad_items WHERE done != 0", [])?;
        Ok(deleted)
    }

    pub fn query_token_metrics(
        &self,
        days: u32,
        conversation_id: Option<&str>,
        daily_budget: Option<u64>,
        warn_pct: u8,
    ) -> Result<TokenMetricsDashboard> {
        let conn = self.conn.lock().unwrap();
        let clean_conv = conversation_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let mut sql = String::from(
            "SELECT id, message_id, conversation_id, role, provider, model, runner_node,
                    session_mode, input_tokens, output_tokens, cached_tokens,
                    chars_before, chars_after, saved_tokens_estimate,
                    history_turns_before, history_turns_after, cache_prefix_hash,
                    cache_prefix_reused, stages_json, external_plugin_used,
                    external_plugin_fallback, cost_equivalent_usd,
                    saved_cost_equivalent_usd,
                    parent_run_id, delegated_by_message_id, delegation_depth, chain_id,
                    binding_id, tier, family, selection_reason,
                    created_at, cold_resume_count, cold_resume_est_prefill_tokens, packs
             FROM token_ledger
             WHERE 1=1",
        );
        let mut sql_params: Vec<SqlValue> = Vec::new();
        if days > 0 {
            let cutoff = Utc::now().timestamp() - (days as i64) * 86_400;
            sql_params.push(SqlValue::Integer(cutoff));
            sql.push_str(&format!(" AND created_at >= ?{}", sql_params.len()));
        }
        if let Some(ref cid) = clean_conv {
            sql_params.push(SqlValue::Text(cid.clone()));
            sql.push_str(&format!(" AND conversation_id = ?{}", sql_params.len()));
        }
        sql.push_str(" ORDER BY id DESC");

        let mut stmt = conn.prepare(&sql)?;
        let entries: Vec<TokenLedgerEntry> = stmt
            .query_map(params_from_iter(sql_params), row_to_token_ledger_entry)?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let mut totals = TokenMetricsTotals {
            daily_token_budget: daily_budget.filter(|&b| b > 0),
            ..Default::default()
        };
        let mut cache_reused_count: u64 = 0;
        let mut cache_tracked_count: u64 = 0;

        let mut role_map: HashMap<String, RoleTokenStats> = HashMap::new();
        let mut binding_map: HashMap<(String, String, Option<String>, String, Option<String>), BindingTokenStats> = HashMap::new();
        let mut day_map: BTreeMap<String, DailyTokenStats> = BTreeMap::new();
        let mut pack_map: BTreeMap<(String, String), PackTokenStats> = BTreeMap::new();
        let mut stage_map: HashMap<String, (StageTokenStats, u64)> = HashMap::new();

        for entry in &entries {
            totals.runs += 1;
            totals.input_tokens += entry.input_tokens;
            totals.output_tokens += entry.output_tokens;
            totals.cached_tokens += entry.cached_tokens;
            totals.saved_tokens_estimate += entry.saved_tokens_estimate;
            totals.chars_before += entry.chars_before as u64;
            totals.chars_after += entry.chars_after as u64;
            totals.cost_equivalent_usd += entry.cost_equivalent_usd;
            totals.saved_cost_equivalent_usd += entry.saved_cost_equivalent_usd;
            if entry.external_plugin_used {
                totals.external_plugin_runs += 1;
            }
            if entry.external_plugin_fallback {
                totals.external_plugin_fallbacks += 1;
            }
            if entry.cache_prefix_hash.is_some() {
                cache_tracked_count += 1;
                if entry.cache_prefix_reused {
                    cache_reused_count += 1;
                }
            }

            let role_entry = role_map
                .entry(entry.role.clone())
                .or_insert_with(|| RoleTokenStats {
                    role: entry.role.clone(),
                    provider: entry.provider.clone(),
                    ..Default::default()
                });
            role_entry.provider = entry.provider.clone();
            role_entry.runs += 1;
            role_entry.input_tokens += entry.input_tokens;
            role_entry.output_tokens += entry.output_tokens;
            role_entry.cached_tokens += entry.cached_tokens;
            role_entry.saved_tokens_estimate += entry.saved_tokens_estimate;
            role_entry.cost_equivalent_usd += entry.cost_equivalent_usd;
            role_entry.saved_cost_equivalent_usd += entry.saved_cost_equivalent_usd;

            let bid = entry
                .binding_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "default".to_string());
            let b_key = (
                entry.role.clone(),
                bid.clone(),
                entry.tier.clone(),
                entry.provider.clone(),
                entry.model.clone(),
            );
            let b_entry = binding_map.entry(b_key).or_insert_with(|| BindingTokenStats {
                role: entry.role.clone(),
                binding_id: bid,
                tier: entry.tier.clone(),
                provider: entry.provider.clone(),
                model: entry.model.clone(),
                ..Default::default()
            });
            b_entry.runs += 1;
            b_entry.input_tokens += entry.input_tokens;
            b_entry.output_tokens += entry.output_tokens;
            b_entry.cached_tokens += entry.cached_tokens;
            b_entry.saved_tokens_estimate += entry.saved_tokens_estimate;
            b_entry.cost_equivalent_usd += entry.cost_equivalent_usd;
            b_entry.saved_cost_equivalent_usd += entry.saved_cost_equivalent_usd;
            b_entry.cold_resume_count += entry.cold_resume_count;
            b_entry.cold_resume_est_prefill_tokens += entry.cold_resume_est_prefill_tokens;

            let pack_key = (entry.role.clone(), entry.packs.join(","));
            let p_entry = pack_map.entry(pack_key.clone()).or_insert_with(|| PackTokenStats {
                role: pack_key.0,
                packs: pack_key.1,
                ..Default::default()
            });
            p_entry.runs += 1;
            p_entry.input_tokens += entry.input_tokens;
            p_entry.output_tokens += entry.output_tokens;
            p_entry.cached_tokens += entry.cached_tokens;
            p_entry.cost_equivalent_usd += entry.cost_equivalent_usd;

            let date_key = Utc
                .timestamp_opt(entry.created_at, 0)
                .single()
                .map(|dt| dt.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| "1970-01-01".to_string());
            let day_entry = day_map
                .entry(date_key.clone())
                .or_insert_with(|| DailyTokenStats {
                    date: date_key,
                    ..Default::default()
                });
            day_entry.runs += 1;
            day_entry.input_tokens += entry.input_tokens;
            day_entry.output_tokens += entry.output_tokens;
            day_entry.cached_tokens += entry.cached_tokens;
            day_entry.saved_tokens_estimate += entry.saved_tokens_estimate;
            day_entry.cost_equivalent_usd += entry.cost_equivalent_usd;
            day_entry.saved_cost_equivalent_usd += entry.saved_cost_equivalent_usd;

            for st in &entry.stages {
                let agg = stage_map.entry(st.name.clone()).or_insert_with(|| {
                    (
                        StageTokenStats {
                            name: st.name.clone(),
                            external: st.external,
                            ..Default::default()
                        },
                        0,
                    )
                });
                agg.0.runs += 1;
                agg.0.chars_saved += st.chars_saved as u64;
                let tok_before = ((st.chars_before + 3) / 4) as u64;
                let tok_after = ((st.chars_after + 3) / 4) as u64;
                agg.0.tokens_saved += tok_before.saturating_sub(tok_after);
                if st.error.is_some() {
                    agg.0.error_count += 1;
                }
                agg.1 += st.duration_ms;
            }
        }

        if totals.chars_before > 0 {
            totals.compaction_ratio_pct = (totals.chars_before.saturating_sub(totals.chars_after)
                as f64
                / totals.chars_before as f64)
                * 100.0;
        }
        if totals.input_tokens > 0 {
            totals.cache_hit_rate_pct =
                ((totals.cached_tokens as f64 / totals.input_tokens as f64) * 100.0).min(100.0);
        }
        if cache_tracked_count > 0 {
            totals.cache_prefix_stability_pct =
                (cache_reused_count as f64 / cache_tracked_count as f64) * 100.0;
        }

        totals.today_tokens = today_tokens_total_locked(&conn)?;
        if let Some(budget) = totals.daily_token_budget {
            let pct = (totals.today_tokens as f64 / budget as f64) * 100.0;
            totals.budget_used_pct = Some(pct);
            totals.budget_status = if pct >= 100.0 {
                "exceeded".to_string()
            } else if pct >= warn_pct as f64 {
                "warning".to_string()
            } else {
                "ok".to_string()
            };
        } else {
            totals.budget_used_pct = None;
            totals.budget_status = "unconfigured".to_string();
        }

        let mut by_role: Vec<RoleTokenStats> = role_map.into_values().collect();
        by_role.sort_by(|a, b| {
            let tot_b = b.input_tokens + b.output_tokens;
            let tot_a = a.input_tokens + a.output_tokens;
            tot_b.cmp(&tot_a).then_with(|| a.role.cmp(&b.role))
        });

        let mut by_binding: Vec<BindingTokenStats> = binding_map.into_values().collect();
        by_binding.sort_by(|a, b| {
            let tot_b = b.input_tokens + b.output_tokens;
            let tot_a = a.input_tokens + a.output_tokens;
            tot_b
                .cmp(&tot_a)
                .then_with(|| a.role.cmp(&b.role))
                .then_with(|| a.binding_id.cmp(&b.binding_id))
        });

        let by_day: Vec<DailyTokenStats> = day_map.into_values().collect();

        let mut by_stage: Vec<StageTokenStats> = stage_map
            .into_values()
            .map(|(mut st, total_ms)| {
                if st.runs > 0 {
                    st.avg_duration_ms = total_ms as f64 / st.runs as f64;
                }
                st
            })
            .collect();
        by_stage.sort_by(|a, b| {
            b.chars_saved
                .cmp(&a.chars_saved)
                .then_with(|| a.name.cmp(&b.name))
        });

        let recent_runs = entries.into_iter().take(50).collect();

        let mut hygiene = SessionHygieneSummary::default();
        let mut msg_sql = String::from(
            "SELECT meta_json FROM (
                SELECT meta_json, created_at, conversation_id FROM messages WHERE kind = 'result'
                UNION ALL
                SELECT meta_json, created_at, conversation_id FROM deleted_result_telemetry
             ) WHERE meta_json IS NOT NULL",
        );
        let mut msg_params: Vec<SqlValue> = Vec::new();
        if days > 0 {
            let cutoff = Utc::now().timestamp() - (days as i64) * 86_400;
            msg_params.push(SqlValue::Integer(cutoff));
            msg_sql.push_str(&format!(" AND created_at >= ?{}", msg_params.len()));
        }
        if let Some(ref cid) = clean_conv {
            msg_params.push(SqlValue::Text(cid.clone()));
            msg_sql.push_str(&format!(" AND conversation_id = ?{}", msg_params.len()));
        }
        let mut msg_stmt = conn.prepare(&msg_sql)?;
        let meta_rows = msg_stmt.query_map(params_from_iter(msg_params), |r| r.get::<_, String>(0))?;
        for raw in meta_rows.flatten() {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                match val.get("session_rotation_reason").and_then(|v| v.as_str()) {
                    Some("cold-cache-ttl") => hygiene.cold_cache_rotations += 1,
                    Some("context-ceiling") => hygiene.context_ceiling_rotations += 1,
                    _ => {}
                }
                if let Some(avoided) = val
                    .get("estimated_uncached_prefill_avoided")
                    .and_then(|v| v.as_u64())
                {
                    hygiene.estimated_uncached_prefill_avoided = hygiene
                        .estimated_uncached_prefill_avoided
                        .saturating_add(avoided);
                }
                if val
                    .get("circuit_breaker_reason")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty())
                {
                    hygiene.circuit_breaker_hits += 1;
                }
                if matches!(
                    val.get("thinking_scale_reason").and_then(|v| v.as_str()),
                    Some("check-retry" | "warm-short-followup" | "mechanical-prompt")
                ) {
                    hygiene.thinking_step_downs += 1;
                }
            }
        }

        let accuracy = entry_point_accuracy(&conn, days, clean_conv.as_deref())?;
        Ok(TokenMetricsDashboard {
            days,
            conversation_id: clean_conv,
            totals,
            by_role,
            by_binding,
            by_pack: pack_map.into_values().collect(),
            by_day,
            by_stage,
            recent_runs,
            hygiene,
            entry_point_hints_shown: accuracy.turns_with_hints,
            entry_point_hit_rate: accuracy.live_hit_at_5_pct.unwrap_or_default() / 100.0,
            avg_pre_edit_tool_calls: accuracy.avg_pre_edit_calls_with_hints.unwrap_or_default(),
        })
    }

    /// Hot, WAL-safe snapshot backup using SQLite `VACUUM INTO` + zstd compression.
    pub fn backup_compressed(&self, target_dir: &Path) -> Result<PathBuf> {
        std::fs::create_dir_all(target_dir)?;
        let ts = Utc::now().format("%Y%m%d-%H%M%S-%3f");
        let mut idx = 0usize;
        let (stem, final_zst) = loop {
            let candidate_stem = if idx == 0 {
                format!("args0-state-{ts}")
            } else {
                format!("args0-state-{ts}-{idx}")
            };
            let candidate_zst = target_dir.join(format!("{candidate_stem}.sqlite.zst"));
            if !candidate_zst.exists() {
                break (candidate_stem, candidate_zst);
            }
            idx += 1;
        };

        let tmp_sqlite = target_dir.join(format!("{stem}.{}.sqlite.tmp", std::process::id()));
        let tmp_zst = target_dir.join(format!("{stem}.{}.sqlite.zst.tmp", std::process::id()));
        let _ = std::fs::remove_file(&tmp_sqlite);
        let _ = std::fs::remove_file(&tmp_zst);

        let vacuum_res = {
            let conn = self.conn.lock().unwrap();
            let escaped = tmp_sqlite.to_string_lossy().replace('\'', "''");
            conn.execute_batch(&format!("VACUUM INTO '{escaped}';"))
        };
        if let Err(err) = vacuum_res {
            let _ = std::fs::remove_file(&tmp_sqlite);
            return Err(err.into());
        }

        let compress_res = (|| -> Result<()> {
            let raw = std::fs::read(&tmp_sqlite)?;
            let compressed = zstd::encode_all(raw.as_slice(), 3)?;
            std::fs::write(&tmp_zst, compressed)?;
            std::fs::rename(&tmp_zst, &final_zst)?;
            Ok(())
        })();
        let _ = std::fs::remove_file(&tmp_sqlite);
        if let Err(err) = compress_res {
            let _ = std::fs::remove_file(&tmp_zst);
            return Err(err);
        }

        Ok(final_zst)
    }
}

fn today_tokens_total_locked(conn: &Connection) -> Result<u64> {
    let start_of_day = Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .map(|dt| dt.and_utc().timestamp())
        .unwrap_or(0);
    let total: i64 = conn.query_row(
        "SELECT COALESCE(SUM(input_tokens + output_tokens), 0)
         FROM token_ledger
         WHERE created_at >= ?1",
        params![start_of_day],
        |r| r.get(0),
    )?;
    Ok(total.max(0) as u64)
}

fn row_to_token_ledger_entry(r: &rusqlite::Row<'_>) -> rusqlite::Result<TokenLedgerEntry> {
    let stages_raw: String = r.get(18)?;
    let stages: Vec<StageMetric> = serde_json::from_str(&stages_raw).unwrap_or_default();
    Ok(TokenLedgerEntry {
        id: r.get(0)?,
        message_id: r.get(1)?,
        conversation_id: r.get(2)?,
        role: r.get(3)?,
        provider: r.get(4)?,
        model: r.get(5)?,
        runner_node: r.get(6)?,
        session_mode: r.get(7)?,
        input_tokens: r.get::<_, i64>(8)?.max(0) as u64,
        output_tokens: r.get::<_, i64>(9)?.max(0) as u64,
        cached_tokens: r.get::<_, i64>(10)?.max(0) as u64,
        chars_before: r.get::<_, i64>(11)?.max(0) as usize,
        chars_after: r.get::<_, i64>(12)?.max(0) as usize,
        saved_tokens_estimate: r.get::<_, i64>(13)?.max(0) as u64,
        history_turns_before: r.get::<_, i64>(14)?.max(0) as usize,
        history_turns_after: r.get::<_, i64>(15)?.max(0) as usize,
        cache_prefix_hash: r.get(16)?,
        cache_prefix_reused: r.get::<_, i64>(17)? != 0,
        stages,
        external_plugin_used: r.get::<_, i64>(19)? != 0,
        external_plugin_fallback: r.get::<_, i64>(20)? != 0,
        cost_equivalent_usd: r.get(21)?,
        saved_cost_equivalent_usd: r.get(22)?,
        parent_run_id: r.get(23)?,
        delegated_by_message_id: r.get(24)?,
        delegation_depth: r.get::<_, i64>(25)?.max(0) as usize,
        chain_id: r.get(26)?,
        binding_id: r.get(27)?,
        tier: r.get(28)?,
        family: r.get(29)?,
        selection_reason: r.get(30)?,
        created_at: r.get(31)?,
        cold_resume_count: r.get::<_, i64>(32)?.max(0) as u64,
        cold_resume_est_prefill_tokens: r.get::<_, i64>(33)?.max(0) as u64,
        packs: r
            .get::<_, Option<String>>(34)?
            .map(|s| s.split(',').filter(|p| !p.is_empty()).map(str::to_string).collect())
            .unwrap_or_default(),
    })
}

fn row_to_message(r: &rusqlite::Row<'_>) -> rusqlite::Result<Message> {
    let kind_str: String = r.get(2)?;
    let kind: MessageKind =
        serde_json::from_value(serde_json::Value::String(kind_str)).unwrap_or(MessageKind::Note);
    let refs_json: String = r.get(5)?;
    let verdict_json: Option<String> = r.get(6)?;
    let usage_json: Option<String> = r.get(8)?;
    let meta_json: String = r.get(9)?;

    Ok(Message {
        id: r.get(0)?,
        conversation_id: r.get(1)?,
        kind,
        role: r.get(3)?,
        content: r.get(4)?,
        refs: serde_json::from_str(&refs_json).unwrap_or_default(),
        verdict: verdict_json.and_then(|s| serde_json::from_str(&s).ok()),
        diff_blob: r.get(7)?,
        usage: usage_json.and_then(|s| serde_json::from_str(&s).ok()),
        meta: serde_json::from_str(&meta_json).unwrap_or_default(),
        created_at: r.get(10)?,
        parent_run_id: r.get(11)?,
        delegated_by_message_id: r.get(12)?,
        delegation_depth: r.get::<_, i64>(13)?.max(0) as usize,
    })
}

fn entry_point_accuracy(
    conn: &Connection,
    days: u32,
    conversation_id: Option<&str>,
) -> Result<EntryPointAccuracy> {
    let cutoff = (days > 0).then(|| Utc::now().timestamp() - i64::from(days) * 86_400);
    // Keep old or malformed result metadata from affecting the rollups.
    let accuracy = conn.query_row(
        "WITH samples AS (
            SELECT CASE WHEN json_valid(meta_json)
                        THEN json_extract(meta_json, '$.entry_points') END AS sample
            FROM (
                SELECT meta_json, created_at, conversation_id FROM messages WHERE kind = 'result'
                UNION ALL
                SELECT meta_json, created_at, conversation_id FROM deleted_result_telemetry
            )
            WHERE (?1 IS NULL OR created_at >= ?1)
              AND (?2 IS NULL OR conversation_id = ?2)
         ), numeric AS (
            SELECT json_extract(sample, '$.mode') AS mode,
                   json_extract(sample, '$.hit_at_5') AS hit,
                   COALESCE(json_extract(sample, '$.precision_at_5'),
                            json_extract(sample, '$.precision_at_k')) AS precision,
                   json_extract(sample, '$.pre_edit_tool_calls') AS pre_edit
            FROM samples WHERE json_valid(sample)
         )
         SELECT COUNT(*) FILTER (WHERE mode IN ('turn0_index', 'thread_working_set', 'reviewer_diff')),
                COUNT(*) FILTER (WHERE mode = 'abstained'),
                AVG(100.0 * hit) FILTER (WHERE mode IN ('turn0_index', 'thread_working_set', 'reviewer_diff')),
                AVG(precision) FILTER (WHERE mode IN ('turn0_index', 'thread_working_set', 'reviewer_diff')),
                AVG(pre_edit) FILTER (WHERE mode IN ('turn0_index', 'thread_working_set', 'reviewer_diff'))
         FROM numeric",
        params![cutoff, conversation_id],
        |row| {
            Ok(EntryPointAccuracy {
                turns_with_hints: row.get(0)?,
                abstained_turns: row.get(1)?,
                live_hit_at_5_pct: row.get(2)?,
                mean_precision_at_5: row.get(3)?,
                avg_pre_edit_calls_with_hints: row.get(4)?,
                legacy_unobserved_turns: 0,
                cohorts: Vec::new(),
            })
        },
    )?;
    let mut accuracy = accuracy;
    accuracy.legacy_unobserved_turns = conn.query_row(
        "SELECT COUNT(*) FROM (
            SELECT meta_json, created_at, conversation_id FROM messages WHERE kind = 'result'
            UNION ALL
            SELECT meta_json, created_at, conversation_id FROM deleted_result_telemetry
         )
         WHERE json_valid(meta_json)
           AND json_type(meta_json, '$.entry_points') = 'object'
           AND json_type(meta_json, '$.entry_point_observation') IS NOT 'object'
           AND (?1 IS NULL OR created_at >= ?1)
           AND (?2 IS NULL OR conversation_id = ?2)",
        params![cutoff, conversation_id],
        |row| row.get(0),
    )?;
    accuracy.cohorts = entry_point_cohorts(conn, cutoff, conversation_id)?;
    Ok(accuracy)
}

fn entry_point_cohorts(
    conn: &Connection,
    cutoff: Option<i64>,
    conversation_id: Option<&str>,
) -> Result<Vec<EntryPointCohortRow>> {
    let mut stmt = conn.prepare(
        "WITH src AS (
            SELECT id AS message_id, meta_json, created_at, conversation_id
            FROM messages WHERE kind = 'result'
            UNION ALL
            SELECT message_id, meta_json, created_at, conversation_id FROM deleted_result_telemetry
         ), obs AS (
            SELECT message_id, conversation_id, json_extract(meta_json, '$.entry_point_observation') AS o
            FROM src
            WHERE json_valid(meta_json)
              AND json_type(meta_json, '$.entry_point_observation') = 'object'
              AND (?1 IS NULL OR created_at >= ?1)
              AND (?2 IS NULL OR conversation_id = ?2)
         ), cost AS (
            SELECT message_id, SUM(input_tokens) AS input_tokens,
                   SUM(cost_equivalent_usd) AS cost_usd
            FROM token_ledger WHERE message_id IS NOT NULL GROUP BY message_id
         ), flat AS (
            SELECT conversation_id,
                   COALESCE(json_extract(o, '$.experiment_id'), '') AS experiment_id,
                   COALESCE(json_extract(o, '$.arm'), 'unknown') AS arm,
                   COALESCE(json_extract(o, '$.exposure'), 'unknown') AS exposure,
                   COALESCE(json_extract(o, '$.role_class'), 'unknown') AS role_class,
                   json_extract(o, '$.cold') AS cold,
                   json_extract(o, '$.candidate_mode') AS candidate_mode,
                   json_extract(o, '$.outcome.target_basis') AS basis,
                   json_extract(o, '$.outcome.eligible_target_count') AS targets,
                   json_extract(o, '$.outcome.recall_at_5') AS recall,
                   json_extract(o, '$.outcome.precision_at_5') AS precision,
                   json_extract(o, '$.outcome.navigation_calls') AS nav,
                   json_extract(o, '$.outcome.context_lookup_calls') AS lookups,
                   json_extract(o, '$.outcome.total_calls') AS total,
                   json_extract(o, '$.outcome.calls_before_edit') AS before_edit,
                   json_extract(o, '$.acquisition_ms') AS acquisition_ms,
                   cost.input_tokens, cost.cost_usd
            FROM obs LEFT JOIN cost USING (message_id)
         )
         SELECT experiment_id, arm, exposure, role_class, cold, candidate_mode,
                COUNT(*),
                COUNT(targets),
                COUNT(*) FILTER (WHERE basis IS NULL OR basis = 'unknown'),
                COUNT(recall),
                AVG(recall), AVG(precision),
                AVG(nav), AVG(total),
                COUNT(before_edit), AVG(before_edit),
                AVG(acquisition_ms),
                COUNT(input_tokens), AVG(input_tokens), AVG(cost_usd), AVG(lookups),
                COUNT(DISTINCT conversation_id)
         FROM flat
         GROUP BY experiment_id, arm, exposure, role_class, cold, candidate_mode
         ORDER BY experiment_id, arm, exposure, role_class, cold, candidate_mode",
    )?;
    let mut rows = stmt
        .query_map(params![cutoff, conversation_id], |row| {
            Ok(EntryPointCohortRow {
                experiment_id: row.get(0)?,
                arm: row.get(1)?,
                exposure: row.get(2)?,
                role_class: row.get(3)?,
                cold: row.get::<_, Option<i64>>(4)?.map(|v| v != 0),
                candidate_mode: row.get(5)?,
                turns: row.get(6)?,
                target_known_turns: row.get(7)?,
                target_unknown_turns: row.get(8)?,
                scored_turns: row.get(9)?,
                mean_recall_at_5: row.get(10)?,
                mean_precision_at_5: row.get(11)?,
                avg_navigation_calls: row.get(12)?,
                avg_context_lookup_calls: row.get(20)?,
                avg_total_calls: row.get(13)?,
                edit_turns: row.get(14)?,
                avg_calls_before_edit: row.get(15)?,
                avg_acquisition_ms: row.get(16)?,
                cost_known_turns: row.get(17)?,
                avg_input_tokens: row.get(18)?,
                avg_cost_usd: row.get(19)?,
                conversations: row.get(21)?,
                p50_acquisition_ms: None,
                p95_acquisition_ms: None,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    type CohortKey = (String, String, String, String, Option<bool>, Option<String>);
    let mut acq_stmt = conn.prepare(
        "WITH src AS (
            SELECT meta_json, created_at, conversation_id
            FROM messages WHERE kind = 'result'
            UNION ALL
            SELECT meta_json, created_at, conversation_id FROM deleted_result_telemetry
         ), obs AS (
            SELECT json_extract(meta_json, '$.entry_point_observation') AS o
            FROM src
            WHERE json_valid(meta_json)
              AND json_type(meta_json, '$.entry_point_observation') = 'object'
              AND (?1 IS NULL OR created_at >= ?1)
              AND (?2 IS NULL OR conversation_id = ?2)
         )
         SELECT COALESCE(json_extract(o, '$.experiment_id'), ''),
                COALESCE(json_extract(o, '$.arm'), 'unknown'),
                COALESCE(json_extract(o, '$.exposure'), 'unknown'),
                COALESCE(json_extract(o, '$.role_class'), 'unknown'),
                json_extract(o, '$.cold'),
                json_extract(o, '$.candidate_mode'),
                json_extract(o, '$.acquisition_ms')
         FROM obs
         WHERE json_extract(o, '$.acquisition_ms') IS NOT NULL",
    )?;
    let mut acq_by_cohort: HashMap<CohortKey, Vec<f64>> = HashMap::new();
    let acq_rows = acq_stmt.query_map(params![cutoff, conversation_id], |row| {
        Ok((
            (
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<i64>>(4)?.map(|v| v != 0),
                row.get::<_, Option<String>>(5)?,
            ),
            row.get::<_, Option<f64>>(6)?,
        ))
    })?;
    for acq_row in acq_rows {
        let (key, val) = acq_row?;
        if let Some(ms) = val.filter(|v| v.is_finite()) {
            acq_by_cohort.entry(key).or_default().push(ms);
        }
    }
    for row in &mut rows {
        let key = (
            row.experiment_id.clone(),
            row.arm.clone(),
            row.exposure.clone(),
            row.role_class.clone(),
            row.cold,
            row.candidate_mode.clone(),
        );
        if let Some(vals) = acq_by_cohort.get(&key) {
            row.p50_acquisition_ms = args0_core::eval_promotion::percentile(vals, 50.0);
            row.p95_acquisition_ms = args0_core::eval_promotion::percentile(vals, 95.0);
        }
    }
    Ok(rows)
}

fn row_to_conversation(r: &rusqlite::Row<'_>) -> rusqlite::Result<Conversation> {
    Ok(Conversation {
        id: r.get(0)?,
        title: r.get(1)?,
        group_name: r.get(2)?,
        created_at: r.get(3)?,
        incarnation: r.get(4)?,
        last_activity_at: r.get(5)?,
    })
}

const CHECK_RUN_COLUMNS: &str = "id, worktree, name, cmd, required, tree_sha, status, exit_code, created_at, started_at, finished_at, duration_ms, output, output_truncated, triggered_by, error, spec_fingerprint, source_run_id";

fn row_to_check_run(r: &rusqlite::Row<'_>) -> rusqlite::Result<CheckRun> {
    let status_raw: String = r.get(6)?;
    Ok(CheckRun {
        id: r.get(0)?,
        worktree: r.get(1)?,
        name: r.get(2)?,
        cmd: r.get(3)?,
        required: r.get::<_, i64>(4)? != 0,
        tree_sha: r.get(5)?,
        status: CheckStatus::parse(&status_raw).unwrap_or(CheckStatus::Error),
        exit_code: r.get::<_, Option<i64>>(7)?.map(|c| c as i32),
        created_at: r.get(8)?,
        started_at: r.get(9)?,
        finished_at: r.get(10)?,
        duration_ms: r.get::<_, Option<i64>>(11)?.map(|d| d.max(0) as u64),
        output: r.get(12)?,
        output_truncated: r.get::<_, i64>(13)? != 0,
        triggered_by: r.get(14)?,
        error: r.get(15)?,
        spec_fingerprint: r.get(16)?,
        source_run_id: r.get(17)?,
    })
}

impl Store {
    fn ensure_check_run_columns(conn: &Connection) -> Result<()> {
        let mut cols = Vec::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(check_runs)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for col in rows {
                cols.push(col?);
            }
        }
        if !cols.iter().any(|c| c == "spec_fingerprint") {
            conn.execute("ALTER TABLE check_runs ADD COLUMN spec_fingerprint TEXT", [])?;
        }
        if !cols.iter().any(|c| c == "source_run_id") {
            conn.execute("ALTER TABLE check_runs ADD COLUMN source_run_id TEXT", [])?;
        }
        Ok(())
    }

    /// Marks check runs left `queued`/`running` by a previous hub process as interrupted errors.
    ///
    /// Must only be called by the process that owns check execution (hub `serve` startup):
    /// secondary opens (backup/optimizer CLI commands, tests) would otherwise clobber checks
    /// that a live hub is still running.
    pub fn fail_interrupted_check_runs(&self) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "UPDATE check_runs
             SET status = 'error',
                 error = COALESCE(error, 'interrupted: args0 server restarted while the check was active'),
                 finished_at = COALESCE(finished_at, started_at, created_at)
             WHERE status IN ('queued', 'running')",
            [],
        )?)
    }

    /// Inserts or fully replaces a check run row.
    pub fn upsert_check_run(&self, run: &CheckRun) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO check_runs (id, worktree, name, cmd, required, tree_sha, status, exit_code, created_at, started_at, finished_at, duration_ms, output, output_truncated, triggered_by, error, spec_fingerprint, source_run_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
             ON CONFLICT(id) DO UPDATE SET
                worktree = excluded.worktree,
                name = excluded.name,
                cmd = excluded.cmd,
                required = excluded.required,
                tree_sha = excluded.tree_sha,
                status = excluded.status,
                exit_code = excluded.exit_code,
                created_at = excluded.created_at,
                started_at = excluded.started_at,
                finished_at = excluded.finished_at,
                duration_ms = excluded.duration_ms,
                output = excluded.output,
                output_truncated = excluded.output_truncated,
                triggered_by = excluded.triggered_by,
                error = excluded.error,
                spec_fingerprint = excluded.spec_fingerprint,
                source_run_id = excluded.source_run_id",
            params![
                run.id,
                run.worktree,
                run.name,
                run.cmd,
                run.required as i64,
                run.tree_sha,
                run.status.as_str(),
                run.exit_code.map(i64::from),
                run.created_at,
                run.started_at,
                run.finished_at,
                run.duration_ms.map(|d| d.min(i64::MAX as u64) as i64),
                run.output,
                run.output_truncated as i64,
                run.triggered_by,
                run.error,
                run.spec_fingerprint,
                run.source_run_id,
            ],
        )?;
        Ok(())
    }

    pub fn get_check_run(&self, id: &str) -> Result<Option<CheckRun>> {
        let conn = self.conn.lock().unwrap();
        let sql = format!("SELECT {CHECK_RUN_COLUMNS} FROM check_runs WHERE id = ?1");
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query_map(params![id], row_to_check_run)?;
        Ok(rows.next().transpose()?)
    }

    /// Latest run per check name for a worktree (output omitted for compact listing).
    pub fn latest_check_runs(&self, worktree: &str) -> Result<Vec<CheckRun>> {
        let conn = self.conn.lock().unwrap();
        let sql = format!(
            "SELECT {CHECK_RUN_COLUMNS} FROM (
                SELECT *, ROW_NUMBER() OVER (PARTITION BY name ORDER BY created_at DESC, rowid DESC) AS rn
                FROM check_runs WHERE worktree = ?1
             ) WHERE rn = 1 ORDER BY name"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![worktree], row_to_check_run)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().map(|r| r.without_output()).collect())
    }

    /// Recent runs for a worktree (optionally a single check), newest first, output omitted.
    pub fn list_check_runs(
        &self,
        worktree: &str,
        name: Option<&str>,
        limit: usize,
    ) -> Result<Vec<CheckRun>> {
        let conn = self.conn.lock().unwrap();
        let limit = if limit == 0 { 50 } else { limit.min(500) } as i64;
        let sql = format!(
            "SELECT {CHECK_RUN_COLUMNS} FROM check_runs
             WHERE worktree = ?1 AND (?2 IS NULL OR name = ?2)
             ORDER BY created_at DESC, rowid DESC LIMIT ?3"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![worktree, name, limit], row_to_check_run)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().map(|r| r.without_output()).collect())
    }

    /// Deletes all recorded check runs for a removed worktree.
    pub fn delete_check_runs_for_worktree(&self, worktree: &str) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("DELETE FROM check_runs WHERE worktree = ?1", params![worktree])?)
    }

    /// Records where an ad-hoc job's result must be reported, so a hub restart that kills
    /// the job can still tell the originating role it was lost.
    pub fn insert_job_followup(&self, row: &JobFollowupRow) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO job_followups
             (run_id, conversation_id, conversation_incarnation, role, binding_id, scratch_slug, scratch_generation, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                row.run_id,
                row.conversation_id,
                row.conversation_incarnation,
                row.role,
                row.binding_id,
                row.scratch_slug,
                row.scratch_generation,
                row.created_at,
            ],
        )?;
        Ok(())
    }

    /// Removes follow-up targets once their watcher has delivered (or suppressed) the result.
    pub fn delete_job_followups(&self, run_ids: &[String]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        for id in run_ids {
            conn.execute("DELETE FROM job_followups WHERE run_id = ?1", params![id])?;
        }
        Ok(())
    }

    /// Removes and returns every recorded follow-up target. Called once at hub startup
    /// (after `fail_interrupted_check_runs`): any row still present belongs to a job whose
    /// watcher died with the previous process.
    pub fn take_job_followups(&self) -> Result<Vec<JobFollowupRow>> {
        let conn = self.conn.lock().unwrap();
        let rows = {
            let mut stmt = conn.prepare(
                "SELECT run_id, conversation_id, conversation_incarnation, role, binding_id,
                        scratch_slug, scratch_generation, created_at
                 FROM job_followups ORDER BY created_at",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(JobFollowupRow {
                        run_id: r.get(0)?,
                        conversation_id: r.get(1)?,
                        conversation_incarnation: r.get(2)?,
                        role: r.get(3)?,
                        binding_id: r.get(4)?,
                        scratch_slug: r.get(5)?,
                        scratch_generation: r.get(6)?,
                        created_at: r.get(7)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        conn.execute("DELETE FROM job_followups", [])?;
        Ok(rows)
    }
}

/// Persisted delivery target of an ad-hoc job's result follow-up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobFollowupRow {
    pub run_id: String,
    pub conversation_id: String,
    pub conversation_incarnation: String,
    pub role: String,
    pub binding_id: Option<String>,
    pub scratch_slug: Option<String>,
    pub scratch_generation: Option<u64>,
    pub created_at: i64,
}


/// Converts arbitrary user input into a crash-proof FTS5 MATCH query.
pub fn build_safe_fts_query(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut terms = Vec::new();
    for part in trimmed.split_whitespace() {
        let candidate = if let Some(rest) = part.strip_prefix('#') {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                rest
            } else {
                part
            }
        } else {
            part
        };
        let cleaned = candidate.replace('"', "");
        if !cleaned.chars().any(|c| c.is_alphanumeric()) {
            continue;
        }
        terms.push(format!("\"{cleaned}\"*"));
    }
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    }
}

fn append_sql_filters(
    sql: &mut String,
    params: &mut Vec<SqlValue>,
    filter: &SearchFilter,
    alias: &str,
) {
    if let Some(ref cid) = filter.conversation_id {
        let trimmed = cid.trim();
        if !trimmed.is_empty() {
            params.push(SqlValue::Text(trimmed.to_string()));
            sql.push_str(&format!(" AND {alias}.conversation_id = ?{}", params.len()));
        }
    }
    if !filter.kinds.is_empty() {
        let mut placeholders = Vec::new();
        for kind in &filter.kinds {
            let clean = kind.trim().to_ascii_lowercase();
            if !clean.is_empty() {
                params.push(SqlValue::Text(clean));
                placeholders.push(format!("?{}", params.len()));
            }
        }
        if !placeholders.is_empty() {
            sql.push_str(&format!(
                " AND {alias}.kind IN ({})",
                placeholders.join(", ")
            ));
        }
    }
    if let Some(ref role) = filter.role {
        let trimmed = role.trim();
        if !trimmed.is_empty() {
            params.push(SqlValue::Text(trimmed.to_ascii_lowercase()));
            sql.push_str(&format!(
                " AND LOWER(COALESCE({alias}.role, '')) = ?{}",
                params.len()
            ));
        }
    }
    if filter.verdict.as_deref().is_some_and(|v| !v.trim().is_empty()) {
        sql.push_str(&format!(" AND {alias}.verdict_json IS NOT NULL"));
    }
    if let Some(has_diff) = filter.has_diff {
        if has_diff {
            sql.push_str(&format!(" AND {alias}.diff_blob IS NOT NULL"));
        } else {
            sql.push_str(&format!(" AND {alias}.diff_blob IS NULL"));
        }
    }
}

fn message_matches_filter(msg: &Message, filter: &SearchFilter) -> bool {
    if let Some(ref cid) = filter.conversation_id {
        if !cid.trim().is_empty() && msg.conversation_id != cid.trim() {
            return false;
        }
    }
    if !filter.kinds.is_empty() {
        let msg_kind = serde_json::to_value(&msg.kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_ascii_lowercase))
            .unwrap_or_default();
        if !filter
            .kinds
            .iter()
            .any(|k| k.trim().eq_ignore_ascii_case(&msg_kind))
        {
            return false;
        }
    }
    if let Some(ref role) = filter.role {
        let want = role.trim();
        if !want.is_empty()
            && !msg
                .role
                .as_deref()
                .is_some_and(|r| r.eq_ignore_ascii_case(want))
        {
            return false;
        }
    }
    if let Some(has_diff) = filter.has_diff {
        if has_diff != msg.diff_blob.is_some() {
            return false;
        }
    }
    if let Some(ref verdict_filter) = filter.verdict {
        let want = verdict_filter.trim().to_ascii_lowercase();
        if !want.is_empty() {
            let Some(ref v) = msg.verdict else {
                return false;
            };
            if want != "any" {
                let actual = serde_json::to_value(&v.verdict)
                    .ok()
                    .and_then(|x| x.as_str().map(ToString::to_string))
                    .unwrap_or_default();
                if actual != want {
                    return false;
                }
            }
        }
    }
    if let Some(ref tag_filter) = filter.tag {
        let want = tag_filter.trim();
        if !want.is_empty() {
            let has_tag = msg
                .meta
                .get("tags")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .any(|t| t.eq_ignore_ascii_case(want))
                });
            if !has_tag {
                return false;
            }
        }
    }
    true
}

fn validate_group_name(raw: Option<&str>) -> Result<Option<String>> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.chars().count() > 64 {
        bail!("group name must be 64 characters or fewer");
    }
    Ok(Some(trimmed.to_string()))
}

/// Placeholder title for threads created without one, until the first prompt names them.
pub const UNTITLED_CONVERSATION_TITLE: &str = "New thread";
const AUTO_TITLE_MAX_CHARS: usize = 48;
/// `conversations.auto_title` states: the title is final (user- or AI-set) …
const AUTO_TITLE_PINNED: i64 = 0;
/// … the thread has no title yet …
const AUTO_TITLE_UNTITLED: i64 = 1;
/// … or it shows a placeholder cut from the first prompt until the AI title lands.
const AUTO_TITLE_PROVISIONAL: i64 = 2;

/// Builds a short thread title from a prompt: the first line with text, minus leading
/// `@Role` mentions and markdown markers, cut at a word boundary.
fn derive_conversation_title(prompt: &str) -> Option<String> {
    let line = prompt
        .lines()
        .map(|l| l.trim_start_matches(|c: char| c == '#' || c == '>' || c == '-' || c == '*' || c.is_whitespace()))
        .map(|l| {
            let words: Vec<&str> = l.split_whitespace().skip_while(|w| w.starts_with('@')).collect();
            words.join(" ")
        })
        .find(|l| l.chars().any(char::is_alphanumeric))?;
    let line = line.trim_end_matches(['.', ':', ',', ';']);
    if line.chars().count() <= AUTO_TITLE_MAX_CHARS {
        return Some(capitalize_first(line));
    }
    let cut: String = line.chars().take(AUTO_TITLE_MAX_CHARS).collect();
    let cut = match cut.rfind(' ') {
        Some(i) if i >= AUTO_TITLE_MAX_CHARS / 2 => &cut[..i],
        _ => cut.as_str(),
    };
    let cut = cut.trim_end_matches(|c: char| !c.is_alphanumeric());
    Some(format!("{}…", capitalize_first(cut)))
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[derive(Default)]
struct OffloadPatternDelta {
    occurrences: i64,
    results: i64,
    total_calls: i64,
    cost_known_results: i64,
    sum_input_tokens: i64,
    sum_cost_usd: f64,
    first_seen: Option<i64>,
    last_seen: Option<i64>,
}

impl Store {
    /// Incrementally mine completed `result` messages past the project watermark.
    ///
    /// Reads only live `messages` (never `deleted_result_telemetry`) in batches of 500,
    /// aggregating category-only sequences and advancing the watermark atomically.
    pub fn refresh_offload_patterns(&self, project_id: &str) -> Result<usize> {
        self.refresh_offload_patterns_with_hook(project_id, || Ok(()))
    }

    /// Same as [`Self::refresh_offload_patterns`], invoking `before_commit` inside each
    /// batch transaction before committing (used to test crash/interruption safety).
    pub fn refresh_offload_patterns_with_hook<F>(
        &self,
        project_id: &str,
        mut before_commit: F,
    ) -> Result<usize>
    where
        F: FnMut() -> Result<()>,
    {
        const BATCH_SIZE: i64 = 500;
        let mut total_processed = 0_usize;

        loop {
            let mut conn = self.conn.lock().map_err(|e| anyhow::anyhow!("lock: {e}"))?;
            let watermark: i64 = conn
                .query_row(
                    "SELECT last_message_id FROM offload_watermark WHERE project_id = ?1",
                    params![project_id],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);

            let mut stmt = conn.prepare(
                "SELECT m.id, m.meta_json, m.created_at, t.input_tokens, t.cost_equivalent_usd
                 FROM messages m
                 LEFT JOIN (
                     SELECT message_id,
                            SUM(input_tokens) AS input_tokens,
                            SUM(cost_equivalent_usd) AS cost_equivalent_usd
                     FROM token_ledger
                     WHERE message_id IS NOT NULL
                     GROUP BY message_id
                 ) t ON t.message_id = m.id
                 WHERE m.kind = 'result' AND m.id > ?1
                 ORDER BY m.id ASC
                 LIMIT ?2",
            )?;
            let rows: Vec<(i64, String, i64, Option<i64>, Option<f64>)> = stmt
                .query_map(params![watermark, BATCH_SIZE], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(stmt);

            if rows.is_empty() {
                break;
            }

            let batch_len = rows.len();
            let mut max_id = watermark;
            let mut deltas: std::collections::BTreeMap<(String, String, String), OffloadPatternDelta> =
                std::collections::BTreeMap::new();

            for (msg_id, meta_json, created_at, input_tokens, cost_usd) in rows {
                if msg_id > max_id {
                    max_id = msg_id;
                }
                let meta: serde_json::Value =
                    serde_json::from_str(&meta_json).unwrap_or(serde_json::Value::Null);
                let Some(calls) = meta
                    .get("tool_calls")
                    .and_then(serde_json::Value::as_array)
                    .filter(|c| !c.is_empty())
                else {
                    continue;
                };

                let obs = meta.get("entry_point_observation");
                let role_class = obs
                    .and_then(|o| o.get("role_class"))
                    .and_then(serde_json::Value::as_str)
                    .or_else(|| meta.get("role_class").and_then(serde_json::Value::as_str))
                    .unwrap_or("unknown")
                    .to_string();
                let session_kind = match obs
                    .and_then(|o| o.get("cold"))
                    .and_then(serde_json::Value::as_bool)
                {
                    Some(true) => "cold",
                    Some(false) => "warm",
                    None => "unknown",
                }
                .to_string();

                let mined = args0_core::offload::mine_sequences_with_counts(calls);
                if mined.is_empty() {
                    continue;
                }

                let has_cost = input_tokens.is_some() && cost_usd.is_some();
                let mut seen_in_result = std::collections::HashSet::new();

                for item in mined {
                    let seq_str = args0_core::offload::format_sequence(&item.sequence);
                    let key = (seq_str.clone(), role_class.clone(), session_kind.clone());
                    let entry = deltas.entry(key).or_default();
                    entry.occurrences += 1;
                    entry.total_calls += item.total_calls as i64;
                    if seen_in_result.insert(seq_str) {
                        entry.results += 1;
                        if has_cost {
                            entry.cost_known_results += 1;
                            entry.sum_input_tokens += input_tokens.unwrap_or(0);
                            entry.sum_cost_usd += cost_usd.unwrap_or(0.0);
                        }
                    }
                    entry.first_seen = Some(
                        entry
                            .first_seen
                            .map_or(created_at, |prev| prev.min(created_at)),
                    );
                    entry.last_seen = Some(
                        entry
                            .last_seen
                            .map_or(created_at, |prev| prev.max(created_at)),
                    );
                }
            }

            let tx = conn.transaction()?;
            {
                let mut upsert = tx.prepare(
                    "INSERT INTO offload_patterns (
                         project_id, sequence, role_class, session_kind,
                         occurrences, results, total_calls, cost_known_results,
                         sum_input_tokens, sum_cost_usd, first_seen, last_seen
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                     ON CONFLICT(project_id, sequence, role_class, session_kind) DO UPDATE SET
                         occurrences = offload_patterns.occurrences + excluded.occurrences,
                         results = offload_patterns.results + excluded.results,
                         total_calls = offload_patterns.total_calls + excluded.total_calls,
                         cost_known_results = offload_patterns.cost_known_results + excluded.cost_known_results,
                         sum_input_tokens = offload_patterns.sum_input_tokens + excluded.sum_input_tokens,
                         sum_cost_usd = offload_patterns.sum_cost_usd + excluded.sum_cost_usd,
                         first_seen = MIN(offload_patterns.first_seen, excluded.first_seen),
                         last_seen = MAX(offload_patterns.last_seen, excluded.last_seen)",
                )?;
                for ((sequence, role_class, session_kind), delta) in deltas {
                    upsert.execute(params![
                        project_id,
                        sequence,
                        role_class,
                        session_kind,
                        delta.occurrences,
                        delta.results,
                        delta.total_calls,
                        delta.cost_known_results,
                        delta.sum_input_tokens,
                        delta.sum_cost_usd,
                        delta.first_seen.unwrap_or(0),
                        delta.last_seen.unwrap_or(0),
                    ])?;
                }
            }
            tx.execute(
                "INSERT INTO offload_watermark (project_id, last_message_id)
                 VALUES (?1, ?2)
                 ON CONFLICT(project_id) DO UPDATE SET
                     last_message_id = MAX(offload_watermark.last_message_id, excluded.last_message_id)",
                params![project_id, max_id],
            )?;
            before_commit()?;
            tx.commit()?;

            total_processed += batch_len;
            if (batch_len as i64) < BATCH_SIZE {
                break;
            }
        }

        Ok(total_processed)
    }

    /// Return the current offload watermark for `project_id`, if any.
    pub fn offload_watermark(&self, project_id: &str) -> Result<Option<i64>> {
        let conn = self.conn.lock().map_err(|e| anyhow::anyhow!("lock: {e}"))?;
        conn.query_row(
            "SELECT last_message_id FROM offload_watermark WHERE project_id = ?1",
            params![project_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Return up to `limit` ranked offload opportunities for `project_id`.
    pub fn top_offload_opportunities(
        &self,
        project_id: &str,
        limit: usize,
    ) -> Result<Vec<OffloadOpportunityRow>> {
        let conn = self.conn.lock().map_err(|e| anyhow::anyhow!("lock: {e}"))?;
        let mut stmt = conn.prepare(
            "SELECT sequence, role_class, session_kind, occurrences, results,
                    total_calls, cost_known_results, sum_input_tokens, sum_cost_usd,
                    first_seen, last_seen
             FROM offload_patterns
             WHERE project_id = ?1",
        )?;
        let mut rows: Vec<OffloadOpportunityRow> = stmt
            .query_map(params![project_id], |r| {
                let sequence: String = r.get(0)?;
                let role_class: String = r.get(1)?;
                let session_kind: String = r.get(2)?;
                let occurrences: u64 = r.get::<_, i64>(3)?.max(0) as u64;
                let results: u64 = r.get::<_, i64>(4)?.max(0) as u64;
                let total_calls: u64 = r.get::<_, i64>(5)?.max(0) as u64;
                let cost_known_results: u64 = r.get::<_, i64>(6)?.max(0) as u64;
                let sum_input_tokens: i64 = r.get(7)?;
                let sum_cost_usd: f64 = r.get(8)?;
                let first_seen: i64 = r.get(9)?;
                let last_seen: i64 = r.get(10)?;

                let seq_len = sequence.split('>').filter(|s| !s.is_empty()).count() as u64;
                let estimated_avoidable_calls = seq_len.saturating_sub(1).saturating_mul(occurrences);
                let avg_calls_in_pattern = if occurrences > 0 {
                    total_calls as f64 / occurrences as f64
                } else {
                    0.0
                };
                let cost_coverage = if results > 0 {
                    cost_known_results as f64 / results as f64
                } else {
                    0.0
                };
                let avg_input_tokens = (cost_known_results > 0)
                    .then(|| sum_input_tokens as f64 / cost_known_results as f64);
                let avg_cost_usd = (cost_known_results > 0)
                    .then(|| sum_cost_usd / cost_known_results as f64);
                let candidate_replacement =
                    args0_core::offload::candidate_replacement(&sequence).to_string();

                Ok(OffloadOpportunityRow {
                    sequence,
                    role_class,
                    session_kind,
                    occurrences,
                    results,
                    avg_calls_in_pattern,
                    estimated_avoidable_calls,
                    cost_known_results,
                    cost_coverage,
                    avg_input_tokens,
                    avg_cost_usd,
                    first_seen,
                    last_seen,
                    candidate_replacement,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        rows.sort_by(|a, b| {
            b.estimated_avoidable_calls
                .cmp(&a.estimated_avoidable_calls)
                .then_with(|| b.last_seen.cmp(&a.last_seen))
                .then_with(|| a.sequence.cmp(&b.sequence))
                .then_with(|| a.role_class.cmp(&b.role_class))
                .then_with(|| a.session_kind.cmp(&b.session_kind))
        });
        rows.truncate(limit);
        Ok(rows)
    }
}

fn sanitize_conv_id(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    let mut out = String::new();
    let mut prev_dash = false;
    for c in lower.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untitled_conversation_gets_provisional_then_ai_title() {
        let dir = std::env::temp_dir().join(format!("args0-auto-title-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.db")).unwrap();
        let conv = store.create_conversation_in_group(None, "  ", Some("G")).unwrap();
        assert_eq!(conv.title, UNTITLED_CONVERSATION_TITLE);
        assert!(conv.id.starts_with("t-"), "{}", conv.id);
        let other = store.create_conversation(None, "").unwrap();
        assert_ne!(conv.id, other.id);

        assert!(store.provisional_title_conversation(&conv.id, "@Planner  \n").unwrap().is_none());
        let named = store
            .provisional_title_conversation(&conv.id, "@Planner fix the login bug.\nmore detail")
            .unwrap()
            .unwrap();
        assert_eq!(named.title, "Fix the login bug");
        assert_eq!(named.group_name.as_deref(), Some("G"));
        // A second prompt does not re-trigger the provisional step.
        assert!(store.provisional_title_conversation(&conv.id, "something else").unwrap().is_none());
        // The AI title replaces the provisional one exactly once.
        let ai = store.apply_ai_conversation_title(&conv.id, "Login bug fix").unwrap().unwrap();
        assert_eq!(ai.title, "Login bug fix");
        assert!(store.apply_ai_conversation_title(&conv.id, "Other").unwrap().is_none());

        // A user edit pins the title: neither step overrides it.
        store.provisional_title_conversation(&other.id, "prompt").unwrap().unwrap();
        store.update_conversation(&other.id, Some("Mine"), None).unwrap();
        assert!(store.apply_ai_conversation_title(&other.id, "AI").unwrap().is_none());

        // Explicitly titled threads are never auto-renamed.
        let titled = store.create_conversation(None, "Explicit").unwrap();
        assert_eq!(titled.id, "explicit");
        assert!(store.provisional_title_conversation(&titled.id, "prompt").unwrap().is_none());
        assert!(store.apply_ai_conversation_title(&titled.id, "AI").unwrap().is_none());
    }

    #[test]
    fn project_settings_round_trip_and_survive_reopen() {
        let dir = std::env::temp_dir().join(format!("args0-settings-{}", uuid::Uuid::new_v4()));
        let path = dir.join("state.db");
        let store = Store::open(&path).unwrap();
        assert_eq!(store.get_setting("away_mode").unwrap(), None);
        store.set_setting("away_mode", "true").unwrap();
        store.set_setting("away_mode", "false").unwrap();
        assert_eq!(store.get_setting("away_mode").unwrap().as_deref(), Some("false"));
        store.set_setting("away_mode", "true").unwrap();
        drop(store);
        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.get_setting("away_mode").unwrap().as_deref(), Some("true"));
    }

    #[test]
    fn derive_conversation_title_trims_and_truncates() {
        assert_eq!(derive_conversation_title("## @Coder @Reviewer add tests").as_deref(), Some("Add tests"));
        assert_eq!(derive_conversation_title("\n\n   \n").as_deref(), None);
        let long = "We need a auto thread naming. User should be able to edit, but no need to show text box";
        let t = derive_conversation_title(long).unwrap();
        assert!(t.ends_with('…'), "{t}");
        assert!(t.chars().count() <= AUTO_TITLE_MAX_CHARS + 1, "{t}");
        assert_eq!(t, "We need a auto thread naming. User should be…");
    }

    #[test]
    fn turn_end_question_messages_reset_at_latest_human_invocation() {
        let dir = std::env::temp_dir().join(format!("args0-turn-end-q-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.db")).unwrap();
        store.create_conversation(Some("t1"), "T1").unwrap();
        store.create_conversation(Some("t2"), "T2").unwrap();
        let none = HashMap::new();
        let mut with_q = HashMap::new();
        with_q.insert(
            "questions".to_string(),
            serde_json::json!([{"id": "q1", "question": "Next?", "options": []}]),
        );
        let mut delegated = HashMap::new();
        delegated.insert("delegated_by_role".to_string(), serde_json::json!("Planner"));
        let insert = |conv: &str, kind: MessageKind, content: &str, meta: &HashMap<String, Value>| {
            store
                .insert_message(conv, kind, Some("Coder"), content, &[], None, None, None, meta)
                .unwrap()
        };

        insert("t1", MessageKind::Invocation, "@Coder go", &none);
        let stale = insert("t1", MessageKind::Result, "pick", &with_q);
        insert("t1", MessageKind::Invocation, "@Coder something else", &none);
        let fresh = insert("t1", MessageKind::Result, "pick again", &with_q);
        // Delegated and args0-generated invocations do not count as the human moving on.
        insert("t1", MessageKind::Invocation, "@Referee check", &delegated);
        insert("t1", MessageKind::Invocation, "[args0 delegation result] done", &none);
        insert("t1", MessageKind::Result, "no questions", &none);
        // A thread with no human invocation at all still reports its questions.
        let t2 = insert("t2", MessageKind::Result, "pick", &with_q);
        // Invocations carrying question meta are not turn-end prompts.
        insert("t2", MessageKind::Invocation, "[args0 note]", &with_q);

        let ids: Vec<i64> = store
            .list_turn_end_question_messages_since_human()
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, vec![fresh.id, t2.id]);
        assert!(!ids.contains(&stale.id));

        insert("t1", MessageKind::Invocation, "@Coder answered", &none);
        let ids: Vec<i64> = store
            .list_turn_end_question_messages_since_human()
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, vec![t2.id]);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn scratch_generations_survive_reopen_and_conversation_deletion() {
        let dir = std::env::temp_dir().join(format!("args0-generations-{}", uuid::Uuid::new_v4()));
        let path = dir.join("state.db");
        let store = Store::open(&path).unwrap();
        store.create_conversation(Some("review"), "Review").unwrap();
        assert_eq!(store.get_scratch_generation("review-snapshot").unwrap(), 0);
        assert_eq!(store.increment_scratch_generation("review-snapshot").unwrap(), 1);
        assert_eq!(store.increment_scratch_generation("review-snapshot").unwrap(), 2);
        assert_eq!(store.increment_scratch_generation("other-snapshot").unwrap(), 1);
        assert!(store.delete_conversation("review").unwrap().is_some());
        drop(store);

        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.get_scratch_generation("review-snapshot").unwrap(), 2);
        assert_eq!(reopened.increment_scratch_generation("review-snapshot").unwrap(), 3);
        assert_eq!(reopened.get_scratch_generation("other-snapshot").unwrap(), 1);
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn incarnation_guarded_writes_reject_deleted_conversations() {
        let dir = std::env::temp_dir().join(format!("args0-incarnation-writes-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.db")).unwrap();
        let first = store.create_conversation(Some("review"), "Review").unwrap();
        let session = SavedAgentSession {
            conversation_id: first.id.clone(),
            role: "Reviewer".into(),
            binding_id: "opus".into(),
            provider: "claude-code".into(),
            model: None,
            acp_session_id: "acp-session".into(),
            worktree_path: "/tmp/review".into(),
            updated_at: 1,
            last_input_tokens: None,
            sent_ref_hashes_json: None,
            config_signature: None,
        };
        let insert = |incarnation: &str| {
            store.insert_message_for_incarnation(
                &first.id, incarnation, MessageKind::Result, Some("Reviewer"),
                "review result", &[], None, None, None, &HashMap::new(),
            ).unwrap()
        };
        let upsert = |incarnation: &str| {
            store.upsert_agent_session_for_incarnation(&session, incarnation).unwrap()
        };
        let assert_empty = || {
            assert!(store.list_messages(Some(&first.id), 10).unwrap().is_empty());
            assert!(store.list_agent_sessions(&first.id, "Reviewer").unwrap().is_empty());
        };

        assert!(store.conversation_matches_incarnation(&first.id, &first.incarnation).unwrap());
        assert!(insert(&first.incarnation).is_some());
        assert!(upsert(&first.incarnation));
        assert_eq!(store.list_messages(Some(&first.id), 10).unwrap().len(), 1);
        assert_eq!(store.list_agent_sessions(&first.id, "Reviewer").unwrap().len(), 1);
        assert_eq!(store.delete_conversation(&first.id).unwrap(), Some(first.incarnation.clone()));
        assert!(!store.conversation_matches_incarnation(&first.id, &first.incarnation).unwrap());
        assert!(insert(&first.incarnation).is_none());
        assert!(!upsert(&first.incarnation));
        assert_empty();

        let replacement = store.create_conversation(Some(&first.id), "Replacement").unwrap();
        assert_ne!(first.incarnation, replacement.incarnation);
        assert!(insert(&first.incarnation).is_none());
        assert!(!upsert(&first.incarnation));
        assert_empty();
        assert!(insert(&replacement.incarnation).is_some());
        assert!(upsert(&replacement.incarnation));
        store.delete_agent_session_for_incarnation(&first.id, &first.incarnation, "Reviewer", None).unwrap();
        assert_eq!(store.list_agent_sessions(&first.id, "Reviewer").unwrap().len(), 1);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inserts_searches_and_backs_up() {
        let dir = std::env::temp_dir().join(format!("args0-store-test-{}", std::process::id()));
        let db_path = dir.join("state.db");
        let store = Store::open(&db_path).unwrap();

        let msg = store
            .insert_message(
                "main",
                MessageKind::Record,
                Some("Proposer"),
                "Relational composition gate passed on seed 42",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        assert_eq!(msg.id, 1);

        let hits = store.search_messages("composition", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, 1);

        let backup = store.backup_compressed(&dir.join("backups")).unwrap();
        assert!(backup.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn queries_diffs_turns_and_agent_sessions() {
        let dir = std::env::temp_dir().join(format!(
            "args0-store-m1-test-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let db_path = dir.join("state.db");
        let store = Store::open(&db_path).unwrap();

        let inv = store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Runner"),
                "@Runner fix bug",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let res_with_diff = store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Runner"),
                "Fixed bug in lib.rs",
                &[],
                None,
                Some("abc123"),
                None,
                &HashMap::new(),
            )
            .unwrap();
        let _note = store
            .insert_message(
                "main",
                MessageKind::Note,
                None,
                "Side note",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();

        assert_eq!(store.get_message(inv.id).unwrap().unwrap().id, inv.id);
        assert!(store.get_message(9999).unwrap().is_none());

        let diffs = store.list_messages_with_diffs(Some("main"), 10).unwrap();
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].id, res_with_diff.id);

        let turns = store.list_role_turns("main", "runner", 10).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].role, "user");
        assert_eq!(turns[0].content, "@Runner fix bug");
        assert_eq!(turns[1].role, "assistant");
        assert_eq!(turns[1].content, "Fixed bug in lib.rs");

        let saved = SavedAgentSession {
            conversation_id: "main".into(),
            role: "Runner".into(),
            binding_id: "default".into(),
            provider: "codex".into(),
            model: Some("gpt-5".into()),
            acp_session_id: "sess-1".into(),
            worktree_path: "/tmp/wt-1".into(),
            updated_at: 100,
            last_input_tokens: Some(42_000),
            sent_ref_hashes_json: Some(r#"{"12":"abc"}"#.into()),
            config_signature: Some("sig-1".into()),
        };
        store.upsert_agent_session(&saved).unwrap();
        let loaded = store
            .get_agent_session("main", "RUNNER", "default")
            .unwrap()
            .unwrap();
        assert_eq!(loaded.acp_session_id, "sess-1");
        assert_eq!(loaded.model.as_deref(), Some("gpt-5"));
        assert_eq!(loaded.last_input_tokens, Some(42_000));
        assert_eq!(
            loaded.sent_ref_hashes_json.as_deref(),
            Some(r#"{"12":"abc"}"#)
        );
        assert_eq!(loaded.config_signature.as_deref(), Some("sig-1"));

        let updated = SavedAgentSession {
            acp_session_id: "sess-2".into(),
            updated_at: 200,
            last_input_tokens: None,
            sent_ref_hashes_json: None,
            config_signature: Some("sig-2".into()),
            ..saved
        };
        store.upsert_agent_session(&updated).unwrap();
        let reloaded = store
            .get_agent_session("main", "runner", "default")
            .unwrap()
            .unwrap();
        assert_eq!(reloaded.acp_session_id, "sess-2");
        assert_eq!(reloaded.last_input_tokens, Some(42_000));
        assert_eq!(
            reloaded.sent_ref_hashes_json.as_deref(),
            Some(r#"{"12":"abc"}"#)
        );
        assert_eq!(reloaded.config_signature.as_deref(), Some("sig-2"));

        // Two bindings for the same (conversation_id, role) coexist cleanly and list ordered by updated_at DESC.
        store
            .upsert_agent_session(&SavedAgentSession {
                conversation_id: "main".into(),
                role: "Runner".into(),
                binding_id: "hydrogen".into(),
                provider: "agy".into(),
                model: Some("gemini-4-hydrogen".into()),
                acp_session_id: "sess-h".into(),
                worktree_path: "/tmp/wt-1".into(),
                updated_at: 250,
                last_input_tokens: Some(1_000),
                sent_ref_hashes_json: None,
                config_signature: None,
            })
            .unwrap();
        let listed = store.list_agent_sessions("main", "Runner").unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].binding_id, "hydrogen");
        assert_eq!(listed[1].binding_id, "default");

        store
            .delete_agent_session("main", "Runner", Some("default"))
            .unwrap();
        assert!(store
            .get_agent_session("main", "Runner", "default")
            .unwrap()
            .is_none());
        assert!(store
            .get_agent_session("main", "Runner", "hydrogen")
            .unwrap()
            .is_some());
        store.delete_agent_session("main", "Runner", None).unwrap();
        assert!(store
            .list_agent_sessions("main", "Runner")
            .unwrap()
            .is_empty());

        store
            .upsert_agent_session(&SavedAgentSession {
                conversation_id: "main".into(),
                role: "Proposer".into(),
                binding_id: "default".into(),
                provider: "agy".into(),
                model: None,
                acp_session_id: "sess-p".into(),
                worktree_path: "/tmp/wt-shared".into(),
                updated_at: 300,
                last_input_tokens: None,
                sent_ref_hashes_json: None,
                config_signature: None,
            })
            .unwrap();
        store
            .upsert_agent_session(&SavedAgentSession {
                conversation_id: "main".into(),
                role: "Runner".into(),
                binding_id: "default".into(),
                provider: "codex".into(),
                model: None,
                acp_session_id: "sess-r".into(),
                worktree_path: "/tmp/wt-shared".into(),
                updated_at: 301,
                last_input_tokens: None,
                sent_ref_hashes_json: None,
                config_signature: None,
            })
            .unwrap();
        store
            .delete_agent_sessions_for_worktree_path("/tmp/wt-shared")
            .unwrap();
        assert!(store
            .get_agent_session("main", "Proposer", "default")
            .unwrap()
            .is_none());
        assert!(store
            .get_agent_session("main", "Runner", "default")
            .unwrap()
            .is_none());

        // Verify idempotent migration on an older 2-col PK agent_sessions table without M10/M11 columns.
        let legacy_path = dir.join("legacy-sessions.db");
        {
            let legacy_conn = Connection::open(&legacy_path).unwrap();
            legacy_conn
                .execute_batch(
                    "CREATE TABLE agent_sessions (
                        conversation_id TEXT NOT NULL,
                        role TEXT NOT NULL,
                        provider TEXT NOT NULL,
                        acp_session_id TEXT NOT NULL,
                        worktree_path TEXT NOT NULL,
                        updated_at INTEGER NOT NULL,
                        PRIMARY KEY (conversation_id, role)
                    );
                    INSERT INTO agent_sessions VALUES ('main', 'coder', 'agy', 'old-sid', '/tmp/wt', 50);",
                )
                .unwrap();
        }
        let migrated = Store::open(&legacy_path).unwrap();
        let old = migrated
            .get_agent_session("main", "coder", "default")
            .unwrap()
            .unwrap();
        assert_eq!(old.acp_session_id, "old-sid");
        assert_eq!(old.binding_id, "default");
        assert_eq!(old.last_input_tokens, None);
        assert_eq!(old.sent_ref_hashes_json, None);

        // Verify migration on an M11 2-col PK agent_sessions table preserves last_input_tokens & sent_ref_hashes_json.
        let m11_path = dir.join("m11-sessions.db");
        {
            let m11_conn = Connection::open(&m11_path).unwrap();
            m11_conn
                .execute_batch(
                    "CREATE TABLE agent_sessions (
                        conversation_id TEXT NOT NULL,
                        role TEXT NOT NULL,
                        provider TEXT NOT NULL,
                        acp_session_id TEXT NOT NULL,
                        worktree_path TEXT NOT NULL,
                        updated_at INTEGER NOT NULL,
                        last_input_tokens INTEGER,
                        sent_ref_hashes_json TEXT,
                        PRIMARY KEY (conversation_id, role)
                    );
                    INSERT INTO agent_sessions VALUES ('main', 'coder', 'agy', 'm11-sid', '/tmp/wt', 90, 35000, '{\"1\":\"aa\"}');",
                )
                .unwrap();
        }
        let migrated_m11 = Store::open(&m11_path).unwrap();
        let m11_row = migrated_m11
            .get_agent_session("main", "coder", "default")
            .unwrap()
            .unwrap();
        assert_eq!(m11_row.acp_session_id, "m11-sid");
        assert_eq!(m11_row.last_input_tokens, Some(35_000));
        assert_eq!(m11_row.sent_ref_hashes_json.as_deref(), Some("{\"1\":\"aa\"}"));
        // Now a second binding can be inserted for the same (conversation_id, role).
        migrated_m11
            .upsert_agent_session(&SavedAgentSession {
                conversation_id: "main".into(),
                role: "coder".into(),
                binding_id: "opus".into(),
                provider: "claude-code".into(),
                model: Some("opus".into()),
                acp_session_id: "opus-sid".into(),
                worktree_path: "/tmp/wt".into(),
                updated_at: 95,
                last_input_tokens: None,
                sent_ref_hashes_json: None,
                config_signature: None,
            })
            .unwrap();
        assert_eq!(
            migrated_m11
                .list_agent_sessions("main", "coder")
                .unwrap()
                .len(),
            2
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_legacy_fts_searches_safely_and_supports_ledger_and_conversations() {
        use args0_core::models::VerdictKind;

        let dir = std::env::temp_dir().join(format!(
            "args0-store-m2-test-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("state.db");

        // 1. Seed a legacy M1 3-column FTS5 schema directly.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE conversations (id TEXT PRIMARY KEY, title TEXT NOT NULL, created_at INTEGER NOT NULL);
                INSERT INTO conversations (id, title, created_at) VALUES ('main', 'Main', 1);
                CREATE TABLE messages (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    conversation_id TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    role TEXT,
                    content TEXT NOT NULL,
                    refs_json TEXT NOT NULL DEFAULT '[]',
                    verdict_json TEXT,
                    diff_blob TEXT,
                    usage_json TEXT,
                    meta_json TEXT NOT NULL DEFAULT '{}',
                    created_at INTEGER NOT NULL
                );
                CREATE VIRTUAL TABLE messages_fts USING fts5(content, role, kind, content='messages', content_rowid='id');
                CREATE TRIGGER messages_ai AFTER INSERT ON messages BEGIN
                    INSERT INTO messages_fts(rowid, content, role, kind) VALUES (new.id, new.content, coalesce(new.role, ''), new.kind);
                END;
                INSERT INTO messages (conversation_id, kind, role, content, verdict_json, meta_json, created_at)
                VALUES ('main', 'result', 'Referee', 'Legacy check', '{\"verdict\":\"needs-this-null\",\"null_test\":\"perm\",\"null_result\":\"todo\",\"evidence\":\"x\",\"reasoning\":\"y\"}', '{\"tags\":[\"sri\"]}', 10);
                ",
            )
            .unwrap();
        }

        // 2. Re-open with M2 Store and verify schema migration + rebuild works.
        let store = Store::open(&db_path).unwrap();
        let hits = store
            .search_filtered(&SearchFilter {
                query: "needs-this-null".into(),
                verdict: Some("needs-this-null".into()),
                tag: Some("SRI".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message.id, 1);

        // 3. Special characters in queries never crash FTS5.
        let _ = store.search_messages("needs-this-null \"quoted\" https://arxiv.org/abs/1 #1 ---", 10).unwrap();
        let id_hits = store
            .search_filtered(&SearchFilter {
                query: "#1".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(id_hits.len(), 1);
        assert_eq!(id_hits[0].message.id, 1);

        // 4. Ledger update, verdict attachment, and provenance queries.
        let mut meta = HashMap::new();
        meta.insert("title".into(), serde_json::json!("Baseline Gate"));
        meta.insert("tags".into(), serde_json::json!(["gate", "seed42"]));
        let rec = store
            .insert_message(
                "main",
                MessageKind::Record,
                Some("Proposer"),
                "Initial gate record",
                &[1],
                None,
                Some("diffhash1"),
                None,
                &meta,
            )
            .unwrap();

        let verdict = Verdict {
            verdict: VerdictKind::Confirmed,
            schema: None,
            null_test: "label shuffle".into(),
            null_result: "chance".into(),
            evidence: "3 seeds".into(),
            reasoning: "holds".into(),
            summary: String::new(),
            checks_run: Vec::new(),
            findings: Vec::new(),
            risks: String::new(),
        };
        let updated = store
            .set_message_verdict(rec.id, Some(&verdict))
            .unwrap()
            .unwrap();
        assert_eq!(updated.verdict.as_ref().unwrap().verdict, VerdictKind::Confirmed);

        // AFTER UPDATE trigger re-indexed verdict_json.
        let v_hits = store
            .search_filtered(&SearchFilter {
                query: "shuffle".into(),
                verdict: Some("confirmed".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(v_hits.len(), 1);
        assert_eq!(v_hits[0].message.id, rec.id);

        let ref_verdicts = store.find_verdicts_referencing(&[1], 10).unwrap();
        assert_eq!(ref_verdicts.len(), 1);
        assert_eq!(ref_verdicts[0].id, rec.id);

        let counts = store.ledger_counts(Some("main")).unwrap();
        assert_eq!(counts.total, 2);
        assert_eq!(counts.records, 1);
        assert_eq!(counts.verdicts, 2);
        assert_eq!(counts.diffs, 1);

        // 5. Conversations CRUD + main protection.
        let conv = store.create_conversation(None, "Ablation Study").unwrap();
        assert_eq!(conv.id, "ablation-study");
        store
            .insert_message(
                &conv.id,
                MessageKind::Note,
                None,
                "Thread note",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let renamed = store
            .rename_conversation(&conv.id, "Ablation Study v2")
            .unwrap()
            .unwrap();
        assert_eq!(renamed.title, "Ablation Study v2");
        assert!(store.delete_conversation("main").is_err());
        assert_eq!(store.delete_conversation(&conv.id).unwrap(), Some(conv.incarnation.clone()));
        assert_eq!(store.delete_conversation(&conv.id).unwrap(), None);
        assert!(store.list_messages(Some(&conv.id), 10).unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn entry_point_metrics_respect_window_and_thread_and_keep_paths_local() {
        let dir = std::env::temp_dir().join(format!("args0-entry-metrics-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.db")).unwrap();
        let other = store.create_conversation(None, "Another thread").unwrap();
        let write_sample = |cid: &str, mode: &str, hit, precision, calls| {
            let meta = HashMap::from([("entry_points".into(), serde_json::json!({
                "mode": mode,
                "hit_at_5": hit,
                "precision_at_5": precision,
                "precision_at_k": 1.0,
                "pre_edit_tool_calls": calls,
                "predicted_files": ["src/local_prediction.rs"],
            }))]);
            store.insert_message(cid, MessageKind::Result, Some("Coder"), "done", &[], None, None, None, &meta).unwrap()
        };
        write_sample("main", "turn0_index", true, 0.2, 4);
        write_sample("main", "thread_working_set", false, 0.0, 8);
        write_sample("main", "abstained", false, 0.0, 20);
        write_sample(&other.id, "reviewer_diff", true, 1.0, 1);
        let old = write_sample("main", "turn0_index", true, 0.5, 12);
        store.conn.lock().unwrap().execute(
            "UPDATE messages SET created_at = 1 WHERE id = ?",
            params![old.id],
        ).unwrap();

        let live = store.query_entry_point_accuracy().unwrap();
        assert_eq!(live.turns_with_hints, 4);
        assert_eq!(live.abstained_turns, 1);
        assert_eq!(live.live_hit_at_5_pct, Some(75.0));
        assert!((live.mean_precision_at_5.unwrap() - 0.425).abs() < 1e-9);
        assert_eq!(live.avg_pre_edit_calls_with_hints, Some(6.25));

        let scoped = store.query_token_metrics(7, Some("main"), None, 80).unwrap();
        assert_eq!(scoped.entry_point_hints_shown, 2);
        assert_eq!(scoped.entry_point_hit_rate, 0.5);
        assert_eq!(scoped.avg_pre_edit_tool_calls, 6.0);
        let payload = serde_json::to_string(&scoped).unwrap();
        assert!(!payload.contains("predicted_files"));
        assert!(!payload.contains("src/local_prediction.rs"));
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn conversation_pages_sort_by_activity_with_stable_cursor() {
        let dir = std::env::temp_dir().join(format!("args0-conv-pages-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.db")).unwrap();
        let ids: Vec<String> = (0..5)
            .map(|i| store.create_conversation(None, &format!("Thread {i}")).unwrap().id)
            .collect();
        {
            let conn = store.conn.lock().unwrap();
            for (i, id) in ids.iter().enumerate() {
                conn.execute(
                    "UPDATE conversations SET last_activity_at = ?1 WHERE id = ?2",
                    params![100 + i as i64, id],
                )
                .unwrap();
            }
            // A tie on activity is broken by id, so no row is skipped or repeated.
            conn.execute("UPDATE conversations SET last_activity_at = 103 WHERE id = ?1", params![ids[2]])
                .unwrap();
        }
        // A new message moves its thread to the top.
        store
            .insert_message(&ids[0], MessageKind::Note, None, "hi", &[], None, None, None, &HashMap::new())
            .unwrap();

        let mut seen = Vec::new();
        let mut cursor: Option<(i64, String)> = None;
        loop {
            let (page, next) = store
                .list_conversations_page(2, cursor.as_ref().map(|(ts, id)| (*ts, id.as_str())))
                .unwrap();
            assert!(page.len() <= 2);
            seen.extend(page.into_iter().map(|c| c.id));
            match next {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        let mut tied = vec![ids[2].clone(), ids[3].clone()];
        tied.sort();
        tied.reverse();
        let expected = vec![ids[0].clone(), ids[4].clone(), tied[0].clone(), tied[1].clone(), ids[1].clone()];
        assert_eq!(seen, expected);
        assert!(!seen.iter().any(|id| id == "main"));

        let all = store.list_conversations().unwrap();
        assert_eq!(all[0].id, "main");
        assert_eq!(all[1].id, ids[0]);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn entry_point_cohorts_group_arms_with_explicit_denominators() {
        let dir = std::env::temp_dir().join(format!("args0-ep-cohorts-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.db")).unwrap();
        let conv = store.create_conversation(None, "Trial").unwrap();
        let doomed = store.create_conversation(None, "Doomed").unwrap();
        let obs = |arm: &str, exposure: &str, outcome: serde_json::Value| {
            serde_json::json!({
                "version": 1, "arm": arm, "experiment_id": "exp-1", "exposure": exposure,
                "role_class": "worker", "cold": true, "candidate_mode": null,
                "acquisition_ms": 10, "outcome": outcome,
            })
        };
        let scored = |recall: f64, nav: u64, before: Option<u64>| serde_json::json!({
            "target_basis": "turn_diff", "eligible_target_count": 4, "recall_at_5": recall,
            "precision_at_5": 0.2, "navigation_calls": nav, "total_calls": nav + 2,
            "calls_before_edit": before,
        });
        let rows = [
            (&conv.id, obs("control", "control", serde_json::json!({
                "target_basis": "turn_diff", "eligible_target_count": 2, "recall_at_5": null,
                "context_lookup_calls": 2, "navigation_calls": 8, "total_calls": 10, "calls_before_edit": 9}))),
            (&conv.id, obs("shadow", "shadow", scored(0.5, 6, Some(5)))),
            (&conv.id, obs("shadow", "shadow", scored(0.25, 4, None))),
            (&conv.id, obs("shadow", "shadow", serde_json::json!({
                "target_basis": "unknown", "eligible_target_count": null,
                "navigation_calls": 1, "total_calls": 1, "calls_before_edit": null}))),
            (&doomed.id, obs("active", "abstained", scored(0.0, 3, Some(2)))),
        ];
        for (conv_id, observation) in rows {
            let meta = HashMap::from([("entry_point_observation".into(), observation)]);
            store
                .insert_message(conv_id, MessageKind::Result, Some("Coder"), "x", &[], None, None, None, &meta)
                .unwrap();
        }
        // Legacy hint metrics without an observation, and malformed observation.
        let legacy = HashMap::from([(
            "entry_points".into(),
            serde_json::json!({"mode": "turn0_index", "hit_at_5": true, "pre_edit_tool_calls": 3}),
        )]);
        store.insert_message(&conv.id, MessageKind::Result, Some("Coder"), "x", &[], None, None, None, &legacy).unwrap();
        let malformed = HashMap::from([("entry_point_observation".into(), serde_json::json!("oops"))]);
        store.insert_message(&conv.id, MessageKind::Result, Some("Coder"), "x", &[], None, None, None, &malformed).unwrap();
        store.delete_conversation(&doomed.id).unwrap();

        let accuracy = store.query_entry_point_accuracy().unwrap();
        assert_eq!(accuracy.legacy_unobserved_turns, 1);
        let cohorts = &accuracy.cohorts;
        assert_eq!(cohorts.len(), 3, "{cohorts:#?}");
        let find = |arm: &str| cohorts.iter().find(|c| c.arm == arm).unwrap();
        let active = find("active");
        assert_eq!((active.exposure.as_str(), active.turns), ("abstained", 1));
        let control = find("control");
        assert_eq!((control.turns, control.target_known_turns, control.scored_turns), (1, 1, 0));
        assert_eq!(control.mean_recall_at_5, None);
        assert_eq!(control.avg_context_lookup_calls, Some(2.0));
        assert_eq!(control.avg_navigation_calls, Some(8.0));
        let shadow = find("shadow");
        assert_eq!(shadow.turns, 3);
        assert_eq!(shadow.cold, Some(true));
        assert_eq!((shadow.target_known_turns, shadow.target_unknown_turns), (2, 1));
        assert_eq!(shadow.scored_turns, 2);
        assert_eq!(shadow.mean_recall_at_5, Some(0.375));
        assert_eq!(shadow.edit_turns, 1);
        assert_eq!(shadow.avg_calls_before_edit, Some(5.0));
        assert_eq!(shadow.avg_navigation_calls, Some(11.0 / 3.0));
        assert_eq!(shadow.cost_known_turns, 0);
        assert_eq!(shadow.avg_cost_usd, None);

        let scoped = store.query_token_metrics(0, Some(&conv.id), None, 80).unwrap();
        assert_eq!(scoped.entry_point_hints_shown, 1);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn deleting_a_thread_keeps_its_result_telemetry() {
        let dir = std::env::temp_dir().join(format!("args0-del-telemetry-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.db")).unwrap();
        let conv = store.create_conversation(None, "Doomed").unwrap();
        let meta = HashMap::from([
            ("entry_points".into(), serde_json::json!({"mode": "turn0_index", "hit_at_5": true, "precision_at_5": 0.4, "pre_edit_tool_calls": 3})),
            ("session_rotation_reason".into(), serde_json::json!("cold-cache-ttl")),
        ]);
        store
            .insert_message(&conv.id, MessageKind::Result, Some("Coder"), "secret content", &[], None, None, None, &meta)
            .unwrap();
        store.delete_conversation(&conv.id).unwrap();

        let accuracy = store.query_entry_point_accuracy().unwrap();
        assert_eq!(accuracy.turns_with_hints, 1);
        assert_eq!(accuracy.live_hit_at_5_pct, Some(100.0));
        let metrics = store.query_token_metrics(0, None, None, 80).unwrap();
        assert_eq!(metrics.hygiene.cold_cache_rotations, 1);
        let scoped = store.query_token_metrics(0, Some(&conv.id), None, 80).unwrap();
        assert_eq!(scoped.entry_point_hints_shown, 1);
        // Only metadata survives the delete, never the message body.
        let kept: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM deleted_result_telemetry WHERE meta_json LIKE '%secret content%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, 0);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tracks_token_ledger_metrics_backfill_and_budgets() {
        let dir = std::env::temp_dir().join(format!(
            "args0-store-m4-test-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("state.db");

        // 1. Seed legacy M3 message with usage_json before opening M4 store.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE conversations (id TEXT PRIMARY KEY, title TEXT NOT NULL, created_at INTEGER NOT NULL);
                INSERT INTO conversations (id, title, created_at) VALUES ('main', 'Main', 1);
                CREATE TABLE messages (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    conversation_id TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    role TEXT,
                    content TEXT NOT NULL,
                    refs_json TEXT NOT NULL DEFAULT '[]',
                    verdict_json TEXT,
                    diff_blob TEXT,
                    usage_json TEXT,
                    meta_json TEXT NOT NULL DEFAULT '{}',
                    created_at INTEGER NOT NULL
                );
                ",
            )
            .unwrap();
            let now = Utc::now().timestamp();
            conn.execute(
                "INSERT INTO messages (conversation_id, kind, role, content, usage_json, meta_json, created_at)
                 VALUES ('main', 'result', 'Proposer', 'Legacy run', '{\"input_tokens\":1000,\"output_tokens\":200,\"cached_tokens\":400,\"saved_tokens_estimate\":150}', '{\"provider\":\"agy\",\"packet_chars_before\":1600,\"packet_chars_after\":1000}', ?1)",
                params![now],
            )
            .unwrap();
        }

        let store = Store::open(&db_path).unwrap();
        let backfilled = store.query_token_metrics(7, None, None, 80).unwrap();
        assert_eq!(backfilled.totals.runs, 1);
        assert_eq!(backfilled.totals.input_tokens, 1000);
        assert_eq!(backfilled.totals.saved_tokens_estimate, 150);

        // 2. Insert new M4 entries across roles, days, and stages.
        let now = Utc::now().timestamp();
        store
            .insert_token_ledger(&TokenLedgerEntry {
                message_id: Some(10),
                conversation_id: "main".into(),
                role: "Runner".into(),
                provider: "codex".into(),
                model: Some("o3".into()),
                runner_node: "gpu-box".into(),
                session_mode: "continue".into(),
                input_tokens: 4000,
                output_tokens: 500,
                cached_tokens: 2000,
                chars_before: 8000,
                chars_after: 4000,
                saved_tokens_estimate: 1000,
                history_turns_before: 10,
                history_turns_after: 6,
                cache_prefix_hash: Some("hash-abc".into()),
                cache_prefix_reused: false,
                stages: vec![StageMetric {
                    name: "builtin:diff-only-compactor".into(),
                    chars_before: 8000,
                    chars_after: 4000,
                    chars_saved: 4000,
                    duration_ms: 4,
                    external: false,
                    error: None,
                    notes: None,
                }],
                external_plugin_used: true,
                external_plugin_fallback: false,
                cost_equivalent_usd: 0.02,
                saved_cost_equivalent_usd: 0.01,
                created_at: now,
                ..Default::default()
            })
            .unwrap();

        assert_eq!(
            store.last_cache_prefix_hash("main", "runner").unwrap().as_deref(),
            Some("hash-abc")
        );

        store
            .insert_token_ledger(&TokenLedgerEntry {
                message_id: Some(11),
                conversation_id: "exp-2".into(),
                role: "Runner".into(),
                provider: "codex".into(),
                model: Some("o3".into()),
                runner_node: "local".into(),
                session_mode: "continue".into(),
                input_tokens: 2000,
                output_tokens: 300,
                cached_tokens: 1500,
                chars_before: 4000,
                chars_after: 2000,
                saved_tokens_estimate: 500,
                history_turns_before: 6,
                history_turns_after: 6,
                cache_prefix_hash: Some("hash-abc".into()),
                cache_prefix_reused: true,
                stages: vec![StageMetric {
                    name: "builtin:diff-only-compactor".into(),
                    chars_before: 4000,
                    chars_after: 2000,
                    chars_saved: 2000,
                    duration_ms: 2,
                    external: false,
                    error: None,
                    notes: None,
                }],
                external_plugin_used: false,
                external_plugin_fallback: true,
                cost_equivalent_usd: 0.01,
                saved_cost_equivalent_usd: 0.005,
                created_at: now,
                ..Default::default()
            })
            .unwrap();

        let dash = store
            .query_token_metrics(14, None, Some(8000), 80)
            .unwrap();
        assert_eq!(dash.totals.runs, 3);
        assert_eq!(dash.totals.input_tokens, 7000);
        assert_eq!(dash.totals.output_tokens, 1000);
        assert_eq!(dash.totals.cached_tokens, 3900);
        assert_eq!(dash.totals.saved_tokens_estimate, 1650);
        assert_eq!(dash.totals.external_plugin_runs, 1);
        assert_eq!(dash.totals.external_plugin_fallbacks, 1);
        assert!((dash.totals.cache_prefix_stability_pct - 50.0).abs() < 1e-6);
        assert_eq!(dash.totals.today_tokens, 8000);
        assert_eq!(dash.totals.budget_status, "exceeded");
        assert_eq!(dash.by_role.len(), 2);
        assert_eq!(dash.by_role[0].role, "Runner");
        assert_eq!(dash.by_binding.len(), 2);
        assert_eq!(dash.by_binding[0].binding_id, "default");
        assert_eq!(dash.by_stage.len(), 1);
        assert_eq!(dash.by_stage[0].chars_saved, 6000);

        let scoped = store
            .query_token_metrics(14, Some("exp-2"), Some(100_000), 80)
            .unwrap();
        assert_eq!(scoped.totals.runs, 1);
        assert_eq!(scoped.totals.budget_status, "ok");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn aggregates_cold_resume_telemetry_per_binding() {
        let dir = std::env::temp_dir().join(format!(
            "args0-store-cold-resume-test-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("state.db")).unwrap();
        for (bid, count, tokens) in [("a", 1u64, 40_000u64), ("a", 2, 100_000), ("b", 0, 0)] {
            store
                .insert_token_ledger(&TokenLedgerEntry {
                    conversation_id: "main".into(),
                    role: "Coder".into(),
                    provider: "claude-code".into(),
                    binding_id: Some(bid.into()),
                    cold_resume_count: count,
                    cold_resume_est_prefill_tokens: tokens,
                    ..Default::default()
                })
                .unwrap();
        }
        let dash = store.query_token_metrics(0, None, None, 80).unwrap();
        let a = dash.by_binding.iter().find(|b| b.binding_id == "a").unwrap();
        assert_eq!(a.cold_resume_count, 3);
        assert_eq!(a.cold_resume_est_prefill_tokens, 140_000);
        let b = dash.by_binding.iter().find(|b| b.binding_id == "b").unwrap();
        assert_eq!(b.cold_resume_count, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_ledger_records_packs_and_splits_usage_by_pack() {
        let dir = std::env::temp_dir().join(format!(
            "args0-store-packs-test-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("state.db")).unwrap();
        for (packs, output) in [(vec![], 100u64), (vec!["ponytail@2a1fe84".to_string()], 60), (vec![], 50)] {
            store
                .insert_token_ledger(&TokenLedgerEntry {
                    conversation_id: "main".into(),
                    role: "Coder".into(),
                    provider: "agy".into(),
                    output_tokens: output,
                    packs,
                    ..Default::default()
                })
                .unwrap();
        }
        let dash = store.query_token_metrics(0, None, None, 80).unwrap();
        assert_eq!(dash.recent_runs.iter().filter(|r| r.packs == ["ponytail@2a1fe84"]).count(), 1);
        let none = dash.by_pack.iter().find(|p| p.packs.is_empty()).unwrap();
        assert_eq!((none.role.as_str(), none.runs, none.output_tokens), ("Coder", 2, 150));
        let pony = dash.by_pack.iter().find(|p| p.packs == "ponytail@2a1fe84").unwrap();
        assert_eq!((pony.runs, pony.output_tokens), (1, 60));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_m5_provenance_tracks_chains_and_patches_delegated_by() {
        let dir = std::env::temp_dir().join(format!(
            "args0-store-m5-test-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("state.db");

        // 1. Seed a legacy M4 DB without M5 provenance columns.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE conversations (id TEXT PRIMARY KEY, title TEXT NOT NULL, created_at INTEGER NOT NULL);
                INSERT INTO conversations (id, title, created_at) VALUES ('main', 'Main', 1);
                CREATE TABLE messages (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    conversation_id TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    role TEXT,
                    content TEXT NOT NULL,
                    refs_json TEXT NOT NULL DEFAULT '[]',
                    verdict_json TEXT,
                    diff_blob TEXT,
                    usage_json TEXT,
                    meta_json TEXT NOT NULL DEFAULT '{}',
                    created_at INTEGER NOT NULL
                );
                CREATE TABLE token_ledger (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    message_id INTEGER,
                    conversation_id TEXT NOT NULL,
                    role TEXT NOT NULL,
                    provider TEXT NOT NULL,
                    model TEXT,
                    runner_node TEXT NOT NULL DEFAULT 'local',
                    session_mode TEXT NOT NULL,
                    input_tokens INTEGER NOT NULL DEFAULT 0,
                    output_tokens INTEGER NOT NULL DEFAULT 0,
                    cached_tokens INTEGER NOT NULL DEFAULT 0,
                    chars_before INTEGER NOT NULL DEFAULT 0,
                    chars_after INTEGER NOT NULL DEFAULT 0,
                    saved_tokens_estimate INTEGER NOT NULL DEFAULT 0,
                    history_turns_before INTEGER NOT NULL DEFAULT 0,
                    history_turns_after INTEGER NOT NULL DEFAULT 0,
                    cache_prefix_hash TEXT,
                    cache_prefix_reused INTEGER NOT NULL DEFAULT 0,
                    stages_json TEXT NOT NULL DEFAULT '[]',
                    external_plugin_used INTEGER NOT NULL DEFAULT 0,
                    external_plugin_fallback INTEGER NOT NULL DEFAULT 0,
                    cost_equivalent_usd REAL NOT NULL DEFAULT 0.0,
                    saved_cost_equivalent_usd REAL NOT NULL DEFAULT 0.0,
                    created_at INTEGER NOT NULL
                );
                ",
            )
            .unwrap();
        }

        let store = Store::open(&db_path).unwrap();

        let mut child_meta = HashMap::new();
        child_meta.insert("parent_run_id".into(), Value::String("run-parent-1".into()));
        child_meta.insert("delegation_depth".into(), Value::from(2));
        child_meta.insert("chain_id".into(), Value::String("chain-abc".into()));

        let child_msg = store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Referee"),
                "Verified composition gate cleanly.",
                &[],
                None,
                None,
                None,
                &child_meta,
            )
            .unwrap();
        assert_eq!(child_msg.parent_run_id.as_deref(), Some("run-parent-1"));
        assert_eq!(child_msg.delegated_by_message_id, None);
        assert_eq!(child_msg.delegation_depth, 2);

        store
            .insert_token_ledger(&TokenLedgerEntry {
                message_id: Some(child_msg.id),
                conversation_id: "main".into(),
                role: "Referee".into(),
                provider: "claude-code".into(),
                runner_node: "local".into(),
                session_mode: "fresh".into(),
                input_tokens: 1200,
                output_tokens: 300,
                parent_run_id: Some("run-parent-1".into()),
                delegated_by_message_id: None,
                delegation_depth: 2,
                chain_id: Some("chain-abc".into()),
                created_at: Utc::now().timestamp(),
                ..Default::default()
            })
            .unwrap();

        // FTS5 snippet still resolves cleanly at column index 14.
        let hits = store
            .search_filtered(&SearchFilter {
                query: "composition".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].snippet.as_deref().unwrap_or("").contains("composition"));
        assert_eq!(hits[0].message.delegation_depth, 2);

        // Chain usage aggregates runs + tokens accurately.
        let (runs, tokens) = store.chain_usage_totals("chain-abc").unwrap();
        assert_eq!(runs, 1);
        assert_eq!(tokens, 1500);

        // Patching delegated_by_message_id updates both messages and token_ledger.
        let patched = store
            .update_delegated_by_message(child_msg.id, 42)
            .unwrap()
            .unwrap();
        assert_eq!(patched.delegated_by_message_id, Some(42));
        assert_eq!(
            patched.meta.get("delegated_by_message_id").and_then(Value::as_i64),
            Some(42)
        );
        let loaded = store.get_message(child_msg.id).unwrap().unwrap();
        assert_eq!(loaded.delegated_by_message_id, Some(42));

        let dash = store.query_token_metrics(7, None, None, 80).unwrap();
        assert_eq!(dash.recent_runs[0].delegated_by_message_id, Some(42));
        assert_eq!(dash.recent_runs[0].chain_id.as_deref(), Some("chain-abc"));
        assert_eq!(dash.recent_runs[0].delegation_depth, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_and_organizes_conversation_groups() {
        let dir = std::env::temp_dir().join(format!(
            "args0-store-groups-test-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("state.db");

        // 1. Seed a legacy conversations table without `group_name`.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE conversations (id TEXT PRIMARY KEY, title TEXT NOT NULL, created_at INTEGER NOT NULL);
                INSERT INTO conversations (id, title, created_at) VALUES ('main', 'Main Research Stream', 1);
                ",
            )
            .unwrap();
        }

        let store = Store::open(&db_path).unwrap();
        let list = store.list_conversations().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].group_name, None);

        uuid::Uuid::parse_str(&list[0].incarnation).unwrap();
        let reopened = Store::open(&db_path).unwrap();
        assert_eq!(reopened.get_conversation("main").unwrap().unwrap().incarnation, list[0].incarnation);

        // 2. Create threads with and without groups (validating length limit & trimming).
        let c1 = store
            .create_conversation_in_group(None, "Seed Sweep", Some("  Ablations  "))
            .unwrap();
        let c2 = store
            .create_conversation_in_group(None, "Null Shuffle", Some("Ablations"))
            .unwrap();
        assert_eq!(c1.group_name.as_deref(), Some("Ablations"));
        assert_eq!(c2.group_name.as_deref(), Some("Ablations"));

        let too_long = "x".repeat(65);
        assert!(store
            .create_conversation_in_group(None, "Invalid", Some(&too_long))
            .is_err());

        // 3. Rename preserves group_name; setting group_name: Some(None) clears it.
        let renamed = store
            .update_conversation(&c1.id, Some("Seed Sweep v2"), None)
            .unwrap()
            .unwrap();
        assert_eq!(renamed.incarnation, c1.incarnation);
        assert_eq!(renamed.title, "Seed Sweep v2");
        assert_eq!(renamed.group_name.as_deref(), Some("Ablations"));

        let cleared = store
            .update_conversation(&c1.id, None, Some(None))
            .unwrap()
            .unwrap();
        assert_eq!(cleared.title, "Seed Sweep v2");
        assert_eq!(cleared.group_name, None);

        let moved = store
            .update_conversation(&c1.id, None, Some(Some("Ablations")))
            .unwrap()
            .unwrap();
        assert_eq!(moved.group_name.as_deref(), Some("Ablations"));

        // 4. Rename group across all member threads, then ungroup them.
        let count = store
            .rename_conversation_group("Ablations", Some("Phase 2"))
            .unwrap();
        assert_eq!(count, 2);
        assert_eq!(
            store.get_conversation(&c1.id).unwrap().unwrap().group_name.as_deref(),
            Some("Phase 2")
        );
        assert_eq!(
            store.get_conversation(&c2.id).unwrap().unwrap().group_name.as_deref(),
            Some("Phase 2")
        );

        let ungrouped = store.rename_conversation_group("Phase 2", None).unwrap();
        assert_eq!(ungrouped, 2);
        assert_eq!(store.get_conversation(&c1.id).unwrap().unwrap().group_name, None);
        assert_eq!(store.get_conversation(&c2.id).unwrap().unwrap().group_name, None);

        let _ = std::fs::remove_dir_all(&dir);
    }


    #[test]
    fn check_runs_upsert_latest_and_interrupt_recovery() {
        let dir = std::env::temp_dir().join(format!(
            "args0-store-checks-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("state.db");
        let mk = |id: &str, name: &str, status: CheckStatus, created_at: i64| CheckRun {
            id: id.into(),
            worktree: "thread-a".into(),
            name: name.into(),
            cmd: "cargo test".into(),
            required: true,
            tree_sha: Some("abc".into()),
            status,
            exit_code: None,
            created_at,
            started_at: Some(created_at),
            finished_at: None,
            duration_ms: None,
            output: "full log".into(),
            output_truncated: false,
            triggered_by: "user".into(),
            spec_fingerprint: Some("fp1".into()),
            error: None,
            source_run_id: None,
        };
        {
            let store = Store::open(&db_path).unwrap();
            store.upsert_check_run(&mk("r1", "test", CheckStatus::Failed, 10)).unwrap();
            let mut r2 = mk("r2", "test", CheckStatus::Running, 20);
            store.upsert_check_run(&r2).unwrap();
            store.upsert_check_run(&mk("r3", "build", CheckStatus::Queued, 15)).unwrap();
            let mut other = mk("r4", "test", CheckStatus::Passed, 30);
            other.worktree = "thread-b".into();
            store.upsert_check_run(&other).unwrap();

            let latest = store.latest_check_runs("thread-a").unwrap();
            assert_eq!(latest.len(), 2);
            assert_eq!(latest[0].name, "build");
            assert_eq!(latest[1].id, "r2");
            assert!(latest[1].output.is_empty());

            r2.status = CheckStatus::Passed;
            r2.exit_code = Some(0);
            r2.duration_ms = Some(1234);
            r2.finished_at = Some(25);
            store.upsert_check_run(&r2).unwrap();
            let got = store.get_check_run("r2").unwrap().unwrap();
            assert_eq!(got.status, CheckStatus::Passed);
            assert_eq!(got.exit_code, Some(0));
            assert_eq!(got.duration_ms, Some(1234));
            assert_eq!(got.output, "full log");

            // Opening a second connection while runs are active leaves them alone.
            let second = Store::open(&db_path).unwrap();
            assert_eq!(second.get_check_run("r3").unwrap().unwrap().status, CheckStatus::Queued);
            drop(second);

            let hist = store.list_check_runs("thread-a", Some("test"), 10).unwrap();
            assert_eq!(hist.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["r2", "r1"]);
            assert!(store.get_check_run("missing").unwrap().is_none());
        }

        // A secondary open (e.g. `args0 backup` while the hub runs) must not touch live runs.
        let store = Store::open(&db_path).unwrap();
        let r3 = store.get_check_run("r3").unwrap().unwrap();
        assert_eq!(r3.status, CheckStatus::Queued);
        assert_eq!(r3.spec_fingerprint.as_deref(), Some("fp1"));

        // Hub startup recovery fails the still-queued run; terminal runs untouched.
        assert_eq!(store.fail_interrupted_check_runs().unwrap(), 1);
        let r3 = store.get_check_run("r3").unwrap().unwrap();
        assert_eq!(r3.status, CheckStatus::Error);
        assert!(r3.error.unwrap().contains("interrupted"));
        assert_eq!(store.get_check_run("r2").unwrap().unwrap().status, CheckStatus::Passed);
        let row = JobFollowupRow {
            run_id: "j1".into(),
            conversation_id: "c1".into(),
            conversation_incarnation: "inc-1".into(),
            role: "Coder".into(),
            binding_id: Some("b1".into()),
            scratch_slug: Some("scratch-c1-coder".into()),
            scratch_generation: Some(2),
            created_at: 7,
        };
        store.insert_job_followup(&row).unwrap();
        store
            .insert_job_followup(&JobFollowupRow { run_id: "j2".into(), binding_id: None, ..row.clone() })
            .unwrap();
        store.delete_job_followups(&["j2".to_string()]).unwrap();
        assert_eq!(store.take_job_followups().unwrap(), vec![row]);
        assert!(store.take_job_followups().unwrap().is_empty());
        assert_eq!(store.delete_check_runs_for_worktree("thread-a").unwrap(), 3);
        assert!(store.latest_check_runs("thread-a").unwrap().is_empty());
        assert_eq!(store.latest_check_runs("thread-b").unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn query_token_metrics_aggregates_session_hygiene_from_result_meta() {
        let dir = std::env::temp_dir().join(format!(
            "args0-hygiene-db-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("state.db")).unwrap();

        let mut meta1 = HashMap::new();
        meta1.insert("session_rotation_reason".into(), serde_json::json!("cold-cache-ttl"));
        meta1.insert("estimated_uncached_prefill_avoided".into(), serde_json::json!(65_000));
        meta1.insert("thinking_scale_reason".into(), serde_json::json!("check-retry"));
        store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "fixed",
                &[],
                None,
                None,
                None,
                &meta1,
            )
            .unwrap();

        let mut meta2 = HashMap::new();
        meta2.insert("session_rotation_reason".into(), serde_json::json!("context-ceiling"));
        meta2.insert("estimated_uncached_prefill_avoided".into(), serde_json::json!(110_000));
        meta2.insert("circuit_breaker_reason".into(), serde_json::json!("token ceiling"));
        store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "stopped",
                &[],
                None,
                None,
                None,
                &meta2,
            )
            .unwrap();

        let dash = store.query_token_metrics(14, Some("main"), None, 80).unwrap();
        assert_eq!(dash.hygiene.cold_cache_rotations, 1);
        assert_eq!(dash.hygiene.context_ceiling_rotations, 1);
        assert_eq!(dash.hygiene.estimated_uncached_prefill_avoided, 175_000);
        assert_eq!(dash.hygiene.circuit_breaker_hits, 1);
        assert_eq!(dash.hygiene.thinking_step_downs, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_thread_author_families_tracks_diffs_and_stops_at_passing_verdict() {
        use args0_core::models::{Verdict, VerdictKind};

        let dir = std::env::temp_dir().join(format!(
            "args0-store-author-fam-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("state.db")).unwrap();

        // Older worker diff (openai) before a passing reviewer verdict -> should be ignored.
        let mut old_meta = HashMap::new();
        old_meta.insert("provider".into(), serde_json::json!("codex"));
        store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "old",
                &[],
                None,
                Some("blob-old"),
                None,
                &old_meta,
            )
            .unwrap();

        let passing = Verdict {
            verdict: VerdictKind::Approve,
            schema: None,
            null_test: String::new(),
            null_result: String::new(),
            evidence: String::new(),
            reasoning: String::new(),
            summary: "ok".into(),
            checks_run: Vec::new(),
            findings: Vec::new(),
            risks: String::new(),
        };
        store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Reviewer"),
                "approved",
                &[],
                Some(&passing),
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();

        // Worker diff with inferred claude family via agy model.
        let mut m1 = HashMap::new();
        m1.insert("provider".into(), serde_json::json!("agy"));
        m1.insert("model".into(), serde_json::json!("claude-sonnet-4-5"));
        store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "impl 1",
                &[],
                None,
                Some("blob-1"),
                None,
                &m1,
            )
            .unwrap();

        // Worker result WITHOUT diff_blob -> skipped.
        let mut m_nodiff = HashMap::new();
        m_nodiff.insert("family".into(), serde_json::json!("openai"));
        store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "thought only",
                &[],
                None,
                None,
                None,
                &m_nodiff,
            )
            .unwrap();

        // Reviewer result WITH diff_blob -> skipped.
        let mut m_rev = HashMap::new();
        m_rev.insert("family".into(), serde_json::json!("openai"));
        store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Reviewer"),
                "review note",
                &[],
                None,
                Some("blob-rev"),
                None,
                &m_rev,
            )
            .unwrap();

        // Most recent worker diff with explicit family.
        let mut m2 = HashMap::new();
        m2.insert("family".into(), serde_json::json!("Gemini"));
        store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "impl 2",
                &[],
                None,
                Some("blob-2"),
                None,
                &m2,
            )
            .unwrap();

        let fams = store
            .recent_thread_author_families("main", &["Reviewer".into()], 10)
            .unwrap();
        assert_eq!(fams, vec!["gemini".to_string(), "claude".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn insert_offload_test_result(
        store: &Store,
        conv_id: &str,
        role_class: &str,
        cold: Option<bool>,
        calls: Vec<serde_json::Value>,
        token_cost: Option<(i64, f64)>,
    ) -> i64 {
        let mut obs = serde_json::json!({ "role_class": role_class });
        if let Some(c) = cold {
            obs["cold"] = serde_json::json!(c);
        }
        let mut meta = HashMap::new();
        meta.insert("tool_calls".into(), serde_json::json!(calls));
        meta.insert("entry_point_observation".into(), obs);
        let msg = store
            .insert_message(
                conv_id,
                MessageKind::Result,
                Some("Coder"),
                "done",
                &[],
                None,
                None,
                None,
                &meta,
            )
            .unwrap();
        if let Some((input_tokens, cost_usd)) = token_cost {
            store
                .insert_token_ledger(&TokenLedgerEntry {
                    message_id: Some(msg.id),
                    conversation_id: conv_id.into(),
                    role: "Coder".into(),
                    provider: "anthropic".into(),
                    model: Some("claude".into()),
                    runner_node: "local".into(),
                    session_mode: "fresh".into(),
                    input_tokens: input_tokens.try_into().unwrap(),
                    output_tokens: 100,
                    cost_equivalent_usd: cost_usd,
                    created_at: msg.created_at,
                    ..Default::default()
                })
                .unwrap();
        }
        msg.id
    }

    #[test]
    fn offload_watermark_idempotency_and_incremental() {
        let dir = std::env::temp_dir().join(format!("args0-offload-wm-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.db")).unwrap();
        let calls = vec![
            serde_json::json!({"kind": "execute", "status": "completed", "input": {"cmd": "rg foo src/"}}),
            serde_json::json!({"kind": "read", "status": "completed", "input": {"path": "a.rs", "StartLine": 1, "EndLine": 5}}),
        ];
        let id1 = insert_offload_test_result(&store, "main", "worker", Some(true), calls.clone(), Some((1000, 0.05)));

        assert_eq!(store.refresh_offload_patterns("proj-1").unwrap(), 1);
        assert_eq!(store.offload_watermark("proj-1").unwrap(), Some(id1));
        let first = store.top_offload_opportunities("proj-1", 20).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].occurrences, 1);

        // Running again changes nothing
        assert_eq!(store.refresh_offload_patterns("proj-1").unwrap(), 0);
        assert_eq!(store.top_offload_opportunities("proj-1", 20).unwrap(), first);

        // New result after watermark is added once
        let id2 = insert_offload_test_result(&store, "main", "worker", Some(true), calls, Some((2000, 0.15)));
        assert_eq!(store.refresh_offload_patterns("proj-1").unwrap(), 1);
        assert_eq!(store.offload_watermark("proj-1").unwrap(), Some(id2));
        let second = store.top_offload_opportunities("proj-1", 20).unwrap();
        assert_eq!(second[0].occurrences, 2);
        assert_eq!(second[0].results, 2);
        assert_eq!(second[0].avg_input_tokens, Some(1500.0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offload_interrupted_refresh_rolls_back_cleanly() {
        let dir = std::env::temp_dir().join(format!("args0-offload-crash-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.db")).unwrap();
        let calls = vec![
            serde_json::json!({"kind": "execute", "status": "completed", "input": {"cmd": "git status"}}),
            serde_json::json!({"kind": "execute", "status": "completed", "input": {"cmd": "git diff"}}),
        ];
        insert_offload_test_result(&store, "main", "worker", Some(false), calls, None);

        let err = store
            .refresh_offload_patterns_with_hook("proj-1", || anyhow::bail!("simulated crash"))
            .unwrap_err();
        assert!(err.to_string().contains("simulated crash"));
        assert_eq!(store.offload_watermark("proj-1").unwrap(), None);
        assert!(store.top_offload_opportunities("proj-1", 20).unwrap().is_empty());

        // Rerun succeeds and counts exactly once
        assert_eq!(store.refresh_offload_patterns("proj-1").unwrap(), 1);
        let rows = store.top_offload_opportunities("proj-1", 20).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].occurrences, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offload_concurrent_refresh_never_double_counts() {
        let dir = std::env::temp_dir().join(format!("args0-offload-conc-{}", uuid::Uuid::new_v4()));
        let store = std::sync::Arc::new(Store::open(dir.join("state.db")).unwrap());
        let calls = vec![
            serde_json::json!({"kind": "execute", "status": "completed", "input": {"cmd": "rg a b"}}),
            serde_json::json!({"kind": "read", "status": "completed", "input": {"path": "a.rs", "StartLine": 1, "EndLine": 3}}),
        ];
        for _ in 0..10 {
            insert_offload_test_result(&store, "main", "worker", Some(true), calls.clone(), None);
        }

        let mut handles = Vec::new();
        for _ in 0..4 {
            let s = store.clone();
            handles.push(std::thread::spawn(move || s.refresh_offload_patterns("proj-1").unwrap()));
        }
        let total: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(total, 10);
        let rows = store.top_offload_opportunities("proj-1", 20).unwrap();
        assert_eq!(rows[0].occurrences, 10);
        assert_eq!(rows[0].results, 10);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offload_missing_token_data_and_deleted_telemetry_ignored() {
        let dir = std::env::temp_dir().join(format!("args0-offload-cost-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.db")).unwrap();
        let calls = vec![
            serde_json::json!({"kind": "execute", "status": "completed", "input": {"cmd": "rg foo"}}),
            serde_json::json!({"kind": "read", "status": "completed", "input": {"path": "a.rs", "StartLine": 1, "EndLine": 3}}),
        ];

        // 1 result without token_ledger row
        insert_offload_test_result(&store, "main", "worker", Some(true), calls.clone(), None);
        assert_eq!(store.refresh_offload_patterns("proj-1").unwrap(), 1);
        let rows = store.top_offload_opportunities("proj-1", 20).unwrap();
        assert_eq!(rows[0].cost_known_results, 0);
        assert_eq!(rows[0].cost_coverage, 0.0);
        assert_eq!(rows[0].avg_input_tokens, None);
        assert_eq!(rows[0].avg_cost_usd, None);

        // Insert a row directly into deleted_result_telemetry — must NEVER be read or counted
        {
            let conn = store.conn.lock().unwrap();
            let meta = serde_json::json!({
                "tool_calls": calls,
                "entry_point_observation": { "role_class": "worker", "cold": true }
            });
            conn.execute(
                "INSERT INTO deleted_result_telemetry (message_id, conversation_id, role, meta_json, created_at)
                 VALUES (999999, 'deleted-conv', 'Coder', ?1, 100)",
                params![meta.to_string()],
            )
            .unwrap();
        }
        assert_eq!(store.refresh_offload_patterns("proj-1").unwrap(), 0);
        let rows_after = store.top_offload_opportunities("proj-1", 20).unwrap();
        assert_eq!(rows_after[0].occurrences, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offload_ranking_ties_and_allowlist_mapping_exact() {
        let dir = std::env::temp_dir().join(format!("args0-offload-rank-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.db")).unwrap();

        // 3-op sequence: avoidable = 2 * 1 = 2
        let three_op = vec![
            serde_json::json!({"kind": "execute", "status": "completed", "input": {"cmd": "git status"}}),
            serde_json::json!({"kind": "execute", "status": "completed", "input": {"cmd": "git diff"}}),
            serde_json::json!({"kind": "read", "status": "completed", "input": {"path": "a.rs", "StartLine": 1, "EndLine": 5}}),
        ];
        insert_offload_test_result(&store, "main", "worker", Some(true), three_op, None);

        // 2-op sequence search>range_read x 2 => avoidable = 1 * 2 = 2, newer last_seen
        let two_op = vec![
            serde_json::json!({"kind": "execute", "status": "completed", "input": {"cmd": "rg x"}}),
            serde_json::json!({"kind": "read", "status": "completed", "input": {"path": "a.rs", "StartLine": 1, "EndLine": 5}}),
        ];
        insert_offload_test_result(&store, "main", "worker", Some(true), two_op.clone(), None);
        insert_offload_test_result(&store, "main", "worker", Some(true), two_op, None);

        store.refresh_offload_patterns("proj-1").unwrap();
        let rows = store.top_offload_opportunities("proj-1", 20).unwrap();
        assert!(!rows.is_empty());

        // Verify allowlist mappings
        assert_eq!(
            args0_core::offload::candidate_replacement("search>range_read"),
            "context_lookup read/references (P3)"
        );
        assert_eq!(
            args0_core::offload::candidate_replacement("status>diff"),
            "live diff prepack"
        );
        assert_eq!(
            args0_core::offload::candidate_replacement("diff>range_read"),
            "reviewer prepack + context_lookup"
        );
        assert_eq!(
            args0_core::offload::candidate_replacement("range_read>edit>range_read"),
            "evidence reuse (P4)"
        );
        assert_eq!(
            args0_core::offload::candidate_replacement("status>diff>range_read"),
            "proposal only"
        );

        // Check deterministic sort order: avoidable desc, then last_seen desc, then sequence asc
        for pair in rows.windows(2) {
            let a = &pair[0];
            let b = &pair[1];
            assert!(
                a.estimated_avoidable_calls > b.estimated_avoidable_calls
                    || (a.estimated_avoidable_calls == b.estimated_avoidable_calls
                        && (a.last_seen > b.last_seen
                            || (a.last_seen == b.last_seen && a.sequence <= b.sequence)))
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod check_run_migration_tests {
    use super::*;

    #[test]
    fn adds_spec_fingerprint_column_to_pre_fingerprint_table() {
        let dir = std::env::temp_dir().join(format!(
            "args0-store-chkmig-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("state.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE check_runs (
                    id TEXT PRIMARY KEY, worktree TEXT NOT NULL, name TEXT NOT NULL, cmd TEXT NOT NULL,
                    required INTEGER NOT NULL DEFAULT 1, tree_sha TEXT, status TEXT NOT NULL,
                    exit_code INTEGER, created_at INTEGER NOT NULL, started_at INTEGER,
                    finished_at INTEGER, duration_ms INTEGER, output TEXT NOT NULL DEFAULT '',
                    output_truncated INTEGER NOT NULL DEFAULT 0, triggered_by TEXT NOT NULL DEFAULT '',
                    error TEXT
                 );
                 INSERT INTO check_runs (id, worktree, name, cmd, status, created_at)
                 VALUES ('old', 'thread-a', 'test', 'x', 'passed', 1);",
            )
            .unwrap();
        }
        let store = Store::open(&db_path).unwrap();
        let old = store.get_check_run("old").unwrap().unwrap();
        assert_eq!(old.status, CheckStatus::Passed);
        assert!(old.spec_fingerprint.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn query_token_metrics_aggregates_session_hygiene_from_result_meta() {
        let dir = std::env::temp_dir().join(format!(
            "args0-hygiene-db-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("state.db")).unwrap();

        let mut meta1 = HashMap::new();
        meta1.insert("session_rotation_reason".into(), serde_json::json!("cold-cache-ttl"));
        meta1.insert("estimated_uncached_prefill_avoided".into(), serde_json::json!(65_000));
        meta1.insert("thinking_scale_reason".into(), serde_json::json!("check-retry"));
        store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "fixed",
                &[],
                None,
                None,
                None,
                &meta1,
            )
            .unwrap();

        let mut meta2 = HashMap::new();
        meta2.insert("session_rotation_reason".into(), serde_json::json!("context-ceiling"));
        meta2.insert("estimated_uncached_prefill_avoided".into(), serde_json::json!(110_000));
        meta2.insert("circuit_breaker_reason".into(), serde_json::json!("token ceiling"));
        store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "stopped",
                &[],
                None,
                None,
                None,
                &meta2,
            )
            .unwrap();

        let dash = store.query_token_metrics(14, Some("main"), None, 80).unwrap();
        assert_eq!(dash.hygiene.cold_cache_rotations, 1);
        assert_eq!(dash.hygiene.context_ceiling_rotations, 1);
        assert_eq!(dash.hygiene.estimated_uncached_prefill_avoided, 175_000);
        assert_eq!(dash.hygiene.circuit_breaker_hits, 1);
        assert_eq!(dash.hygiene.thinking_step_downs, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_thread_author_families_tracks_diffs_and_stops_at_passing_verdict() {
        use args0_core::models::{Verdict, VerdictKind};

        let dir = std::env::temp_dir().join(format!(
            "args0-store-author-fam-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("state.db")).unwrap();

        // Older worker diff (openai) before a passing reviewer verdict -> should be ignored.
        let mut old_meta = HashMap::new();
        old_meta.insert("provider".into(), serde_json::json!("codex"));
        store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "old",
                &[],
                None,
                Some("blob-old"),
                None,
                &old_meta,
            )
            .unwrap();

        let passing = Verdict {
            verdict: VerdictKind::Approve,
            schema: None,
            null_test: String::new(),
            null_result: String::new(),
            evidence: String::new(),
            reasoning: String::new(),
            summary: "ok".into(),
            checks_run: Vec::new(),
            findings: Vec::new(),
            risks: String::new(),
        };
        store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Reviewer"),
                "approved",
                &[],
                Some(&passing),
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();

        // Worker diff with inferred claude family via agy model.
        let mut m1 = HashMap::new();
        m1.insert("provider".into(), serde_json::json!("agy"));
        m1.insert("model".into(), serde_json::json!("claude-sonnet-4-5"));
        store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "impl 1",
                &[],
                None,
                Some("blob-1"),
                None,
                &m1,
            )
            .unwrap();

        // Worker result WITHOUT diff_blob -> skipped.
        let mut m_nodiff = HashMap::new();
        m_nodiff.insert("family".into(), serde_json::json!("openai"));
        store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "thought only",
                &[],
                None,
                None,
                None,
                &m_nodiff,
            )
            .unwrap();

        // Reviewer result WITH diff_blob -> skipped.
        let mut m_rev = HashMap::new();
        m_rev.insert("family".into(), serde_json::json!("openai"));
        store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Reviewer"),
                "review note",
                &[],
                None,
                Some("blob-rev"),
                None,
                &m_rev,
            )
            .unwrap();

        // Most recent worker diff with explicit family.
        let mut m2 = HashMap::new();
        m2.insert("family".into(), serde_json::json!("Gemini"));
        store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "impl 2",
                &[],
                None,
                Some("blob-2"),
                None,
                &m2,
            )
            .unwrap();

        let fams = store
            .recent_thread_author_families("main", &["Reviewer".into()], 10)
            .unwrap();
        assert_eq!(fams, vec!["gemini".to_string(), "claude".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn entry_point_cohorts_compute_conversations_and_p50_p95() {
        let dir = std::env::temp_dir().join(format!("args0-p6-cohorts-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.db")).unwrap();
        let c1 = store.create_conversation(None, "Conv 1").unwrap();
        let c2 = store.create_conversation(None, "Conv 2").unwrap();

        for (conv_id, acq_ms) in [
            (&c1.id, 10.0),
            (&c1.id, 20.0),
            (&c2.id, 30.0),
            (&c2.id, 100.0),
        ] {
            let obs = serde_json::json!({
                "version": 1,
                "arm": "active",
                "experiment_id": "exp-lat",
                "exposure": "shown",
                "role_class": "worker",
                "cold": true,
                "candidate_mode": "turn0_index",
                "acquisition_ms": acq_ms,
                "outcome": {
                    "target_basis": "turn_diff",
                    "eligible_target_count": 1,
                    "recall_at_5": 1.0,
                    "precision_at_5": 0.2,
                    "navigation_calls": 2,
                    "total_calls": 3,
                    "calls_before_edit": 1
                }
            });
            let meta = HashMap::from([("entry_point_observation".into(), obs)]);
            store
                .insert_message(conv_id, MessageKind::Result, Some("Coder"), "ok", &[], None, None, None, &meta)
                .unwrap();
        }

        let accuracy = store.query_entry_point_accuracy().unwrap();
        assert_eq!(accuracy.cohorts.len(), 1);
        let row = &accuracy.cohorts[0];
        assert_eq!(row.turns, 4);
        assert_eq!(row.conversations, 2);
        // sorted values: [10, 20, 30, 100] -> p50 = 25.0, p95 = 30 + 0.85 * 70 = 89.5
        assert_eq!(row.p50_acquisition_ms, Some(25.0));
        assert!((row.p95_acquisition_ms.unwrap() - 89.5).abs() < 1e-6);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn entry_point_promotion_report_and_review_dispositions_roundtrip() {
        let dir = std::env::temp_dir().join(format!("args0-p6-promo-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.db")).unwrap();
        let c1 = store.create_conversation(None, "C1").unwrap();
        let c2 = store.create_conversation(None, "C2").unwrap();

        for (conv_id, arm, nav, tok) in [
            (&c1.id, "control", 10, 1000),
            (&c2.id, "control", 10, 1000),
            (&c1.id, "active", 5, 500),
            (&c2.id, "active", 5, 500),
        ] {
            let obs = serde_json::json!({
                "version": 1,
                "arm": arm,
                "experiment_id": "exp-promo",
                "exposure": arm,
                "role_class": "worker",
                "cold": true,
                "candidate_mode": "turn0_index",
                "acquisition_ms": 15.0,
                "outcome": {
                    "target_basis": "turn_diff",
                    "eligible_target_count": 1,
                    "recall_at_5": 0.8,
                    "navigation_calls": nav,
                    "total_calls": nav + 1,
                    "verified_outcome": true,
                    "first_check_passed": true,
                    "rework_turns": 0
                }
            });
            let meta = HashMap::from([("entry_point_observation".into(), obs)]);
            let msg = store
                .insert_message(conv_id, MessageKind::Result, Some("Coder"), "done", &[], None, None, None, &meta)
                .unwrap();
            store
                .insert_token_ledger(&TokenLedgerEntry {
                    message_id: Some(msg.id),
                    conversation_id: conv_id.into(),
                    role: "Coder".into(),
                    provider: "anthropic".into(),
                    model: Some("claude-sonnet".into()),
                    runner_node: "local".into(),
                    session_mode: "cold".into(),
                    input_tokens: tok,
                    cost_equivalent_usd: 0.01,
                    created_at: msg.created_at,
                    ..Default::default()
                })
                .unwrap();
        }

        let report = store.entry_point_promotion_report(None, None).unwrap();
        assert_eq!(
            report.overall_verdict,
            args0_core::eval_promotion::PromotionVerdict::Hold
        );
        assert_eq!(report.comparisons.len(), 1);
        let cmp = &report.comparisons[0];
        assert_eq!(cmp.experiment_id, "exp-promo");
        assert_eq!(cmp.active.conversations, 2);
        assert_eq!(cmp.control.conversations, 2);
        assert!((cmp.nav_call_reduction_pct.unwrap() - 50.0).abs() < 1e-6);
        assert!((cmp.token_reduction_pct.unwrap() - 50.0).abs() < 1e-6);
        assert_eq!(cmp.goals.nav_calls_goal_met, Some(true));
        assert_eq!(cmp.goals.tokens_goal_met, Some(true));

        let scoped = store.entry_point_promotion_report(None, Some(&c1.id)).unwrap();
        assert_eq!(scoped.comparisons[0].active.conversations, 1);

        // Review dispositions persistence
        let d1 = store
            .record_review_disposition(
                &c1.id,
                Some(42),
                "Reviewer",
                "correctness",
                &["DEF-1".into(), "DEF-2".into()],
                1,
            )
            .unwrap();
        let _d2 = store
            .record_review_disposition(&c2.id, None, "Critic", "impact", &[], 0)
            .unwrap();

        let all = store.list_review_dispositions(None).unwrap();
        assert_eq!(all.len(), 2);
        let c1_only = store.list_review_dispositions(Some(&c1.id)).unwrap();
        assert_eq!(c1_only.len(), 1);
        assert_eq!(c1_only[0], d1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scratchpad_items_crud_and_ordering() {
        let dir = std::env::temp_dir().join(format!("args0-store-sp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("test.db")).unwrap();

        assert!(store.list_scratchpad_items().unwrap().is_empty());
        assert!(store.create_scratchpad_item("   ").is_err());

        let first = store.create_scratchpad_item("  fix sidebar scroll  ").unwrap();
        assert_eq!(first.text, "fix sidebar scroll");
        assert!(!first.done);

        let second = store.create_scratchpad_item("add keyboard shortcut").unwrap();

        // Newest open item first (rowid DESC tiebreaker for same-second inserts).
        let items = store.list_scratchpad_items().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, second.id);
        assert_eq!(items[1].id, first.id);

        // Mark second as done -> moves below open items.
        let updated = store
            .update_scratchpad_item(&second.id, Some("add shortcut for notes"), Some(true))
            .unwrap()
            .unwrap();
        assert_eq!(updated.text, "add shortcut for notes");
        assert!(updated.done);

        let items = store.list_scratchpad_items().unwrap();
        assert_eq!(items[0].id, first.id);
        assert_eq!(items[1].id, second.id);

        // Empty text update rejected; missing id returns None.
        assert!(store.update_scratchpad_item(&first.id, Some("  "), None).is_err());
        assert!(store.update_scratchpad_item("missing", None, Some(true)).unwrap().is_none());

        // Clear done removes only completed items.
        let cleared = store.clear_done_scratchpad_items().unwrap();
        assert_eq!(cleared, 1);
        let items = store.list_scratchpad_items().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, first.id);

        // Delete remaining item.
        assert!(store.delete_scratchpad_item(&first.id).unwrap());
        assert!(!store.delete_scratchpad_item(&first.id).unwrap());
        assert!(store.list_scratchpad_items().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn message_pin_roundtrip_and_ordering() {
        let dir = std::env::temp_dir().join(format!("args0-store-pin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("test.db")).unwrap();

        let conv1 = store.create_conversation(Some("conv-1"), "One").unwrap();
        let conv2 = store.create_conversation(Some("conv-2"), "Two").unwrap();
        let m1 = store
            .insert_message(
                &conv1.id,
                MessageKind::Result,
                Some("Coder"),
                "first",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let m2 = store
            .insert_message(
                &conv1.id,
                MessageKind::Result,
                Some("Coder"),
                "second",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let m3 = store
            .insert_message(
                &conv2.id,
                MessageKind::Result,
                Some("Coder"),
                "other",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();

        assert!(store.set_message_pinned(999_999, true).unwrap().is_none());

        let p1 = store.set_message_pinned(m1.id, true).unwrap().unwrap();
        let p1_ts = p1.meta.get("pinned_at").and_then(Value::as_i64).unwrap();
        let p2 = store.set_message_pinned(m2.id, true).unwrap().unwrap();
        let p2_ts = p2.meta.get("pinned_at").and_then(Value::as_i64).unwrap();
        let _p3 = store.set_message_pinned(m3.id, true).unwrap().unwrap();

        let c1_pinned = store.list_pinned_messages(Some(&conv1.id), 50).unwrap();
        assert_eq!(c1_pinned.len(), 2);
        assert_eq!(c1_pinned[0].id, m2.id);
        assert_eq!(c1_pinned[1].id, m1.id);
        assert!(p2_ts >= p1_ts);

        let all_pinned = store.list_pinned_messages(None, 50).unwrap();
        assert_eq!(all_pinned.len(), 3);

        // Re-pinning preserves original pinned_at
        let p1_again = store.set_message_pinned(m1.id, true).unwrap().unwrap();
        assert_eq!(
            p1_again.meta.get("pinned_at").and_then(Value::as_i64),
            Some(p1_ts)
        );

        // Unpin removes pinned_at and excludes from list
        let unpinned = store.set_message_pinned(m2.id, false).unwrap().unwrap();
        assert!(!unpinned.meta.contains_key("pinned_at"));
        let c1_after = store.list_pinned_messages(Some(&conv1.id), 50).unwrap();
        assert_eq!(c1_after.len(), 1);
        assert_eq!(c1_after[0].id, m1.id);

        let _ = std::fs::remove_dir_all(&dir);
    }

}
