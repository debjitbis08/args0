use crate::remote::RemoteTarget;
use anyhow::{bail, Context, Result};
use args0_core::models::{ArtifactFileEntry, ArtifactManifest};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum LinkMode {
    Symlink,
    Hardlink,
}

impl Default for LinkMode {
    fn default() -> Self {
        Self::Symlink
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactSummary {
    pub name: String,
    pub sha256_root: String,
    pub git_commit: Option<String>,
    pub source_message_id: Option<i64>,
    pub command: Option<String>,
    pub total_bytes: u64,
    pub file_count: usize,
    pub present_objects: usize,
    pub created_at: i64,
    #[serde(default)]
    pub refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyReport {
    pub ok: bool,
    pub name: String,
    pub sha256_root: String,
    pub checked_files: usize,
    pub total_bytes: u64,
    #[serde(default)]
    pub missing: Vec<String>,
    #[serde(default)]
    pub modified: Vec<String>,
    #[serde(default)]
    pub extra: Vec<String>,
    pub root_hash_mismatch: bool,
    pub verified_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkResult {
    pub name: String,
    pub sha256_root: String,
    pub dest: String,
    pub mode: LinkMode,
    pub file_count: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferReport {
    pub direction: String,
    pub name: String,
    pub sha256_root: String,
    pub remote: String,
    pub transferred_objects: usize,
    pub skipped_objects: usize,
    pub transferred_bytes: u64,
    pub total_files: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GcReport {
    pub removed_objects: usize,
    pub reclaimed_bytes: u64,
    pub remaining_objects: usize,
}

/// Content-addressed Tier-2 sealed artifact store with SHA-256 verification,
/// read-only zero-copy linking, and remote push/pull.
#[derive(Debug, Clone)]
pub struct ArtifactCas {
    root: PathBuf,
}

impl ArtifactCas {
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        std::fs::create_dir_all(root.join("objects"))?;
        std::fs::create_dir_all(root.join("manifests"))?;
        std::fs::create_dir_all(root.join("refs"))?;
        std::fs::create_dir_all(root.join("blocks"))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn validate_name(name: &str) -> Result<()> {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed.len() > 128
            || trimmed == "."
            || trimmed == ".."
            || !trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            bail!(
                "invalid artifact name `{name}` (use 1-128 ASCII letters, digits, '.', '_', or '-')"
            );
        }
        Ok(())
    }

    fn objects_dir(&self) -> PathBuf {
        self.root.join("objects")
    }

    fn object_path(&self, sha256: &str) -> PathBuf {
        let prefix = sha256.get(..2).unwrap_or("00");
        self.objects_dir().join(prefix).join(sha256)
    }

    fn manifest_path(&self, sha256_root: &str) -> PathBuf {
        self.root
            .join("manifests")
            .join(format!("{sha256_root}.json"))
    }

    fn ref_path(&self, name: &str) -> PathBuf {
        self.root.join("refs").join(name)
    }

    fn block_dir(&self, sha256_root: &str) -> PathBuf {
        self.root.join("blocks").join(sha256_root)
    }

    /// Seals a directory into read-only CAS objects, writes canonical manifest + ref,
    /// and optionally writes a Tier-1 manifest JSON file to `manifest_out`.
    pub fn seal(
        &self,
        name: &str,
        source_dir: &Path,
        git_commit: Option<String>,
        source_message_id: Option<i64>,
        command: Option<String>,
        manifest_out: Option<&Path>,
    ) -> Result<ArtifactManifest> {
        let clean_name = name.trim();
        Self::validate_name(clean_name)?;
        if !source_dir.is_dir() {
            bail!(
                "artifact source directory does not exist: {}",
                source_dir.display()
            );
        }

        let src_canon = source_dir.canonicalize().with_context(|| {
            format!("failed canonicalizing {}", source_dir.display())
        })?;
        let mut raw_files = Vec::new();
        collect_files_safe(&src_canon, &src_canon, &mut raw_files)?;
        raw_files.sort_by(|a, b| a.0.cmp(&b.0));

        let mut entries = Vec::with_capacity(raw_files.len());
        let mut total_bytes = 0u64;
        for (rel_path, full_path) in raw_files {
            let (sha256, bytes) = hash_file(&full_path)?;
            self.ingest_file_object(&full_path, &sha256)?;
            total_bytes += bytes;
            entries.push(ArtifactFileEntry {
                rel_path,
                sha256,
                bytes,
            });
        }

        let sha256_root = compute_root_hash(&entries);
        let manifest = ArtifactManifest {
            name: clean_name.to_string(),
            sha256_root,
            git_commit,
            source_message_id,
            command,
            total_bytes,
            files: entries,
            created_at: Utc::now().timestamp(),
        };

        self.write_manifest_and_ref(&manifest)?;

        if let Some(out_path) = manifest_out {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let json = serde_json::to_string_pretty(&manifest)?;
            atomic_write(&out_path.to_path_buf(), json.as_bytes())?;
        }

        Ok(manifest)
    }

    fn ingest_file_object(&self, source_file: &Path, sha256: &str) -> Result<PathBuf> {
        let obj_path = self.object_path(sha256);
        if obj_path.is_file() {
            return Ok(obj_path);
        }
        if let Some(parent) = obj_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = obj_path.with_extension(format!("tmp-{}", std::process::id()));
        std::fs::copy(source_file, &tmp).with_context(|| {
            format!(
                "failed copying {} to CAS temp {}",
                source_file.display(),
                tmp.display()
            )
        })?;
        set_readonly(&tmp)?;
        std::fs::rename(&tmp, &obj_path)?;
        Ok(obj_path)
    }

    fn write_manifest_and_ref(&self, manifest: &ArtifactManifest) -> Result<()> {
        let json = serde_json::to_string_pretty(manifest)?;
        let mpath = self.manifest_path(&manifest.sha256_root);
        atomic_write(&mpath, json.as_bytes())?;
        let rpath = self.ref_path(&manifest.name);
        atomic_write(&rpath, manifest.sha256_root.as_bytes())?;
        Ok(())
    }

    pub fn resolve_manifest(&self, name_or_root: &str) -> Result<ArtifactManifest> {
        let key = name_or_root.trim();
        if key.is_empty() {
            bail!("artifact name or sha256_root cannot be empty");
        }

        if Self::validate_name(key).is_ok() {
            let rpath = self.ref_path(key);
            if rpath.is_file() {
                let root = std::fs::read_to_string(&rpath)?;
                let root = root.trim();
                let mpath = self.manifest_path(root);
                if mpath.is_file() {
                    return read_manifest_file(&mpath);
                }
            }
        }

        if is_sha256_hex(key) {
            let mpath = self.manifest_path(key);
            if mpath.is_file() {
                return read_manifest_file(&mpath);
            }
        }

        if key.len() >= 6 && key.chars().all(|c| c.is_ascii_hexdigit()) {
            let lc = key.to_ascii_lowercase();
            let mut matches = Vec::new();
            let mdir = self.root.join("manifests");
            if mdir.is_dir() {
                for entry in std::fs::read_dir(&mdir)? {
                    let entry = entry?;
                    let path = entry.path();
                    if path.extension().and_then(|s| s.to_str()) != Some("json") {
                        continue;
                    }
                    let stem = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or_default();
                    if stem.starts_with(&lc) {
                        matches.push(path);
                    }
                }
            }
            if matches.len() == 1 {
                return read_manifest_file(&matches[0]);
            }
            if matches.len() > 1 {
                bail!("ambiguous artifact hash prefix `{key}` ({} matches)", matches.len());
            }
        }

        bail!("artifact `{key}` not found in CAS")
    }

    pub fn list_manifests(&self) -> Result<Vec<ArtifactSummary>> {
        let mut refs_by_root: HashMap<String, Vec<String>> = HashMap::new();
        let rdir = self.root.join("refs");
        if rdir.is_dir() {
            for entry in std::fs::read_dir(&rdir)? {
                let entry = entry?;
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    if name.starts_with('.') {
                        continue;
                    }
                    if let Ok(root) = std::fs::read_to_string(&path) {
                        refs_by_root
                            .entry(root.trim().to_string())
                            .or_default()
                            .push(name.to_string());
                    }
                }
            }
        }

        let mut out = Vec::new();
        let mdir = self.root.join("manifests");
        if mdir.is_dir() {
            for entry in std::fs::read_dir(&mdir)? {
                let entry = entry?;
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                if let Ok(m) = read_manifest_file(&path) {
                    let unique_hashes: HashSet<&str> =
                        m.files.iter().map(|f| f.sha256.as_str()).collect();
                    let present_objects = unique_hashes
                        .iter()
                        .filter(|h| self.object_path(h).is_file())
                        .count();
                    let mut refs = refs_by_root
                        .remove(&m.sha256_root)
                        .unwrap_or_default();
                    refs.sort();
                    out.push(ArtifactSummary {
                        name: m.name,
                        sha256_root: m.sha256_root,
                        git_commit: m.git_commit,
                        source_message_id: m.source_message_id,
                        command: m.command,
                        total_bytes: m.total_bytes,
                        file_count: m.files.len(),
                        present_objects,
                        created_at: m.created_at,
                        refs,
                    });
                }
            }
        }

        out.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(out)
    }

    pub fn verify_cas(&self, name_or_root: &str) -> Result<VerifyReport> {
        let manifest = self.resolve_manifest(name_or_root)?;
        let expected_root = compute_root_hash(&manifest.files);
        let root_hash_mismatch = expected_root != manifest.sha256_root;

        let mut missing = Vec::new();
        let mut modified = Vec::new();
        let mut verified_cache: HashMap<String, (String, u64)> = HashMap::new();

        for entry in &manifest.files {
            let obj_path = self.object_path(&entry.sha256);
            if !obj_path.is_file() {
                missing.push(entry.rel_path.clone());
                continue;
            }
            let (actual_hash, actual_bytes) = if let Some(cached) = verified_cache.get(&entry.sha256)
            {
                cached.clone()
            } else {
                let res = hash_file(&obj_path)?;
                verified_cache.insert(entry.sha256.clone(), res.clone());
                res
            };
            if actual_hash != entry.sha256 || actual_bytes != entry.bytes {
                modified.push(format!(
                    "{} (expected {} / {}B, got {} / {}B)",
                    entry.rel_path, entry.sha256, entry.bytes, actual_hash, actual_bytes
                ));
            }
        }

        let ok = !root_hash_mismatch && missing.is_empty() && modified.is_empty();
        Ok(VerifyReport {
            ok,
            name: manifest.name,
            sha256_root: manifest.sha256_root,
            checked_files: manifest.files.len(),
            total_bytes: manifest.total_bytes,
            missing,
            modified,
            extra: Vec::new(),
            root_hash_mismatch,
            verified_at: Utc::now().timestamp(),
        })
    }

    pub fn verify_dir(
        &self,
        dir: &Path,
        manifest: &ArtifactManifest,
        strict_extra: bool,
    ) -> Result<VerifyReport> {
        if !dir.is_dir() {
            bail!("directory to verify does not exist: {}", dir.display());
        }
        let expected_root = compute_root_hash(&manifest.files);
        let root_hash_mismatch = expected_root != manifest.sha256_root;

        let mut missing = Vec::new();
        let mut modified = Vec::new();
        let mut expected_paths = HashSet::with_capacity(manifest.files.len());

        for entry in &manifest.files {
            expected_paths.insert(entry.rel_path.clone());
            let full = dir.join(&entry.rel_path);
            if !full.is_file() {
                missing.push(entry.rel_path.clone());
                continue;
            }
            let (actual_hash, actual_bytes) = hash_file(&full)?;
            if actual_hash != entry.sha256 || actual_bytes != entry.bytes {
                modified.push(format!(
                    "{} (expected {} / {}B, got {} / {}B)",
                    entry.rel_path, entry.sha256, entry.bytes, actual_hash, actual_bytes
                ));
            }
        }

        let mut extra = Vec::new();
        if strict_extra {
            let dir_canon = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
            let mut actual_files = Vec::new();
            collect_files_safe(&dir_canon, &dir_canon, &mut actual_files)?;
            for (rel, _) in actual_files {
                if !expected_paths.contains(&rel) {
                    extra.push(rel);
                }
            }
            extra.sort();
        }

        let ok =
            !root_hash_mismatch && missing.is_empty() && modified.is_empty() && extra.is_empty();
        Ok(VerifyReport {
            ok,
            name: manifest.name.clone(),
            sha256_root: manifest.sha256_root.clone(),
            checked_files: manifest.files.len(),
            total_bytes: manifest.total_bytes,
            missing,
            modified,
            extra,
            root_hash_mismatch,
            verified_at: Utc::now().timestamp(),
        })
    }

    pub fn link_into(
        &self,
        name_or_root: &str,
        dest: &Path,
        mode: LinkMode,
    ) -> Result<LinkResult> {
        let manifest = self.resolve_manifest(name_or_root)?;
        if dest.symlink_metadata().is_ok() {
            bail!(
                "destination already exists and will not be overwritten: {}",
                dest.display()
            );
        }

        // Verify all required objects exist in CAS first.
        for entry in &manifest.files {
            let obj = self.object_path(&entry.sha256);
            if !obj.is_file() {
                bail!(
                    "CAS missing object {} for `{}` (pull or re-seal first)",
                    entry.sha256,
                    entry.rel_path
                );
            }
        }

        // Materialize canonical read-only block directory inside CAS.
        let block_dir = self.block_dir(&manifest.sha256_root);
        std::fs::create_dir_all(&block_dir)?;
        for entry in &manifest.files {
            let obj = self.object_path(&entry.sha256);
            let block_file = safe_join_rel(&block_dir, &entry.rel_path)?;
            if block_file.symlink_metadata().is_err() {
                if let Some(parent) = block_file.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                if std::fs::hard_link(&obj, &block_file).is_err() {
                    std::fs::copy(&obj, &block_file)?;
                    set_readonly(&block_file)?;
                }
            }
        }

        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }

        match mode {
            LinkMode::Symlink => {
                let target = block_dir.canonicalize().unwrap_or(block_dir);
                #[cfg(unix)]
                std::os::unix::fs::symlink(&target, dest).with_context(|| {
                    format!("failed symlinking {} -> {}", dest.display(), target.display())
                })?;
                #[cfg(not(unix))]
                {
                    std::fs::create_dir_all(dest)?;
                    for entry in &manifest.files {
                        let obj = self.object_path(&entry.sha256);
                        let dest_file = safe_join_rel(dest, &entry.rel_path)?;
                        if let Some(p) = dest_file.parent() {
                            std::fs::create_dir_all(p)?;
                        }
                        std::fs::copy(&obj, &dest_file)?;
                    }
                }
            }
            LinkMode::Hardlink => {
                std::fs::create_dir_all(dest)?;
                for entry in &manifest.files {
                    let obj = self.object_path(&entry.sha256);
                    let dest_file = safe_join_rel(dest, &entry.rel_path)?;
                    if let Some(parent) = dest_file.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    if let Err(err) = std::fs::hard_link(&obj, &dest_file) {
                        #[cfg(unix)]
                        {
                            // Fallback to read-only symlink on EXDEV (cross-filesystem link).
                            if err.raw_os_error() == Some(18) {
                                let obj_canon = obj.canonicalize().unwrap_or(obj);
                                std::os::unix::fs::symlink(&obj_canon, &dest_file)?;
                                continue;
                            }
                        }
                        return Err(err).with_context(|| {
                            format!(
                                "failed hardlinking {} -> {}",
                                dest_file.display(),
                                obj.display()
                            )
                        });
                    }
                }
            }
        }

        Ok(LinkResult {
            name: manifest.name,
            sha256_root: manifest.sha256_root,
            dest: dest.to_string_lossy().into_owned(),
            mode,
            file_count: manifest.files.len(),
            total_bytes: manifest.total_bytes,
        })
    }

    pub fn push(&self, name_or_root: &str, remote_uri: &str) -> Result<TransferReport> {
        let manifest = self.resolve_manifest(name_or_root)?;
        let remote = RemoteTarget::parse(remote_uri)?;

        let unique: BTreeMap<String, u64> = manifest
            .files
            .iter()
            .map(|f| (f.sha256.clone(), f.bytes))
            .collect();

        let mut transferred_objects = 0usize;
        let mut skipped_objects = 0usize;
        let mut transferred_bytes = 0u64;

        for (sha, bytes) in &unique {
            if !is_sha256_hex(sha) {
                bail!("invalid sha256 `{sha}` in manifest");
            }
            let rel_key = format!("objects/{}/{sha}", &sha[..2]);
            if remote.exists(&rel_key)? {
                skipped_objects += 1;
                continue;
            }
            let obj_path = self.object_path(sha);
            if !obj_path.is_file() {
                bail!("local CAS missing object `{sha}`");
            }
            remote.put_file(&obj_path, &rel_key)?;
            transferred_objects += 1;
            transferred_bytes += *bytes;
        }

        let mpath = self.manifest_path(&manifest.sha256_root);
        if !mpath.is_file() {
            let json = serde_json::to_string_pretty(&manifest)?;
            atomic_write(&mpath, json.as_bytes())?;
        }
        remote.put_file(
            &mpath,
            &format!("manifests/{}.json", manifest.sha256_root),
        )?;

        let rpath = self.ref_path(&manifest.name);
        if !rpath.is_file() {
            atomic_write(&rpath, manifest.sha256_root.as_bytes())?;
        }
        remote.put_file(&rpath, &format!("refs/{}", manifest.name))?;

        Ok(TransferReport {
            direction: "push".into(),
            name: manifest.name,
            sha256_root: manifest.sha256_root,
            remote: remote.display_uri(),
            transferred_objects,
            skipped_objects,
            transferred_bytes,
            total_files: manifest.files.len(),
        })
    }

    pub fn pull(
        &self,
        name_or_root: Option<&str>,
        remote_uri: &str,
        manifest_override: Option<&Path>,
    ) -> Result<TransferReport> {
        let remote = RemoteTarget::parse(remote_uri)?;

        let manifest: ArtifactManifest = if let Some(mpath) = manifest_override {
            read_manifest_file(mpath)?
        } else {
            let key = name_or_root
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("specify artifact name/root or manifest path to pull")?;

            let root_sha = if is_sha256_hex(key) {
                key.to_ascii_lowercase()
            } else {
                Self::validate_name(key)?;
                let tmp_ref = self
                    .root
                    .join("refs")
                    .join(format!(".pull-{}.tmp", std::process::id()));
                remote.get_file(&format!("refs/{key}"), &tmp_ref)?;
                let resolved = std::fs::read_to_string(&tmp_ref)?;
                let _ = std::fs::remove_file(&tmp_ref);
                let clean = resolved.trim().to_ascii_lowercase();
                if !is_sha256_hex(&clean) {
                    bail!("remote ref `{key}` did not contain a valid sha256 root");
                }
                clean
            };

            let tmp_manifest = self
                .root
                .join("manifests")
                .join(format!(".pull-{}.json.tmp", std::process::id()));
            remote.get_file(&format!("manifests/{root_sha}.json"), &tmp_manifest)?;
            let parsed = read_manifest_file(&tmp_manifest);
            let _ = std::fs::remove_file(&tmp_manifest);
            let parsed = parsed?;
            if parsed.sha256_root != root_sha {
                bail!(
                    "remote manifest root mismatch: expected {root_sha}, got {}",
                    parsed.sha256_root
                );
            }
            parsed
        };

        Self::validate_name(&manifest.name)?;
        let expected_root = compute_root_hash(&manifest.files);
        if expected_root != manifest.sha256_root {
            bail!(
                "manifest sha256_root mismatch: manifest claims {}, computed {}",
                manifest.sha256_root,
                expected_root
            );
        }

        let unique: BTreeMap<String, u64> = manifest
            .files
            .iter()
            .map(|f| (f.sha256.clone(), f.bytes))
            .collect();

        let mut transferred_objects = 0usize;
        let mut skipped_objects = 0usize;
        let mut transferred_bytes = 0u64;

        for (sha, expected_bytes) in &unique {
            if !is_sha256_hex(sha) {
                bail!("invalid sha256 `{sha}` in manifest");
            }
            let obj_path = self.object_path(sha);
            if obj_path.is_file() {
                skipped_objects += 1;
                continue;
            }
            if let Some(parent) = obj_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let tmp_obj = obj_path.with_extension(format!("pull-{}", std::process::id()));
            let rel_key = format!("objects/{}/{sha}", &sha[..2]);
            if let Err(err) = remote.get_file(&rel_key, &tmp_obj) {
                let _ = std::fs::remove_file(&tmp_obj);
                return Err(err);
            }
            let (actual_hash, actual_bytes) = hash_file(&tmp_obj)?;
            if actual_hash != *sha || actual_bytes != *expected_bytes {
                let _ = std::fs::remove_file(&tmp_obj);
                bail!(
                    "SHA-256 verification failed for pulled object {sha}: expected {sha} ({expected_bytes}B), got {actual_hash} ({actual_bytes}B)"
                );
            }
            set_readonly(&tmp_obj)?;
            std::fs::rename(&tmp_obj, &obj_path)?;
            transferred_objects += 1;
            transferred_bytes += *expected_bytes;
        }

        self.write_manifest_and_ref(&manifest)?;

        Ok(TransferReport {
            direction: "pull".into(),
            name: manifest.name,
            sha256_root: manifest.sha256_root,
            remote: remote.display_uri(),
            transferred_objects,
            skipped_objects,
            transferred_bytes,
            total_files: manifest.files.len(),
        })
    }

    pub fn gc(&self) -> Result<GcReport> {
        let mut referenced = HashSet::new();
        let mdir = self.root.join("manifests");
        if mdir.is_dir() {
            for entry in std::fs::read_dir(&mdir)? {
                let entry = entry?;
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                if let Ok(m) = read_manifest_file(&path) {
                    for f in m.files {
                        referenced.insert(f.sha256);
                    }
                }
            }
        }

        let mut removed_objects = 0usize;
        let mut reclaimed_bytes = 0u64;
        let mut remaining_objects = 0usize;
        let odir = self.objects_dir();
        if odir.is_dir() {
            for prefix_entry in std::fs::read_dir(&odir)? {
                let prefix_entry = prefix_entry?;
                let prefix_path = prefix_entry.path();
                if !prefix_path.is_dir() {
                    continue;
                }
                for obj_entry in std::fs::read_dir(&prefix_path)? {
                    let obj_entry = obj_entry?;
                    let obj_path = obj_entry.path();
                    if !obj_path.is_file() {
                        continue;
                    }
                    let fname = obj_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or_default();
                    if fname.starts_with('.') || fname.contains(".tmp") || fname.contains(".pull") {
                        continue;
                    }
                    if !referenced.contains(fname) {
                        let size = std::fs::metadata(&obj_path).map(|m| m.len()).unwrap_or(0);
                        set_writable(&obj_path);
                        std::fs::remove_file(&obj_path)?;
                        removed_objects += 1;
                        reclaimed_bytes += size;
                    } else {
                        remaining_objects += 1;
                    }
                }
            }
        }

        Ok(GcReport {
            removed_objects,
            reclaimed_bytes,
            remaining_objects,
        })
    }

    pub fn cas_stats(&self) -> Result<(usize, u64)> {
        let mut count = 0usize;
        let mut bytes = 0u64;
        let odir = self.objects_dir();
        if odir.is_dir() {
            for prefix_entry in std::fs::read_dir(&odir)? {
                let prefix_entry = prefix_entry?;
                let prefix_path = prefix_entry.path();
                if !prefix_path.is_dir() {
                    continue;
                }
                for obj_entry in std::fs::read_dir(&prefix_path)? {
                    let obj_entry = obj_entry?;
                    let obj_path = obj_entry.path();
                    if !obj_path.is_file() {
                        continue;
                    }
                    let fname = obj_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or_default();
                    if fname.starts_with('.') {
                        continue;
                    }
                    count += 1;
                    bytes += std::fs::metadata(&obj_path).map(|m| m.len()).unwrap_or(0);
                }
            }
        }
        Ok((count, bytes))
    }
}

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

    let sha256_root = compute_root_hash(&files);
    let total_bytes = files.iter().map(|f| f.bytes).sum();

    Ok(ArtifactManifest {
        name: name.to_string(),
        sha256_root,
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

pub fn compute_root_hash(files: &[ArtifactFileEntry]) -> String {
    let mut sorted: Vec<&ArtifactFileEntry> = files.iter().collect();
    sorted.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    let mut root_hasher = Sha256::new();
    for f in sorted {
        root_hasher.update(f.rel_path.as_bytes());
        root_hasher.update(b":");
        root_hasher.update(f.sha256.as_bytes());
        root_hasher.update(b"\n");
    }
    hex::encode(root_hasher.finalize())
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn read_manifest_file(path: &Path) -> Result<ArtifactManifest> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed reading manifest {}", path.display()))?;
    serde_json::from_str(&raw)
        .with_context(|| format!("failed parsing manifest {}", path.display()))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let tmp = path.with_file_name(format!(".{fname}.tmp.{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn safe_join_rel(root: &Path, rel_path: &str) -> Result<PathBuf> {
    let clean = rel_path.replace('\\', "/");
    if clean.is_empty() || clean.starts_with('/') || clean.contains('\0') {
        bail!("invalid manifest rel_path `{rel_path}`");
    }
    let mut out = root.to_path_buf();
    for part in clean.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            bail!("unsafe manifest rel_path `{rel_path}`");
        }
        out.push(part);
    }
    Ok(out)
}

fn set_readonly(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path)?.permissions();
        perms.set_mode(0o444);
        std::fs::set_permissions(path, perms)?;
    }
    Ok(())
}

fn set_writable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            let mut perms = meta.permissions();
            perms.set_mode(0o644);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
}

fn collect_files_safe(
    root_canon: &Path,
    current: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    for entry in std::fs::read_dir(current)
        .with_context(|| format!("failed reading {}", current.display()))?
    {
        let entry = entry?;
        let path: PathBuf = entry.path();
        if path.file_name().and_then(|s| s.to_str()) == Some(".git") {
            continue;
        }
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            let target_canon = path.canonicalize().with_context(|| {
                format!("broken or unreadable symlink {}", path.display())
            })?;
            if !target_canon.starts_with(root_canon) {
                bail!(
                    "refusing to seal symlink escaping source dir: {} -> {}",
                    path.display(),
                    target_canon.display()
                );
            }
            if target_canon.is_dir() {
                collect_files_safe(root_canon, &path, out)?;
            } else if target_canon.is_file() {
                let rel = path
                    .strip_prefix(root_canon)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, target_canon));
            }
        } else if meta.is_dir() {
            collect_files_safe(root_canon, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root_canon)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, path));
        }
    }
    Ok(())
}

