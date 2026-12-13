use anyhow::{Context, Result};
use args0_core::models::{Conversation, Message, MessageKind, TokenUsage, Turn, Verdict};
use chrono::Utc;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedAgentSession {
    pub conversation_id: String,
    pub role: String,
    pub provider: String,
    pub acp_session_id: String,
    pub worktree_path: String,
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
                created_at INTEGER NOT NULL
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
                created_at INTEGER NOT NULL
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                content,
                role,
                kind,
                content='messages',
                content_rowid='id'
            );

            CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
                INSERT INTO messages_fts(rowid, content, role, kind)
                VALUES (new.id, new.content, coalesce(new.role, ''), new.kind);
            END;

            CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
                INSERT INTO messages_fts(messages_fts, rowid, content, role, kind)
                VALUES ('delete', old.id, old.content, coalesce(old.role, ''), old.kind);
            END;

            CREATE TABLE IF NOT EXISTS agent_sessions (
                conversation_id TEXT NOT NULL,
                role TEXT NOT NULL,
                provider TEXT NOT NULL,
                acp_session_id TEXT NOT NULL,
                worktree_path TEXT NOT NULL,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (conversation_id, role)
            );
            ",
        )?;

        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path,
        };
        store.ensure_default_conversation()?;
        Ok(store)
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
                "INSERT INTO conversations (id, title, created_at) VALUES (?1, ?2, ?3)",
                params!["main", "Main Research Stream", Utc::now().timestamp()],
            )?;
        }
        Ok(())
    }

    pub fn list_conversations(&self) -> Result<Vec<Conversation>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, created_at FROM conversations ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Conversation {
                id: r.get(0)?,
                title: r.get(1)?,
                created_at: r.get(2)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(Into::into)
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
        let now = Utc::now().timestamp();
        let kind_str = serde_json::to_value(&kind)?
            .as_str()
            .unwrap_or("note")
            .to_string();
        let refs_json = serde_json::to_string(refs)?;
        let verdict_json = verdict.map(serde_json::to_string).transpose()?;
        let usage_json = usage.map(serde_json::to_string).transpose()?;
        let meta_json = serde_json::to_string(meta)?;

        conn.execute(
            "INSERT INTO messages (conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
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
                now
            ],
        )?;
        let id = conn.last_insert_rowid();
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
            created_at: now,
        })
    }

    pub fn get_message(&self, id: i64) -> Result<Option<Message>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at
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
            "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at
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
                "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at
                 FROM messages WHERE conversation_id = ?1 ORDER BY id DESC LIMIT ?2",
            )?;
            let mut items: Vec<Message> = stmt
                .query_map(params![cid, limit as i64], row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            items.reverse();
            Ok(items)
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at
                 FROM messages ORDER BY id DESC LIMIT ?1",
            )?;
            let mut items: Vec<Message> = stmt
                .query_map(params![limit as i64], row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            items.reverse();
            Ok(items)
        }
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
                "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at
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
                "SELECT id, conversation_id, kind, role, content, refs_json, verdict_json, diff_blob, usage_json, meta_json, created_at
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
        let role_key = session.role.to_ascii_lowercase();
        conn.execute(
            "INSERT INTO agent_sessions (conversation_id, role, provider, acp_session_id, worktree_path, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(conversation_id, role) DO UPDATE SET
                 provider = excluded.provider,
                 acp_session_id = excluded.acp_session_id,
                 worktree_path = excluded.worktree_path,
                 updated_at = excluded.updated_at",
            params![
                session.conversation_id,
                role_key,
                session.provider,
                session.acp_session_id,
                session.worktree_path,
                session.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_agent_session(
        &self,
        conversation_id: &str,
        role: &str,
    ) -> Result<Option<SavedAgentSession>> {
        let conn = self.conn.lock().unwrap();
        let role_key = role.to_ascii_lowercase();
        let mut stmt = conn.prepare(
            "SELECT conversation_id, role, provider, acp_session_id, worktree_path, updated_at
             FROM agent_sessions
             WHERE conversation_id = ?1 AND role = ?2",
        )?;
        match stmt.query_row(params![conversation_id, role_key], |r| {
            Ok(SavedAgentSession {
                conversation_id: r.get(0)?,
                role: r.get(1)?,
                provider: r.get(2)?,
                acp_session_id: r.get(3)?,
                worktree_path: r.get(4)?,
                updated_at: r.get(5)?,
            })
        }) {
            Ok(s) => Ok(Some(s)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn delete_agent_session(&self, conversation_id: &str, role: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let role_key = role.to_ascii_lowercase();
        conn.execute(
            "DELETE FROM agent_sessions WHERE conversation_id = ?1 AND role = ?2",
            params![conversation_id, role_key],
        )?;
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

    /// Full-text search across all research messages/records/verdicts via FTS5.
    pub fn search_messages(&self, query: &str, limit: usize) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT m.id, m.conversation_id, m.kind, m.role, m.content, m.refs_json, m.verdict_json, m.diff_blob, m.usage_json, m.meta_json, m.created_at
             FROM messages_fts f
             JOIN messages m ON m.id = f.rowid
             WHERE messages_fts MATCH ?1
             ORDER BY bm25(messages_fts)
             LIMIT ?2",
        )?;
        let items = stmt
            .query_map(params![query, limit as i64], row_to_message)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(items)
    }

    /// Hot, WAL-safe snapshot backup using SQLite `VACUUM INTO` + zstd compression.
    pub fn backup_compressed(&self, target_dir: &Path) -> Result<PathBuf> {
        std::fs::create_dir_all(target_dir)?;
        let ts = Utc::now().format("%Y%m%d-%H%M%S");
        let tmp_sqlite = target_dir.join(format!("args0-state-{ts}.sqlite.tmp"));
        let final_zst = target_dir.join(format!("args0-state-{ts}.sqlite.zst"));

        {
            let conn = self.conn.lock().unwrap();
            let escaped = tmp_sqlite.to_string_lossy().replace('\'', "''");
            conn.execute_batch(&format!("VACUUM INTO '{escaped}';"))?;
        }

        let raw = std::fs::read(&tmp_sqlite)?;
        let compressed = zstd::encode_all(raw.as_slice(), 3)?;
        std::fs::write(&final_zst, compressed)?;
        let _ = std::fs::remove_file(&tmp_sqlite);
        Ok(final_zst)
    }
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
            provider: "codex".into(),
            acp_session_id: "sess-1".into(),
            worktree_path: "/tmp/wt-1".into(),
            updated_at: 100,
        };
        store.upsert_agent_session(&saved).unwrap();
        let loaded = store.get_agent_session("main", "RUNNER").unwrap().unwrap();
        assert_eq!(loaded.acp_session_id, "sess-1");

        let updated = SavedAgentSession {
            acp_session_id: "sess-2".into(),
            updated_at: 200,
            ..saved
        };
        store.upsert_agent_session(&updated).unwrap();
        assert_eq!(
            store
                .get_agent_session("main", "runner")
                .unwrap()
                .unwrap()
                .acp_session_id,
            "sess-2"
        );

        store.delete_agent_session("main", "Runner").unwrap();
        assert!(store.get_agent_session("main", "Runner").unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
