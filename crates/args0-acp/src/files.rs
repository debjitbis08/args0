use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;
use uuid::Uuid;

pub const DEFAULT_MAX_PREVIEW_BYTES: usize = 512 * 1024;
pub const DEFAULT_MAX_RAW_BYTES: usize = 15 * 1024 * 1024;
pub const DEFAULT_MAX_WRITE_BYTES: usize = 5 * 1024 * 1024;
pub const DEFAULT_MAX_ENTRIES: usize = 500;

const SKIPPED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    "dist",
    ".next",
];

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum FileKind {
    Markdown,
    Csv,
    Tsv,
    Json,
    Jsonl,
    Image,
    Code,
    Text,
    Binary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_at: i64,
    pub kind: Option<FileKind>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileListResponse {
    pub root_label: String,
    pub dir: String,
    pub entries: Vec<FileEntry>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileContentResponse {
    pub path: String,
    pub kind: FileKind,
    pub language: Option<String>,
    pub mime_type: String,
    pub is_image: bool,
    pub is_binary: bool,
    pub content: Option<String>,
    pub line_count: usize,
    pub total_bytes: u64,
    pub truncated: bool,
    pub etag: Option<String>,
    pub modified_at: i64,
    pub editable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileSaveResponse {
    pub path: String,
    pub etag: String,
    pub modified_at: i64,
    pub total_bytes: u64,
    pub line_count: usize,
    pub kind: FileKind,
    pub language: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct GitFileStatusResponse {
    pub is_git: bool,
    pub files: HashMap<String, String>,
}

#[derive(Debug)]
pub enum FileMutationError {
    Conflict {
        message: String,
        current_etag: Option<String>,
    },
    NotFound(String),
    BadRequest(String),
    Io(anyhow::Error),
}

impl std::fmt::Display for FileMutationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict { message, .. } => write!(f, "{message}"),
            Self::NotFound(m) | Self::BadRequest(m) => write!(f, "{m}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for FileMutationError {}

impl From<std::io::Error> for FileMutationError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.into())
    }
}

impl From<anyhow::Error> for FileMutationError {
    fn from(err: anyhow::Error) -> Self {
        Self::Io(err)
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

fn modified_unix_secs(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn is_protected_state_db(norm_rel: &str) -> bool {
    norm_rel == ".args0/state.db" || norm_rel.starts_with(".args0/state.db")
}

fn validate_rel_components(rel_path: &str) -> Result<PathBuf> {
    let trimmed = rel_path.trim();
    if trimmed.is_empty() {
        bail!("file path cannot be empty");
    }
    if trimmed.contains('\0') {
        bail!("invalid NUL byte in path");
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute() {
        bail!("absolute paths are not allowed");
    }

    let mut clean_buf = PathBuf::new();
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s == ".git" {
                    bail!("access to .git is not allowed");
                }
                clean_buf.push(seg);
                parts.push(s.into_owned());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path traversal is not allowed");
            }
        }
    }

    if parts.is_empty() {
        bail!("file path cannot be empty");
    }

    let norm = parts.join("/");
    if is_protected_state_db(&norm) {
        bail!("access to .args0/state.db is not allowed");
    }

    Ok(clean_buf)
}

/// Validates and resolves a relative path safely inside `root`, rejecting traversals,
/// `.git` access, and symlinks pointing outside `root`.
pub fn resolve_safe_path(root: &Path, rel_path: &str) -> Result<PathBuf> {
    let clean_rel = validate_rel_components(rel_path)?;
    let canonical_root = root
        .canonicalize()
        .with_context(|| format!("failed resolving root {}", root.display()))?;
    let candidate = canonical_root.join(&clean_rel);
    if !candidate.exists() {
        bail!("path not found: {}", rel_path.trim());
    }
    let canonical_target = candidate
        .canonicalize()
        .with_context(|| format!("failed resolving path {}", rel_path.trim()))?;
    if !canonical_target.starts_with(&canonical_root) {
        bail!("path escapes project boundary");
    }

    Ok(canonical_target)
}

/// Validates a relative path (which may not exist yet) inside `root`, ensuring its
/// deepest existing ancestor stays within `root` and blocking `.git` / `state.db` / symlink escapes.
pub fn resolve_safe_new_path(root: &Path, rel_path: &str) -> Result<PathBuf> {
    let clean_rel = validate_rel_components(rel_path)?;
    let canonical_root = root
        .canonicalize()
        .with_context(|| format!("failed resolving root {}", root.display()))?;
    let candidate = canonical_root.join(&clean_rel);

    if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
        if meta.file_type().is_symlink() && !candidate.exists() {
            bail!("refusing to write through broken symlink");
        }
        let canonical_target = candidate
            .canonicalize()
            .with_context(|| format!("failed resolving path {}", rel_path.trim()))?;
        if !canonical_target.starts_with(&canonical_root) {
            bail!("path escapes project boundary");
        }
        return Ok(canonical_target);
    }

    // Walk upward until we hit an existing ancestor and verify it stays inside `canonical_root`.
    let mut anc = candidate.parent();
    while let Some(p) = anc {
        if p.exists() || std::fs::symlink_metadata(p).is_ok() {
            let canonical_anc = p
                .canonicalize()
                .with_context(|| format!("failed resolving ancestor {}", p.display()))?;
            if !canonical_anc.starts_with(&canonical_root) {
                bail!("path escapes project boundary");
            }
            break;
        }
        anc = p.parent();
    }

    Ok(candidate)
}

pub fn list_files(
    root: &Path,
    root_label: &str,
    dir: Option<&str>,
    query: Option<&str>,
    max_entries: usize,
) -> Result<FileListResponse> {
    list_files_with_options(root, root_label, dir, query, max_entries, false)
}

pub fn list_files_with_options(
    root: &Path,
    root_label: &str,
    dir: Option<&str>,
    query: Option<&str>,
    max_entries: usize,
    include_ignored: bool,
) -> Result<FileListResponse> {
    let cap = if max_entries == 0 {
        DEFAULT_MAX_ENTRIES
    } else {
        max_entries.min(2000)
    };
    let canonical_root = root
        .canonicalize()
        .with_context(|| format!("failed resolving root {}", root.display()))?;

    let clean_dir = dir
        .map(str::trim)
        .map(|s| s.trim_matches('/'))
        .filter(|s| !s.is_empty() && *s != ".")
        .unwrap_or("");

    let base_dir = if clean_dir.is_empty() {
        canonical_root.clone()
    } else {
        let resolved = resolve_safe_path(&canonical_root, clean_dir)?;
        if !resolved.is_dir() {
            bail!("not a directory: {clean_dir}");
        }
        resolved
    };

    let q_lower = query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let mut entries = Vec::new();
    let mut truncated = false;

    if let Some(ref needle) = q_lower {
        collect_matching_files(
            &canonical_root,
            &base_dir,
            needle,
            cap,
            include_ignored,
            &mut entries,
            &mut truncated,
        )?;
        entries.sort_by(|a, b| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()));
    } else {
        for item in std::fs::read_dir(&base_dir)? {
            let Ok(item) = item else { continue };
            let name = item.file_name().to_string_lossy().into_owned();
            if should_skip_dir_name(&name, include_ignored) {
                continue;
            }
            let path = item.path();
            let Ok(canonical) = path.canonicalize() else {
                continue;
            };
            if !canonical.starts_with(&canonical_root) {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&canonical) else {
                continue;
            };
            let is_dir = meta.is_dir();
            if is_dir && should_skip_dir_name(&name, include_ignored) {
                continue;
            }
            let rel = canonical
                .strip_prefix(&canonical_root)
                .unwrap_or(&canonical)
                .to_string_lossy()
                .replace('\\', "/");
            let modified_at = modified_unix_secs(&meta);
            let kind = if is_dir {
                None
            } else {
                Some(classify_file_kind(&rel).0)
            };
            entries.push(FileEntry {
                path: rel,
                name,
                is_dir,
                size: if is_dir { 0 } else { meta.len() },
                modified_at,
                kind,
            });
        }
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });
        if entries.len() > cap {
            entries.truncate(cap);
            truncated = true;
        }
    }

    Ok(FileListResponse {
        root_label: root_label.to_string(),
        dir: clean_dir.to_string(),
        entries,
        truncated,
    })
}

