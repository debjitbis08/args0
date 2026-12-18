use super::*;
use args0_core::{entry_points::LineRange, evidence::EvidencePointer};

impl Store {
    pub fn save_evidence(
        &self,
        project: &str,
        result: &Message,
        tree: Option<&str>,
        pointers: &[EvidencePointer],
        ceiling: u64,
    ) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let now = Utc::now().timestamp_micros();
        for p in pointers {
            let bytes = 128
                + project.len()
                + result.conversation_id.len()
                + p.path.len()
                + p.content_sha256.len()
                + p.file_sha256.len()
                + p.policy_fingerprint.len()
                + tree.unwrap_or_default().len();
            tx.execute("INSERT OR REPLACE INTO evidence_pointers
                (project_id,conversation_id,path,start_line,end_line,content_sha256,file_sha256,
                 policy_fingerprint,extractor_version,tree_sha,origin_result_id,created_at,last_used_at,bytes)
                 VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                 params![project,result.conversation_id,p.path,p.lines.start_line,p.lines.end_line,p.content_sha256,p.file_sha256,p.policy_fingerprint,p.extractor_version,tree,result.id,now,now,bytes])?;
        }
        // Keep the newest prefix whose cumulative cost fits.
        tx.execute(
            "DELETE FROM evidence_pointers WHERE id IN (
          SELECT id FROM (SELECT id, sum(bytes) OVER (ORDER BY last_used_at DESC,id DESC) AS cost
          FROM evidence_pointers WHERE project_id=?1) WHERE cost>?2)",
            params![project, ceiling.min(i64::MAX as u64)],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn evidence(
        &self,
        project: &str,
        conversation: &str,
    ) -> Result<Vec<(i64, EvidencePointer)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt=conn.prepare("SELECT id,path,start_line,end_line,content_sha256,file_sha256,policy_fingerprint,extractor_version
            FROM evidence_pointers WHERE project_id=? AND conversation_id=? AND role_scope='worker'
            ORDER BY last_used_at DESC,id DESC")?;
        let rows = stmt.query_map(params![project, conversation], |r| {
            Ok((
                r.get(0)?,
                EvidencePointer {
                    path: r.get(1)?,
                    lines: LineRange {
                        start_line: r.get(2)?,
                        end_line: r.get(3)?,
                    },
                    content_sha256: r.get(4)?,
                    file_sha256: r.get(5)?,
                    policy_fingerprint: r.get(6)?,
                    extractor_version: r.get(7)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn finish_evidence_validation(&self, touched: &[i64], invalid: &[i64]) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let now = Utc::now().timestamp_micros();
        for id in touched {
            tx.execute(
                "UPDATE evidence_pointers SET last_used_at=? WHERE id=?",
                params![now, id],
            )?;
        }
        for id in invalid {
            tx.execute("DELETE FROM evidence_pointers WHERE id=?", [id])?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[test]
fn evidence_reopen_lru_and_delete() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let db = dir.join("test.db");
    let store = Store::open(&db).unwrap();
    store.create_conversation(Some("test"), "test").unwrap();
    let result = store
        .insert_message(
            "test",
            MessageKind::Result,
            None,
            "",
            &[],
            None,
            None,
            None,
            &HashMap::new(),
        )
        .unwrap();
    let save = |store: &Store, path: &str, limit| {
        store
            .save_evidence(
                "p",
                &result,
                None,
                &[EvidencePointer::capture(path.into(), None, "secret", "fp", 1).unwrap()],
                limit,
            )
            .unwrap()
    };
    save(&store, "a", 1000);
    save(&store, "b", 1000);
    drop(store);
    let store = Store::open(&db).unwrap();
    let rows = store.evidence("p", "test").unwrap();
    assert_eq!(rows.len(), 2);
    store.finish_evidence_validation(&[rows[1].0], &[]).unwrap();
    save(&store, "c", 600);
    let rows = store.evidence("p", "test").unwrap();
    assert_eq!(
        rows.iter().map(|r| r.1.path.as_str()).collect::<Vec<_>>(),
        ["c", "a"]
    );
    assert!(store.evidence("p", "main").unwrap().is_empty());
    store.delete_conversation("test").unwrap();
    assert!(store.evidence("p", "test").unwrap().is_empty());
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}
