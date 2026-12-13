use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const DEFAULT_MAX_PREVIEW_BYTES: usize = 512 * 1024;
pub const DEFAULT_MAX_RAW_BYTES: usize = 15 * 1024 * 1024;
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
}

/// Validates and resolves a relative path safely inside `root`, rejecting traversals,
/// `.git` access, and symlinks pointing outside `root`.
pub fn resolve_safe_path(root: &Path, rel_path: &str) -> Result<PathBuf> {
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

    let mut clean_parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s == ".git" {
                    bail!("access to .git is not allowed");
                }
                clean_parts.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path traversal is not allowed");
            }
        }
    }

    if clean_parts.is_empty() {
        bail!("file path cannot be empty");
    }

    let canonical_root = root
        .canonicalize()
        .with_context(|| format!("failed resolving root {}", root.display()))?;
    let candidate = root.join(rel);
    if !candidate.exists() {
        bail!("path not found: {trimmed}");
    }
    let canonical_target = candidate
        .canonicalize()
        .with_context(|| format!("failed resolving path {trimmed}"))?;
    if !canonical_target.starts_with(&canonical_root) {
        bail!("path escapes project boundary");
    }

    Ok(canonical_target)
}

pub fn list_files(
    root: &Path,
    root_label: &str,
    dir: Option<&str>,
    query: Option<&str>,
    max_entries: usize,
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
            &mut entries,
            &mut truncated,
        )?;
        entries.sort_by(|a, b| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()));
    } else {
        for item in std::fs::read_dir(&base_dir)? {
            let Ok(item) = item else { continue };
            let name = item.file_name().to_string_lossy().into_owned();
            if is_skipped_dir_name(&name) {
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
            if is_dir && is_skipped_dir_name(&name) {
                continue;
            }
            let rel = canonical
                .strip_prefix(&canonical_root)
                .unwrap_or(&canonical)
                .to_string_lossy()
                .replace('\\', "/");
            let modified_at = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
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
        if is_skipped_dir_name(&name) {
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
            collect_matching_files(canonical_root, &canonical, needle, cap, out, truncated)?;
        } else if meta.is_file() {
            let rel = canonical
                .strip_prefix(canonical_root)
                .unwrap_or(&canonical)
                .to_string_lossy()
                .replace('\\', "/");
            if rel.to_ascii_lowercase().contains(needle) {
                let modified_at = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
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

pub fn read_file_preview(
    root: &Path,
    rel_path: &str,
    max_text_bytes: usize,
) -> Result<FileContentResponse> {
    let cap = if max_text_bytes == 0 {
        DEFAULT_MAX_PREVIEW_BYTES
    } else {
        max_text_bytes
    };
    let canonical = resolve_safe_path(root, rel_path)?;
    let meta = std::fs::metadata(&canonical)?;
    if !meta.is_file() {
        bail!("path is not a regular file: {rel_path}");
    }
    let total_bytes = meta.len();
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
    })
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

fn is_skipped_dir_name(name: &str) -> bool {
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
}