fn collect_matching_files(
    canonical_root: &Path,
    cur_dir: &Path,
    needle: &str,
    cap: usize,
    include_ignored: bool,
    out: &mut Vec<FileEntry>,
    truncated: &mut bool,
) -> Result<()> {
    let Ok(rd) = std::fs::read_dir(cur_dir) else {
        return Ok(());
    };
    for item in rd {
        if out.len() >= cap {
            *truncated = true;
            return Ok(());
        }
        let Ok(item) = item else { continue };
        let name = item.file_name().to_string_lossy().into_owned();
        if should_skip_dir_name(&name, include_ignored) {
            continue;
        }
        let path = item.path();
        let Ok(canonical) = path.canonicalize() else {
            continue;
        };
        if !canonical.starts_with(canonical_root) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&canonical) else {
            continue;
        };
        if meta.is_dir() {
            collect_matching_files(
                canonical_root,
                &canonical,
                needle,
                cap,
                include_ignored,
                out,
                truncated,
            )?;
        } else if meta.is_file() {
            let rel = canonical
                .strip_prefix(canonical_root)
                .unwrap_or(&canonical)
                .to_string_lossy()
                .replace('\\', "/");
            if rel.to_ascii_lowercase().contains(needle) {
                let modified_at = modified_unix_secs(&meta);
                out.push(FileEntry {
                    kind: Some(classify_file_kind(&rel).0),
                    path: rel,
                    name,
                    is_dir: false,
                    size: meta.len(),
                    modified_at,
                });
            }
        }
    }
    Ok(())
}

