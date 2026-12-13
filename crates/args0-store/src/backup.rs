use crate::artifacts::hash_file;
use crate::db::Store;
use crate::remote::RemoteTarget;
use anyhow::{bail, Context, Result};
use chrono::Utc;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupSnapshot {
    pub filename: String,
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupRunResult {
    pub snapshot: BackupSnapshot,
    #[serde(default)]
    pub pruned: Vec<String>,
    pub remote_pushed: bool,
    pub remote_uri: Option<String>,
    pub remote_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupVerifyReport {
    pub ok: bool,
    pub filename: String,
    pub bytes: u64,
    pub uncompressed_bytes: u64,
    pub sha256: String,
    pub integrity_check: String,
    pub conversation_count: usize,
    pub message_count: usize,
    pub error: Option<String>,
}

pub fn validate_backup_filename(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || !trimmed.starts_with("args0-state-")
        || !trimmed.ends_with(".sqlite.zst")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains('\0')
    {
        bail!("invalid backup snapshot filename `{name}`");
    }
    Ok(())
}

pub fn run_backup(
    store: &Store,
    target_dir: &Path,
    keep_snapshots: usize,
    remote: Option<&str>,
) -> Result<BackupRunResult> {
    let snap_path = store.backup_compressed(target_dir)?;
    let snapshot = snapshot_from_path(&snap_path)?;

    let pruned = prune_snapshots(target_dir, keep_snapshots)?;

    let mut remote_pushed = false;
    let mut remote_uri = None;
    let mut remote_error = None;
    if let Some(raw_remote) = remote.map(str::trim).filter(|s| !s.is_empty()) {
        match RemoteTarget::parse(raw_remote) {
            Ok(target) => {
                remote_uri = Some(target.display_uri());
                let rel_key = format!("backups/{}", snapshot.filename);
                match target.put_file(&snap_path, &rel_key) {
                    Ok(()) => remote_pushed = true,
                    Err(err) => remote_error = Some(err.to_string()),
                }
            }
            Err(err) => {
                remote_uri = Some(raw_remote.to_string());
                remote_error = Some(err.to_string());
            }
        }
    }

    Ok(BackupRunResult {
        snapshot,
        pruned,
        remote_pushed,
        remote_uri,
        remote_error,
    })
}

pub fn list_backups(target_dir: &Path) -> Result<Vec<BackupSnapshot>> {
    if !target_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    for entry in std::fs::read_dir(target_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if validate_backup_filename(fname).is_err() {
            continue;
        }
        if let Ok(snap) = snapshot_from_path(&path) {
            items.push(snap);
        }
    }
    items.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.filename.cmp(&a.filename))
    });
    Ok(items)
}

