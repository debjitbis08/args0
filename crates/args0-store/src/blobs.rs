use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Content-addressed zstd-compressed blob store for large diffs, stdout, and figures.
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

    fn blob_path(&self, hash: &str) -> PathBuf {
        let prefix = hash.get(..2).unwrap_or("00");
        self.root.join(prefix).join(format!("{hash}.zst"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_compressed_blob() {
        let dir = std::env::temp_dir().join(format!("args0-blob-test-{}", std::process::id()));
        let store = BlobStore::open(&dir).unwrap();
        let data = b"hello args0 research blob ".repeat(200);
        let hash = store.put(&data).unwrap();
        assert_eq!(store.get(&hash).unwrap(), data);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