const NOISY_GENERATED_PREVIEW_CAP_BYTES: usize = 4096;

/// Returns `true` for lockfiles, build outputs, and minified/sourcemap bundles
/// that waste context tokens when read in full.
pub fn is_noisy_generated_path(rel_path: &str) -> bool {
    let norm = rel_path.trim().trim_start_matches("./").replace('\\', "/");
    let lower = norm.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    if matches!(
        file_name,
        "cargo.lock" | "pnpm-lock.yaml" | "package-lock.json" | "yarn.lock"
    ) {
        return true;
    }
    if file_name.ends_with(".min.js")
        || file_name.ends_with(".min.css")
        || file_name.ends_with(".map")
    {
        return true;
    }
    lower.starts_with("target/")
        || lower.contains("/target/")
        || lower.starts_with("web/dist/")
        || lower.contains("/web/dist/")
        || lower.starts_with("dist/")
        || lower.contains("/dist/")
}

pub fn read_file_preview(
    root: &Path,
    rel_path: &str,
    max_text_bytes: usize,
) -> Result<FileContentResponse> {
    let mut cap = if max_text_bytes == 0 {
        DEFAULT_MAX_PREVIEW_BYTES
    } else {
        max_text_bytes
    };
    if is_noisy_generated_path(rel_path) && cap > NOISY_GENERATED_PREVIEW_CAP_BYTES {
        cap = NOISY_GENERATED_PREVIEW_CAP_BYTES;
    }
    let canonical = resolve_safe_path(root, rel_path)?;
    let meta = std::fs::metadata(&canonical)?;
    if !meta.is_file() {
        bail!("path is not a regular file: {rel_path}");
    }
    let total_bytes = meta.len();
    let modified_at = modified_unix_secs(&meta);
    let norm_path = rel_path.trim().trim_start_matches("./").replace('\\', "/");
    let (kind, language, mime_type) = classify_file_kind(&norm_path);

    if kind == FileKind::Image {
        return Ok(FileContentResponse {
            path: norm_path,
            kind,
            language,
            mime_type: mime_type.to_string(),
            is_image: true,
            is_binary: false,
            content: None,
            line_count: 0,
            total_bytes,
            truncated: false,
            etag: None,
            modified_at,
            editable: false,
        });
    }

    let mut f = File::open(&canonical)?;
    let mut buf = Vec::with_capacity((cap + 1).min(total_bytes as usize + 1));
    let mut limited = (&mut f).take((cap + 1) as u64);
    limited.read_to_end(&mut buf)?;

    let probe_len = buf.len().min(8192);
    if buf[..probe_len].contains(&0) {
        return Ok(FileContentResponse {
            path: norm_path,
            kind: FileKind::Binary,
            language: None,
            mime_type: "application/octet-stream".to_string(),
            is_image: false,
            is_binary: true,
            content: None,
            line_count: 0,
            total_bytes,
            truncated: false,
            etag: None,
            modified_at,
            editable: false,
        });
    }

    let truncated = buf.len() > cap || total_bytes > cap as u64;
    let slice_len = buf.len().min(cap);
    let mut valid_len = slice_len;
    if truncated {
        // Trim back up to 3 bytes if we split a multi-byte UTF-8 character at `cap`.
        for back in 0..=3.min(valid_len) {
            let candidate = &buf[..valid_len - back];
            if std::str::from_utf8(candidate).is_ok() {
                valid_len -= back;
                break;
            }
        }
    }

    let text = String::from_utf8_lossy(&buf[..valid_len]).into_owned();
    let line_count = text.lines().count();
    let (etag, editable) = if truncated {
        (None, false)
    } else {
        (Some(sha256_hex(&buf)), true)
    };

    Ok(FileContentResponse {
        path: norm_path,
        kind,
        language,
        mime_type: mime_type.to_string(),
        is_image: false,
        is_binary: false,
        content: Some(text),
        line_count,
        total_bytes,
        truncated,
        etag,
        modified_at,
        editable,
    })
}

fn atomic_write_bytes(
    parent: &Path,
    target: &Path,
    bytes: &[u8],
    preserve_perms: Option<std::fs::Permissions>,
) -> std::io::Result<()> {
    let tmp_path = parent.join(format!(".args0-tmp-{}", Uuid::new_v4()));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        if let Some(perms) = preserve_perms {
            let _ = std::fs::set_permissions(&tmp_path, perms);
        }
        std::fs::rename(&tmp_path, target)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}