pub fn verify_backup_file(path: &Path) -> Result<BackupVerifyReport> {
    if !path.is_file() {
        bail!("backup snapshot not found: {}", path.display());
    }
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("backup.sqlite.zst")
        .to_string();
    let (sha256, bytes) = hash_file(path)?;

    let compressed = std::fs::read(path)?;
    let raw = match zstd::decode_all(compressed.as_slice()) {
        Ok(b) => b,
        Err(err) => {
            return Ok(BackupVerifyReport {
                ok: false,
                filename,
                bytes,
                uncompressed_bytes: 0,
                sha256,
                integrity_check: "zstd_error".into(),
                conversation_count: 0,
                message_count: 0,
                error: Some(format!("zstd decode failed: {err}")),
            });
        }
    };
    let uncompressed_bytes = raw.len() as u64;

    let tmp_sqlite = std::env::temp_dir().join(format!(
        "args0-verify-backup-{}-{}.sqlite",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::write(&tmp_sqlite, &raw)?;

    let check_res = inspect_sqlite_snapshot(&tmp_sqlite);
    let _ = std::fs::remove_file(&tmp_sqlite);

    match check_res {
        Ok((integrity_check, conversation_count, message_count)) => {
            let ok = integrity_check.eq_ignore_ascii_case("ok");
            Ok(BackupVerifyReport {
                ok,
                filename,
                bytes,
                uncompressed_bytes,
                sha256,
                integrity_check,
                conversation_count,
                message_count,
                error: if ok {
                    None
                } else {
                    Some("PRAGMA integrity_check did not return ok".into())
                },
            })
        }
        Err(err) => Ok(BackupVerifyReport {
            ok: false,
            filename,
            bytes,
            uncompressed_bytes,
            sha256,
            integrity_check: "sqlite_error".into(),
            conversation_count: 0,
            message_count: 0,
            error: Some(err.to_string()),
        }),
    }
}

pub fn delete_backup_file(target_dir: &Path, filename: &str) -> Result<bool> {
    validate_backup_filename(filename)?;
    let full = target_dir.join(filename);
    if !full.is_file() {
        return Ok(false);
    }
    std::fs::remove_file(&full)?;
    Ok(true)
}

pub fn restore_backup_file(snapshot_path: &Path, dest_db_path: &Path) -> Result<BackupVerifyReport> {
    let report = verify_backup_file(snapshot_path)?;
    if !report.ok {
        bail!(
            "refusing to restore invalid backup {}: {}",
            snapshot_path.display(),
            report.error.as_deref().unwrap_or(&report.integrity_check)
        );
    }

    let compressed = std::fs::read(snapshot_path)?;
    let raw = zstd::decode_all(compressed.as_slice()).context("zstd decode failed")?;

    if let Some(parent) = dest_db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let tmp_dest = dest_db_path.with_extension(format!("restore.tmp.{}", std::process::id()));
    std::fs::write(&tmp_dest, &raw)?;
    std::fs::rename(&tmp_dest, dest_db_path)?;

    // Remove stale WAL/SHM files from previous DB instance if present.
    let wal = PathBuf::from(format!("{}-wal", dest_db_path.display()));
    let shm = PathBuf::from(format!("{}-shm", dest_db_path.display()));
    let _ = std::fs::remove_file(wal);
    let _ = std::fs::remove_file(shm);

    Ok(report)
}

fn snapshot_from_path(path: &Path) -> Result<BackupSnapshot> {
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("backup.sqlite.zst")
        .to_string();
    let (sha256, bytes) = hash_file(path)?;
    let meta = std::fs::metadata(path)?;
    let created_at = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or_else(|| Utc::now().timestamp());
    Ok(BackupSnapshot {
        filename,
        path: path.to_string_lossy().into_owned(),
        bytes,
        sha256,
        created_at,
    })
}

fn prune_snapshots(target_dir: &Path, keep_snapshots: usize) -> Result<Vec<String>> {
    if keep_snapshots == 0 {
        return Ok(Vec::new());
    }
    let items = list_backups(target_dir)?;
    let mut pruned = Vec::new();
    for old in items.into_iter().skip(keep_snapshots) {
        let p = PathBuf::from(&old.path);
        if p.is_file() && std::fs::remove_file(&p).is_ok() {
            pruned.push(old.filename);
        }
    }
    Ok(pruned)
}

fn inspect_sqlite_snapshot(sqlite_path: &Path) -> Result<(String, usize, usize)> {
    let conn = Connection::open_with_flags(sqlite_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let integrity_check: String =
        conn.query_row("PRAGMA integrity_check;", [], |r| r.get(0))?;
    let conversation_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0))?;
    let message_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
    Ok((
        integrity_check,
        conversation_count as usize,
        message_count as usize,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use args0_core::models::MessageKind;
    use std::collections::HashMap;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "args0-backup-{tag}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn creates_prunes_verifies_pushes_and_restores_backups() {
        let root = temp_dir("lifecycle");
        let db_path = root.join("state.db");
        let backup_dir = root.join("backups");
        let remote_dir = root.join("remote");

        let store = Store::open(&db_path).unwrap();
        store
            .insert_message(
                "main",
                MessageKind::Record,
                Some("Runner"),
                "Important research record",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();

        let remote_uri = format!("file://{}", remote_dir.display());
        let r1 = run_backup(&store, &backup_dir, 2, None).unwrap();
        let r2 = run_backup(&store, &backup_dir, 2, None).unwrap();
        let r3 = run_backup(&store, &backup_dir, 2, Some(&remote_uri)).unwrap();

        assert!(r3.remote_pushed);
        assert_eq!(r3.remote_error, None);
        assert_eq!(r3.pruned.len(), 1);
        assert_ne!(r1.snapshot.filename, r2.snapshot.filename);
        assert_ne!(r2.snapshot.filename, r3.snapshot.filename);

        let listed = list_backups(&backup_dir).unwrap();
        assert_eq!(listed.len(), 2);

        let verify = verify_backup_file(Path::new(&r3.snapshot.path)).unwrap();
        assert!(verify.ok);
        assert_eq!(verify.integrity_check, "ok");
        assert_eq!(verify.conversation_count, 1);
        assert_eq!(verify.message_count, 1);

        // Corrupt backup triggers failed verify.
        let bad_path = backup_dir.join("args0-state-20200101-000000-000.sqlite.zst");
        std::fs::write(&bad_path, b"not-zstd").unwrap();
        let bad_verify = verify_backup_file(&bad_path).unwrap();
        assert!(!bad_verify.ok);
        assert!(delete_backup_file(&backup_dir, "args0-state-20200101-000000-000.sqlite.zst").unwrap());

        // Traversal guard.
        assert!(delete_backup_file(&backup_dir, "../state.db").is_err());

        // Restore into a fresh DB path.
        let restored_db = root.join("restored/state.db");
        let restore_rep = restore_backup_file(Path::new(&r3.snapshot.path), &restored_db).unwrap();
        assert!(restore_rep.ok);
        let restored_store = Store::open(&restored_db).unwrap();
        let msgs = restored_store.list_messages(Some("main"), 10).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "Important research record");

        let _ = std::fs::remove_dir_all(&root);
    }
}
