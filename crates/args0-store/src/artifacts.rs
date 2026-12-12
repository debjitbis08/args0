use anyhow::{Context, Result};
use args0_core::models::{ArtifactFileEntry, ArtifactManifest};
use chrono::Utc;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Seals a directory of experiment artifacts into a cryptographic SHA-256 manifest
/// (inspired by `relweblearner`'s certified study blocks).
pub fn seal_directory(
    name: &str,
    dir: &Path,
    git_commit: Option<String>,
    source_message_id: Option<i64>,
    command: Option<String>,
) -> Result<ArtifactManifest> {
    let mut files = Vec::new();
    collect_files(dir, dir, &mut files)?;
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    let mut root_hasher = Sha256::new();
    let mut total_bytes = 0u64;
    for f in &files {
        root_hasher.update(f.rel_path.as_bytes());
        root_hasher.update(b":");
        root_hasher.update(f.sha256.as_bytes());
        root_hasher.update(b"\n");
        total_bytes += f.bytes;
    }

    Ok(ArtifactManifest {
        name: name.to_string(),
        sha256_root: hex::encode(root_hasher.finalize()),
        git_commit,
        source_message_id,
        command,
        total_bytes,
        files,
        created_at: Utc::now().timestamp(),
    })
}

/// Verifies a directory on disk against a previously sealed `ArtifactManifest`.
pub fn verify_directory(dir: &Path, manifest: &ArtifactManifest) -> Result<Vec<String>> {
    let mut mismatches = Vec::new();
    for entry in &manifest.files {
        let full = dir.join(&entry.rel_path);
        if !full.exists() {
            mismatches.push(format!("missing: {}", entry.rel_path));
            continue;
        }
        let (actual_hash, actual_bytes) = hash_file(&full)?;
        if actual_hash != entry.sha256 || actual_bytes != entry.bytes {
            mismatches.push(format!(
                "modified: {} (expected {}, got {})",
                entry.rel_path, entry.sha256, actual_hash
            ));
        }
    }
    Ok(mismatches)
}

fn collect_files(root: &Path, current: &Path, out: &mut Vec<ArtifactFileEntry>) -> Result<()> {
    for entry in std::fs::read_dir(current)
        .with_context(|| format!("failed reading {}", current.display()))?
    {
        let entry = entry?;
        let path: PathBuf = entry.path();
        if path.is_dir() {
            collect_files(root, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let (sha256, bytes) = hash_file(&path)?;
            out.push(ArtifactFileEntry {
                rel_path: rel,
                sha256,
                bytes,
            });
        }
    }
    Ok(())
}

fn hash_file(path: &Path) -> Result<(String, u64)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}