fn build_file_entry(canonical_root: &Path, path: &Path) -> Result<FileEntry> {
    let meta = std::fs::metadata(path)?;
    let is_dir = meta.is_dir();
    let rel = path
        .strip_prefix(canonical_root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| rel.clone());
    let modified_at = modified_unix_secs(&meta);
    let kind = if is_dir {
        None
    } else {
        Some(classify_file_kind(&rel).0)
    };
    Ok(FileEntry {
        path: rel,
        name,
        is_dir,
        size: if is_dir { 0 } else { meta.len() },
        modified_at,
        kind,
    })
}

pub fn write_file_content(
    root: &Path,
    rel_path: &str,
    content: &str,
    expected_etag: Option<&str>,
    force: bool,
    create_parents: bool,
) -> std::result::Result<FileSaveResponse, FileMutationError> {
    if content.len() > DEFAULT_MAX_WRITE_BYTES {
        return Err(FileMutationError::BadRequest(format!(
            "content exceeds maximum write limit ({} bytes > {} bytes)",
            content.len(),
            DEFAULT_MAX_WRITE_BYTES
        )));
    }
    let canonical_root = root
        .canonicalize()
        .map_err(|e| FileMutationError::BadRequest(format!("invalid root: {e}")))?;
    let target = resolve_safe_new_path(&canonical_root, rel_path)
        .map_err(|e| FileMutationError::BadRequest(e.to_string()))?;

    let mut preserve_perms = None;
    if target.exists() {
        let meta = std::fs::metadata(&target)?;
        if meta.is_dir() {
            return Err(FileMutationError::BadRequest(format!(
                "path is a directory: {rel_path}"
            )));
        }
        preserve_perms = Some(meta.permissions());
        if !force {
            if let Some(expected) = expected_etag {
                let existing = std::fs::read(&target)?;
                let current_etag = sha256_hex(&existing);
                if current_etag != expected {
                    return Err(FileMutationError::Conflict {
                        message: "file modified on disk since it was opened".to_string(),
                        current_etag: Some(current_etag),
                    });
                }
            }
        }
    }

    let parent = target
        .parent()
        .ok_or_else(|| FileMutationError::BadRequest("invalid target parent".to_string()))?;
    if !parent.exists() {
        if create_parents {
            std::fs::create_dir_all(parent)?;
        } else {
            return Err(FileMutationError::NotFound(format!(
                "parent directory not found for {rel_path}"
            )));
        }
    }
    let canonical_parent = parent
        .canonicalize()
        .map_err(|e| FileMutationError::BadRequest(format!("invalid parent: {e}")))?;
    if !canonical_parent.starts_with(&canonical_root) {
        return Err(FileMutationError::BadRequest(
            "path escapes project boundary".to_string(),
        ));
    }

    let bytes = content.as_bytes();
    atomic_write_bytes(&canonical_parent, &target, bytes, preserve_perms)?;

    let meta = std::fs::metadata(&target)?;
    let norm_path = target
        .strip_prefix(&canonical_root)
        .unwrap_or(&target)
        .to_string_lossy()
        .replace('\\', "/");
    let (kind, language, _) = classify_file_kind(&norm_path);

    Ok(FileSaveResponse {
        path: norm_path,
        etag: sha256_hex(bytes),
        modified_at: modified_unix_secs(&meta),
        total_bytes: meta.len(),
        line_count: content.lines().count(),
        kind,
        language,
    })
}

pub fn create_entry(
    root: &Path,
    rel_path: &str,
    is_dir: bool,
    content: Option<&str>,
) -> std::result::Result<FileEntry, FileMutationError> {
    if let Some(text) = content {
        if text.len() > DEFAULT_MAX_WRITE_BYTES {
            return Err(FileMutationError::BadRequest(format!(
                "content exceeds maximum write limit ({} bytes > {} bytes)",
                text.len(),
                DEFAULT_MAX_WRITE_BYTES
            )));
        }
    }
    let canonical_root = root
        .canonicalize()
        .map_err(|e| FileMutationError::BadRequest(format!("invalid root: {e}")))?;
    let target = resolve_safe_new_path(&canonical_root, rel_path)
        .map_err(|e| FileMutationError::BadRequest(e.to_string()))?;

    if target.exists() || std::fs::symlink_metadata(&target).is_ok() {
        return Err(FileMutationError::Conflict {
            message: format!("path already exists: {}", rel_path.trim()),
            current_etag: None,
        });
    }

    if is_dir {
        std::fs::create_dir_all(&target)?;
        let canonical_target = target.canonicalize()?;
        if !canonical_target.starts_with(&canonical_root) {
            return Err(FileMutationError::BadRequest(
                "path escapes project boundary".to_string(),
            ));
        }
        return build_file_entry(&canonical_root, &canonical_target).map_err(Into::into);
    }

    let parent = target
        .parent()
        .ok_or_else(|| FileMutationError::BadRequest("invalid target parent".to_string()))?;
    if !parent.exists() {
        std::fs::create_dir_all(parent)?;
    }
    let canonical_parent = parent
        .canonicalize()
        .map_err(|e| FileMutationError::BadRequest(format!("invalid parent: {e}")))?;
    if !canonical_parent.starts_with(&canonical_root) {
        return Err(FileMutationError::BadRequest(
            "path escapes project boundary".to_string(),
        ));
    }

    atomic_write_bytes(&canonical_parent, &target, content.unwrap_or("").as_bytes(), None)?;
    build_file_entry(&canonical_root, &target).map_err(Into::into)
}

