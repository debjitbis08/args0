use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Summary of a canonical blob store mark-and-sweep GC pass.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlobStoreStats {
    pub blob_count: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlobGcReport {
    pub scanned_blobs: usize,
    pub deleted_blobs: usize,
    pub reclaimed_bytes: u64,
    pub skipped_grace_blobs: usize,
    pub deleted_tmp_files: usize,
    pub pruned_prefix_dirs: usize,
}

/// Content-addressed zstd-compressed blob store for large diffs, stdout, figures, and attachments.
#[derive(Debug, Clone)]
pub struct BlobStore {
    root: PathBuf,
}

impl BlobStore {
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        std::fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn put(&self, data: &[u8]) -> Result<String> {
        let mut hasher = Sha256::new();
        hasher.update(data);
        let hash = hex::encode(hasher.finalize());
        let path = self.blob_path(&hash);
        if !path.exists() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let compressed = zstd::encode_all(data, 3).context("zstd compress failed")?;
            let tmp = path.with_extension("zst.tmp");
            std::fs::write(&tmp, compressed)?;
            std::fs::rename(&tmp, &path)?;
        }
        Ok(hash)
    }

    pub fn get(&self, hash: &str) -> Result<Vec<u8>> {
        let path = self.blob_path(hash);
        let compressed =
            std::fs::read(&path).with_context(|| format!("missing blob {hash}"))?;
        let raw = zstd::decode_all(compressed.as_slice()).context("zstd decompress failed")?;
        Ok(raw)
    }

    pub fn exists(&self, hash: &str) -> bool {
        self.blob_path(hash).is_file()
    }

    pub fn stats(&self) -> Result<BlobStoreStats> {
        let mut stats = BlobStoreStats::default();
        if !self.root.exists() {
            return Ok(stats);
        }
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(stats),
            Err(err) => return Err(err.into()),
        };
        for prefix_entry in entries.flatten() {
            let prefix_path = prefix_entry.path();
            let Ok(prefix_meta) = std::fs::symlink_metadata(&prefix_path) else {
                continue;
            };
            if prefix_meta.file_type().is_symlink() || !prefix_meta.is_dir() {
                continue;
            }
            let Ok(files) = std::fs::read_dir(&prefix_path) else {
                continue;
            };
            for file_entry in files.flatten() {
                let path = file_entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() || !meta.is_file() {
                    continue;
                }
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".zst"))
                {
                    stats.blob_count += 1;
                    stats.total_bytes = stats.total_bytes.saturating_add(meta.len());
                }
            }
        }
        Ok(stats)
    }

    pub fn delete(&self, hash: &str) -> Result<bool> {
        let path = self.blob_path(hash);
        match std::fs::remove_file(&path) {
            Ok(()) => {
                if let Some(parent) = path.parent() {
                    if parent != self.root {
                        let _ = std::fs::remove_dir(parent);
                    }
                }
                Ok(true)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    /// Mark-and-sweep GC over the blob store.
    ///
    /// - Preserves any `<hash>.zst` whose hash is in `live_hashes`.
    /// - Preserves unreferenced `<hash>.zst` files modified within `orphan_grace` (protects
    ///   in-flight composer uploads and concurrent inserts).
    /// - Deletes stale `.zst.tmp` files older than `orphan_grace`.
    /// - Prunes empty two-character prefix directories.
    pub fn gc(
        &self,
        live_hashes: &HashSet<String>,
        orphan_grace: Duration,
    ) -> Result<BlobGcReport> {
        self.gc_at(live_hashes, orphan_grace, SystemTime::now())
    }

    fn gc_at(
        &self,
        live_hashes: &HashSet<String>,
        orphan_grace: Duration,
        now: SystemTime,
    ) -> Result<BlobGcReport> {
        let mut report = BlobGcReport::default();
        if !self.root.exists() {
            return Ok(report);
        }
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(report),
            Err(err) => return Err(err.into()),
        };

        for prefix_entry in entries.flatten() {
            let prefix_path = prefix_entry.path();
            let Ok(prefix_meta) = std::fs::symlink_metadata(&prefix_path) else {
                continue;
            };
            if !prefix_meta.is_dir() || prefix_meta.file_type().is_symlink() {
                continue;
            }
            let Ok(files) = std::fs::read_dir(&prefix_path) else {
                continue;
            };
            for file_entry in files.flatten() {
                let file_path = file_entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&file_path) else {
                    continue;
                };
                if !meta.is_file() || meta.file_type().is_symlink() {
                    continue;
                }
                let Some(name) = file_path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                let age = meta
                    .modified()
                    .ok()
                    .and_then(|m| now.duration_since(m).ok())
                    .unwrap_or(Duration::ZERO);

                if name.ends_with(".zst.tmp") {
                    if age >= orphan_grace {
                        let size = meta.len();
                        if std::fs::remove_file(&file_path).is_ok() {
                            report.deleted_tmp_files += 1;
                            report.reclaimed_bytes += size;
                        }
                    }
                    continue;
                }

                let Some(hash) = name.strip_suffix(".zst") else {
                    continue;
                };
                report.scanned_blobs += 1;
                if live_hashes.contains(hash) {
                    continue;
                }
                if age < orphan_grace {
                    report.skipped_grace_blobs += 1;
                    continue;
                }
                let size = meta.len();
                if std::fs::remove_file(&file_path).is_ok() {
                    report.deleted_blobs += 1;
                    report.reclaimed_bytes += size;
                }
            }

            // Prune empty prefix directory.
            if std::fs::read_dir(&prefix_path)
                .map(|mut it| it.next().is_none())
                .unwrap_or(false)
            {
                if std::fs::remove_dir(&prefix_path).is_ok() {
                    report.pruned_prefix_dirs += 1;
                }
            }
        }
        Ok(report)
    }

    fn blob_path(&self, hash: &str) -> PathBuf {
        let prefix = hash.get(..2).unwrap_or("00");
        self.root.join(prefix).join(format!("{hash}.zst"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "args0-blob-test-{}-{}-{}",
            name,
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn roundtrips_compressed_blob() {
        let dir = temp_dir("roundtrip");
        let store = BlobStore::open(&dir).unwrap();
        let data = b"hello args0 research blob ".repeat(200);
        let hash = store.put(&data).unwrap();
        assert!(store.exists(&hash));
        assert_eq!(store.get(&hash).unwrap(), data);
        assert!(store.delete(&hash).unwrap());
        assert!(!store.exists(&hash));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gc_preserves_live_and_grace_deletes_orphans_and_tmp_and_prunes_dirs() {
        let dir = temp_dir("gc");
        let store = BlobStore::open(&dir).unwrap();

        let live_hash = store.put(b"live attachment bytes").unwrap();
        let orphan_hash = store.put(b"orphan attachment bytes").unwrap();
        let fresh_orphan_hash = store.put(b"fresh orphan bytes").unwrap();

        // Create a stale .zst.tmp file in the orphan's prefix dir.
        let orphan_path = store.blob_path(&orphan_hash);
        let stale_tmp = orphan_path.with_extension("zst.tmp");
        std::fs::write(&stale_tmp, b"partial").unwrap();

        let mut live = HashSet::new();
        live.insert(live_hash.clone());

        // With 1-hour grace and now = SystemTime::now(), fresh_orphan & orphan are within grace.
        let report1 = store.gc(&live, Duration::from_secs(3600)).unwrap();
        assert_eq!(report1.scanned_blobs, 3);
        assert_eq!(report1.deleted_blobs, 0);
        assert_eq!(report1.skipped_grace_blobs, 2);
        assert_eq!(report1.deleted_tmp_files, 0);
        assert!(store.exists(&live_hash));
        assert!(store.exists(&orphan_hash));
        assert!(store.exists(&fresh_orphan_hash));
        assert!(stale_tmp.exists());

        // Advance simulated clock by 2 hours: both orphans + stale tmp are deleted, live kept.
        let future = SystemTime::now() + Duration::from_secs(7200);
        let report2 = store
            .gc_at(&live, Duration::from_secs(3600), future)
            .unwrap();
        assert_eq!(report2.scanned_blobs, 3);
        assert_eq!(report2.deleted_blobs, 2);
        assert_eq!(report2.skipped_grace_blobs, 0);
        assert_eq!(report2.deleted_tmp_files, 1);
        assert!(report2.reclaimed_bytes > 0);
        assert!(store.exists(&live_hash));
        assert!(!store.exists(&orphan_hash));
        assert!(!store.exists(&fresh_orphan_hash));
        assert!(!stale_tmp.exists());

        // Orphan prefix dir should be pruned if distinct from live prefix dir.
        if orphan_hash[..2] != live_hash[..2] {
            assert!(!orphan_path.parent().unwrap().exists());
            assert!(report2.pruned_prefix_dirs >= 1);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