fn collect_files(root: &Path, current: &Path, out: &mut Vec<ArtifactFileEntry>) -> Result<()> {
    for entry in std::fs::read_dir(current)
        .with_context(|| format!("failed reading {}", current.display()))?
    {
        let entry = entry?;
        let path: PathBuf = entry.path();
        if path.file_name().and_then(|s| s.to_str()) == Some(".git") {
            continue;
        }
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

pub fn hash_file(path: &Path) -> Result<(String, u64)> {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "args0-artifacts-{tag}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn seals_verifies_links_pushes_pulls_rejects_tamper_and_gcs() {
        let root = temp_dir("cas");
        let src = root.join("study-block");
        let cas_a_dir = root.join("cas-a");
        let cas_b_dir = root.join("cas-b");
        let remote_dir = root.join("remote-cas");
        let manifest_tier1 = root.join("tier1-manifest.json");
        std::fs::create_dir_all(src.join("nested")).unwrap();
        std::fs::write(src.join("metrics.json"), r#"{"acc":0.91}"#).unwrap();
        std::fs::write(src.join("nested/weights.bin"), b"identical-payload").unwrap();
        std::fs::write(src.join("nested/dup.bin"), b"identical-payload").unwrap();

        let cas_a = ArtifactCas::open(&cas_a_dir).unwrap();
        let manifest = cas_a
            .seal(
                "sri-seed42",
                &src,
                Some("abc1234".into()),
                Some(7),
                Some("python train.py --seed 42".into()),
                Some(&manifest_tier1),
            )
            .unwrap();
        assert_eq!(manifest.files.len(), 3);
        assert!(manifest_tier1.is_file());

        // Deduplicated CAS stores 2 unique objects for 3 files.
        let (obj_count, _) = cas_a.cas_stats().unwrap();
        assert_eq!(obj_count, 2);

        // Objects are read-only on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let obj = cas_a.object_path(&manifest.files[0].sha256);
            let mode = std::fs::metadata(&obj).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o444);
        }

        // Verify CAS + verify directory (strict and non-strict).
        let rep_cas = cas_a.verify_cas("sri-seed42").unwrap();
        assert!(rep_cas.ok);
        let rep_dir = cas_a.verify_dir(&src, &manifest, true).unwrap();
        assert!(rep_dir.ok);

        std::fs::write(src.join("extra.tmp"), "extra").unwrap();
        let rep_strict = cas_a.verify_dir(&src, &manifest, true).unwrap();
        assert!(!rep_strict.ok);
        assert_eq!(rep_strict.extra, vec!["extra.tmp".to_string()]);

        std::fs::write(src.join("metrics.json"), r#"{"acc":0.10}"#).unwrap();
        let rep_mod = cas_a.verify_dir(&src, &manifest, false).unwrap();
        assert!(!rep_mod.ok);
        assert_eq!(rep_mod.modified.len(), 1);

        // Zero-copy symlink and hardlink linking; refuses to clobber.
        let sym_dest = root.join("wt/linked-sym");
        let link_sym = cas_a
            .link_into("sri-seed42", &sym_dest, LinkMode::Symlink)
            .unwrap();
        assert_eq!(link_sym.file_count, 3);
        assert_eq!(
            std::fs::read_to_string(sym_dest.join("metrics.json")).unwrap(),
            r#"{"acc":0.91}"#
        );
        assert!(cas_a
            .link_into("sri-seed42", &sym_dest, LinkMode::Symlink)
            .is_err());

        let hard_dest = root.join("wt/linked-hard");
        let link_hard = cas_a
            .link_into(&manifest.sha256_root[..10], &hard_dest, LinkMode::Hardlink)
            .unwrap();
        assert_eq!(link_hard.file_count, 3);
        assert_eq!(
            std::fs::read(hard_dest.join("nested/weights.bin")).unwrap(),
            b"identical-payload"
        );

        // Push to file:// remote and pull into fresh CAS B (both by name and by Tier-1 manifest).
        let remote_uri = format!("file://{}", remote_dir.display());
        let push_rep = cas_a.push("sri-seed42", &remote_uri).unwrap();
        assert_eq!(push_rep.transferred_objects, 2);

        let cas_b = ArtifactCas::open(&cas_b_dir).unwrap();
        let pull_rep = cas_b.pull(Some("sri-seed42"), &remote_uri, None).unwrap();
        assert_eq!(pull_rep.transferred_objects, 2);
        assert!(cas_b.verify_cas("sri-seed42").unwrap().ok);

        // Corrupt a remote object and verify CAS C rejects pull due to SHA-256 mismatch.
        let sha_to_corrupt = &manifest.files[0].sha256;
        let remote_obj = remote_dir
            .join("objects")
            .join(&sha_to_corrupt[..2])
            .join(sha_to_corrupt);
        set_writable(&remote_obj);
        std::fs::write(&remote_obj, b"tampered!").unwrap();

        let cas_c = ArtifactCas::open(root.join("cas-c")).unwrap();
        let pull_err = cas_c.pull(None, &remote_uri, Some(&manifest_tier1));
        assert!(pull_err.is_err());
        assert!(!cas_c.object_path(sha_to_corrupt).exists());

        // Detect tampering inside local CAS B + verify GC keeps referenced and drops unreferenced.
        let orphan_obj = cas_b.object_path(&"f".repeat(64));
        std::fs::create_dir_all(orphan_obj.parent().unwrap()).unwrap();
        std::fs::write(&orphan_obj, b"unreferenced").unwrap();
        let gc = cas_b.gc().unwrap();
        assert_eq!(gc.removed_objects, 1);
        assert_eq!(gc.remaining_objects, 2);

        let b_obj = cas_b.object_path(sha_to_corrupt);
        set_writable(&b_obj);
        std::fs::write(&b_obj, b"corrupt-local").unwrap();
        let rep_tampered = cas_b.verify_cas("sri-seed42").unwrap();
        assert!(!rep_tampered.ok);
        assert!(!rep_tampered.modified.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }
}