pub fn rename_entry(
    root: &Path,
    from: &str,
    to: &str,
) -> std::result::Result<FileEntry, FileMutationError> {
    let canonical_root = root
        .canonicalize()
        .map_err(|e| FileMutationError::BadRequest(format!("invalid root: {e}")))?;
    let from_path = resolve_safe_path(&canonical_root, from).map_err(|e| {
        let msg = e.to_string();
        if msg.contains("path not found") {
            FileMutationError::NotFound(msg)
        } else {
            FileMutationError::BadRequest(msg)
        }
    })?;
    let to_path = resolve_safe_new_path(&canonical_root, to)
        .map_err(|e| FileMutationError::BadRequest(e.to_string()))?;

    if to_path.exists() || std::fs::symlink_metadata(&to_path).is_ok() {
        return Err(FileMutationError::Conflict {
            message: format!("destination already exists: {}", to.trim()),
            current_etag: None,
        });
    }

    if from_path.is_dir() && to_path.starts_with(&from_path) {
        return Err(FileMutationError::BadRequest(
            "cannot move directory into itself".to_string(),
        ));
    }

    let parent = to_path
        .parent()
        .ok_or_else(|| FileMutationError::BadRequest("invalid destination parent".to_string()))?;
    if !parent.exists() {
        std::fs::create_dir_all(parent)?;
    }
    let canonical_parent = parent
        .canonicalize()
        .map_err(|e| FileMutationError::BadRequest(format!("invalid destination parent: {e}")))?;
    if !canonical_parent.starts_with(&canonical_root) {
        return Err(FileMutationError::BadRequest(
            "destination escapes project boundary".to_string(),
        ));
    }

    std::fs::rename(&from_path, &to_path)?;
    build_file_entry(&canonical_root, &to_path).map_err(Into::into)
}

pub fn delete_entry(
    root: &Path,
    rel_path: &str,
    recursive: bool,
) -> std::result::Result<(), FileMutationError> {
    let canonical_root = root
        .canonicalize()
        .map_err(|e| FileMutationError::BadRequest(format!("invalid root: {e}")))?;
    let clean_rel = validate_rel_components(rel_path)
        .map_err(|e| FileMutationError::BadRequest(e.to_string()))?;
    let raw_target = canonical_root.join(&clean_rel);

    let meta = match std::fs::symlink_metadata(&raw_target) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(FileMutationError::NotFound(format!(
                "path not found: {}",
                rel_path.trim()
            )));
        }
        Err(e) => return Err(FileMutationError::Io(e.into())),
    };

    if meta.file_type().is_symlink() {
        let parent = raw_target
            .parent()
            .and_then(|p| p.canonicalize().ok())
            .ok_or_else(|| FileMutationError::BadRequest("invalid symlink parent".to_string()))?;
        if !parent.starts_with(&canonical_root) {
            return Err(FileMutationError::BadRequest(
                "path escapes project boundary".to_string(),
            ));
        }
        std::fs::remove_file(&raw_target)?;
        return Ok(());
    }

    let canonical_target = resolve_safe_path(&canonical_root, rel_path)
        .map_err(|e| FileMutationError::BadRequest(e.to_string()))?;
    if canonical_target == canonical_root {
        return Err(FileMutationError::BadRequest(
            "cannot delete workspace root".to_string(),
        ));
    }
    if canonical_target.is_dir() {
        if recursive {
            std::fs::remove_dir_all(&canonical_target)?;
        } else {
            std::fs::remove_dir(&canonical_target).map_err(|e| {
                if e.kind() == std::io::ErrorKind::DirectoryNotEmpty {
                    FileMutationError::BadRequest(format!(
                        "directory is not empty: {}",
                        rel_path.trim()
                    ))
                } else {
                    FileMutationError::Io(e.into())
                }
            })?;
        }
    } else {
        std::fs::remove_file(&canonical_target)?;
    }

    Ok(())
}

pub fn git_status_map(root: &Path) -> GitFileStatusResponse {
    git_status_map_with_excludes(root, None)
}

pub fn git_status_map_with_excludes(
    root: &Path,
    excludes_file: Option<&Path>,
) -> GitFileStatusResponse {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(root);
    if let Some(path) = excludes_file {
        let mut opt = std::ffi::OsString::from("core.excludesFile=");
        opt.push(path.as_os_str());
        cmd.arg("-c").arg(opt);
    }
    let output = match cmd.args(["status", "--porcelain=v1", "-uall"]).output() {
        Ok(o) => o,
        Err(_) => return GitFileStatusResponse::default(),
    };

    if !output.status.success() {
        return GitFileStatusResponse::default();
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut files = HashMap::new();
    for line in stdout.lines() {
        if line.len() < 4 {
            continue;
        }
        let xy = &line[..2];
        let raw_path = &line[3..];
        let path_part = if (xy.starts_with('R') || xy.starts_with('C')) && raw_path.contains(" -> ")
        {
            raw_path.rsplit_once(" -> ").map(|(_, new)| new).unwrap_or(raw_path)
        } else {
            raw_path
        };
        let unquoted = path_part.trim();
        let clean = if unquoted.starts_with('"') && unquoted.ends_with('"') && unquoted.len() >= 2 {
            unquoted[1..unquoted.len() - 1]
                .replace("\\\"", "\"")
                .replace("\\\\", "\\")
        } else {
            unquoted.to_string()
        };
        let norm = clean.replace('\\', "/");
        if norm.is_empty() {
            continue;
        }
        let code = if xy == "??" {
            "??".to_string()
        } else {
            xy.trim().to_string()
        };
        if !code.is_empty() {
            files.insert(norm, code);
        }
    }

    GitFileStatusResponse {
        is_git: true,
        files,
    }
}

pub fn read_file_raw(
    root: &Path,
    rel_path: &str,
    max_bytes: usize,
) -> Result<(Vec<u8>, &'static str)> {
    let cap = if max_bytes == 0 {
        DEFAULT_MAX_RAW_BYTES
    } else {
        max_bytes
    };
    let canonical = resolve_safe_path(root, rel_path)?;
    let meta = std::fs::metadata(&canonical)?;
    if !meta.is_file() {
        bail!("path is not a regular file: {rel_path}");
    }
    if meta.len() > cap as u64 {
        bail!(
            "file exceeds raw size limit ({} bytes > {} bytes)",
            meta.len(),
            cap
        );
    }
    let bytes = std::fs::read(&canonical)?;
    let (_, _, mime_type) = classify_file_kind(rel_path);
    Ok((bytes, mime_type))
}

fn should_skip_dir_name(name: &str, include_ignored: bool) -> bool {
    if name == ".git" {
        return true;
    }
    if include_ignored {
        return false;
    }
    SKIPPED_DIRS.contains(&name)
}

pub fn classify_file_kind(path: &str) -> (FileKind, Option<String>, &'static str) {
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("md" | "markdown" | "mdx") => (
            FileKind::Markdown,
            Some("markdown".into()),
            "text/markdown; charset=utf-8",
        ),
        Some("csv") => (FileKind::Csv, Some("csv".into()), "text/csv; charset=utf-8"),
        Some("tsv") => (
            FileKind::Tsv,
            Some("tsv".into()),
            "text/tab-separated-values; charset=utf-8",
        ),
        Some("json") => (
            FileKind::Json,
            Some("json".into()),
            "application/json; charset=utf-8",
        ),
        Some("jsonl" | "ndjson") => (
            FileKind::Jsonl,
            Some("jsonl".into()),
            "application/x-ndjson; charset=utf-8",
        ),
        Some("png") => (FileKind::Image, None, "image/png"),
        Some("jpg" | "jpeg") => (FileKind::Image, None, "image/jpeg"),
        Some("webp") => (FileKind::Image, None, "image/webp"),
        Some("gif") => (FileKind::Image, None, "image/gif"),
        Some("svg") => (FileKind::Image, Some("svg".into()), "image/svg+xml"),
        Some("rs") => (FileKind::Code, Some("rust".into()), "text/plain; charset=utf-8"),
        Some("py") => (
            FileKind::Code,
            Some("python".into()),
            "text/plain; charset=utf-8",
        ),
        Some("ts" | "tsx") => (
            FileKind::Code,
            Some("typescript".into()),
            "text/plain; charset=utf-8",
        ),
        Some("js" | "jsx" | "mjs") => (
            FileKind::Code,
            Some("javascript".into()),
            "text/plain; charset=utf-8",
        ),
        Some("toml") => (FileKind::Code, Some("toml".into()), "text/plain; charset=utf-8"),
        Some("yaml" | "yml") => (FileKind::Code, Some("yaml".into()), "text/plain; charset=utf-8"),
        Some("sh" | "bash" | "zsh") => {
            (FileKind::Code, Some("bash".into()), "text/plain; charset=utf-8")
        }
        Some("css") => (FileKind::Code, Some("css".into()), "text/css; charset=utf-8"),
        Some("html" | "htm") => (
            FileKind::Code,
            Some("html".into()),
            "text/html; charset=utf-8",
        ),
        Some("sql") => (FileKind::Code, Some("sql".into()), "text/plain; charset=utf-8"),
        Some("c" | "h" | "cpp" | "hpp" | "go" | "java" | "r" | "jl") => (
            FileKind::Code,
            ext,
            "text/plain; charset=utf-8",
        ),
        Some("txt" | "log" | "cfg" | "ini" | "env") | None => {
            (FileKind::Text, None, "text/plain; charset=utf-8")
        }
        Some(_) => (FileKind::Text, None, "text/plain; charset=utf-8"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn rejects_traversal_git_and_escaping_symlinks() {
        let root = std::env::temp_dir().join(format!("args0-files-sec-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let outside = root.join("secret.txt");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join(".git/config"), "secret").unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
        std::fs::write(&outside, "outside-secret").unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, repo.join("escape.txt")).unwrap();

        assert!(resolve_safe_path(&repo, "../secret.txt").is_err());
        assert!(resolve_safe_path(&repo, "/etc/passwd").is_err());
        assert!(resolve_safe_path(&repo, ".git/config").is_err());
        #[cfg(unix)]
        assert!(resolve_safe_path(&repo, "escape.txt").is_err());

        let ok = resolve_safe_path(&repo, "src/lib.rs").unwrap();
        assert!(ok.ends_with("src/lib.rs"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lists_skips_heavy_dirs_and_previews_text_binary_and_images() {
        let root = std::env::temp_dir().join(format!("args0-files-read-{}", Uuid::new_v4()));
        std::fs::create_dir_all(root.join("reports")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();

        std::fs::write(root.join("reports/summary.md"), "# Gate\n\nPassed\n").unwrap();
        std::fs::write(root.join("reports/metrics.csv"), "seed,acc\n42,0.95\n").unwrap();
        std::fs::write(root.join("reports/plot.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(root.join("reports/weights.bin"), b"\x00\x01\x02\x03").unwrap();
        std::fs::write(root.join("target/debug/out.txt"), "ignored").unwrap();
        std::fs::write(root.join("node_modules/pkg/index.js"), "ignored").unwrap();

        let top = list_files(&root, "repo", None, None, 100).unwrap();
        assert_eq!(top.entries.len(), 1);
        assert_eq!(top.entries[0].path, "reports");
        assert!(top.entries[0].is_dir);

        let search = list_files(&root, "repo", None, Some("summary"), 100).unwrap();
        assert_eq!(search.entries.len(), 1);
        assert_eq!(search.entries[0].path, "reports/summary.md");

        let md = read_file_preview(&root, "reports/summary.md", 10).unwrap();
        assert_eq!(md.kind, FileKind::Markdown);
        assert!(md.truncated);
        assert_eq!(md.content.as_deref(), Some("# Gate\n\nPa"));

        let img = read_file_preview(&root, "reports/plot.png", 0).unwrap();
        assert!(img.is_image);
        assert_eq!(img.mime_type, "image/png");
        assert!(img.content.is_none());

        let bin = read_file_preview(&root, "reports/weights.bin", 0).unwrap();
        assert!(bin.is_binary);
        assert_eq!(bin.kind, FileKind::Binary);

        let (raw_bytes, mime) = read_file_raw(&root, "reports/plot.png", 0).unwrap();
        assert_eq!(mime, "image/png");
        assert!(raw_bytes.starts_with(b"\x89PNG"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn writes_with_etag_creates_renames_deletes_and_reads_git_status() {
        let base = std::env::temp_dir().join(format!("args0-files-mut-{}", Uuid::new_v4()));
        let repo = base.join("repo");
        let outside = base.join("outside.txt");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("target")).unwrap();
        std::fs::write(&outside, "secret").unwrap();
        std::fs::write(repo.join("README.md"), "# initial\n").unwrap();
        std::fs::write(repo.join("target/build.log"), "ignored-dir").unwrap();

        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&["init"]);
        run_git(&["add", "README.md"]);
        run_git(&[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "init",
        ]);

        // Preview includes etag and editable=true; truncated has etag=None and editable=false.
        let readme = read_file_preview(&repo, "README.md", 0).unwrap();
        assert!(readme.editable);
        let etag1 = readme.etag.clone().expect("etag should be present");
        let trunc = read_file_preview(&repo, "README.md", 4).unwrap();
        assert!(trunc.truncated);
        assert!(!trunc.editable);
        assert!(trunc.etag.is_none());

        // Write with matching etag succeeds and returns updated etag.
        let saved = write_file_content(
            &repo,
            "README.md",
            "# updated\n",
            Some(&etag1),
            false,
            false,
        )
        .unwrap();
        assert_ne!(saved.etag, etag1);

        // Stale etag triggers Conflict with current_etag, force=true overrides.
        match write_file_content(&repo, "README.md", "# stale\n", Some(&etag1), false, false) {
            Err(FileMutationError::Conflict { current_etag, .. }) => {
                assert_eq!(current_etag.as_deref(), Some(saved.etag.as_str()));
            }
            other => panic!("expected Conflict, got {other:?}"),
        }
        let forced =
            write_file_content(&repo, "README.md", "# forced\n", Some(&etag1), true, false)
                .unwrap();
        assert_eq!(
            std::fs::read_to_string(repo.join("README.md")).unwrap(),
            "# forced\n"
        );
        assert_ne!(forced.etag, saved.etag);

        // Security checks block traversal, .git, .args0/state.db, and escaping symlinks.
        assert!(write_file_content(&repo, "../outside.txt", "bad", None, true, true).is_err());
        assert!(write_file_content(&repo, ".git/config", "bad", None, true, true).is_err());
        assert!(
            write_file_content(&repo, ".args0/state.db-wal", "bad", None, true, true).is_err()
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, repo.join("escape.txt")).unwrap();
            assert!(write_file_content(&repo, "escape.txt", "bad", None, true, false).is_err());
        }

        // Create dir and file, reject duplicates, rename, reject dir-into-self, delete.
        let created_dir = create_entry(&repo, "src/nested", true, None).unwrap();
        assert!(created_dir.is_dir);
        let created_file =
            create_entry(&repo, "src/nested/mod.rs", false, Some("pub fn x() {}\n")).unwrap();
        assert!(!created_file.is_dir);
        assert!(matches!(
            create_entry(&repo, "src/nested/mod.rs", false, None),
            Err(FileMutationError::Conflict { .. })
        ));

        let renamed = rename_entry(&repo, "src/nested/mod.rs", "src/nested/lib.rs").unwrap();
        assert_eq!(renamed.path, "src/nested/lib.rs");
        assert!(rename_entry(&repo, "src/nested", "src/nested/sub").is_err());

        // Non-empty directory requires recursive=true.
        assert!(delete_entry(&repo, "src/nested", false).is_err());
        delete_entry(&repo, "src/nested", true).unwrap();
        assert!(!repo.join("src/nested").exists());

        // list_files_with_options respects include_ignored while always hiding .git.
        let normal_list = list_files_with_options(&repo, "repo", None, None, 100, false).unwrap();
        assert!(!normal_list.entries.iter().any(|e| e.name == "target"));
        let ignored_list = list_files_with_options(&repo, "repo", None, None, 100, true).unwrap();
        assert!(ignored_list.entries.iter().any(|e| e.name == "target"));
        assert!(!ignored_list.entries.iter().any(|e| e.name == ".git"));

        // git_status_map reports modified + untracked files.
        create_entry(&repo, "src/new_file.rs", false, Some("// hi\n")).unwrap();
        let status = git_status_map(&repo);
        assert!(status.is_git);
        assert_eq!(status.files.get("README.md").map(String::as_str), Some("M"));
        assert_eq!(
            status.files.get("src/new_file.rs").map(String::as_str),
            Some("??")
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn noisy_generated_paths_are_detected_and_preview_capped() {
        assert!(is_noisy_generated_path("Cargo.lock"));
        assert!(is_noisy_generated_path("web/pnpm-lock.yaml"));
        assert!(is_noisy_generated_path("target/debug/foo.d"));
        assert!(is_noisy_generated_path("web/dist/assets/index.min.js"));
        assert!(is_noisy_generated_path("bundle.js.map"));
        assert!(!is_noisy_generated_path("src/main.rs"));

        let base = std::env::temp_dir().join(format!("args0-lock-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let big_lock = "# Cargo.lock\n".repeat(1000);
        std::fs::write(base.join("Cargo.lock"), &big_lock).unwrap();

        let preview = read_file_preview(&base, "Cargo.lock", 0).unwrap();
        assert!(preview.truncated);
        assert!(preview.content.unwrap().len() <= NOISY_GENERATED_PREVIEW_CAP_BYTES);

        let _ = std::fs::remove_dir_all(&base);
    }
}
