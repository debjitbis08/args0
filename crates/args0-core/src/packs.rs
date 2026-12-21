//! Instruction packs: third-party prompt text (e.g. a vendored `AGENTS.md`) that roles opt
//! into by name. Packs are text only — never hooks, scripts or MCP servers — and are pinned
//! by a SHA-256 of their body so a silent edit or swap is detected instead of injected.
//!
//! Layout: `<dir>/<name>/pack.toml` (manifest) + `<dir>/<name>/PACK.md` (body), where `<dir>`
//! is the project's `.args0/packs` first, then the user's `~/.config/args0/packs`.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MANIFEST_FILE: &str = "pack.toml";
pub const BODY_FILE: &str = "PACK.md";
/// Packs ride along with every session start of an opted-in role, so keep them small.
pub const MAX_PACK_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackManifest {
    pub name: String,
    /// Where the text came from (git URL or local path), for attribution and updates.
    #[serde(default)]
    pub source: String,
    /// Path of the text inside `source`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Pinned commit (or other immutable revision) of `source`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// SHA-256 (hex) of `PACK.md` recorded at install/accept time.
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedPack {
    pub manifest: PackManifest,
    pub body: String,
}

impl LoadedPack {
    /// Short label recorded in the token ledger, e.g. `ponytail@2a1fe84`.
    pub fn label(&self) -> String {
        match self.manifest.rev.as_deref().filter(|r| !r.is_empty()) {
            Some(rev) => format!("{}@{}", self.manifest.name, &rev[..rev.len().min(7)]),
            None => self.manifest.name.clone(),
        }
    }
}

pub fn validate_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !ok {
        bail!("invalid pack name {name:?}: use 1-64 chars of [a-z0-9_-]");
    }
    Ok(())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn project_packs_dir(project_root: &Path) -> PathBuf {
    project_root.join(".args0").join("packs")
}

/// `~/.config/args0/packs`, next to the user config file.
pub fn user_packs_dir() -> PathBuf {
    let cfg = crate::config::args0_user_config_path();
    cfg.parent().unwrap_or(Path::new(".")).join("packs")
}

/// Directories searched in order; the project copy shadows the user copy.
pub fn search_dirs(project_root: &Path) -> Vec<PathBuf> {
    vec![project_packs_dir(project_root), user_packs_dir()]
}

/// Reads and verifies one pack directory.
pub fn load_pack_dir(dir: &Path) -> Result<LoadedPack> {
    let manifest_path = dir.join(MANIFEST_FILE);
    let raw = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("failed reading {}", manifest_path.display()))?;
    let manifest: PackManifest = toml::from_str(&raw)
        .with_context(|| format!("failed parsing {}", manifest_path.display()))?;
    validate_name(&manifest.name)?;
    let body_path = dir.join(BODY_FILE);
    let body = std::fs::read(&body_path)
        .with_context(|| format!("failed reading {}", body_path.display()))?;
    if body.len() > MAX_PACK_BYTES {
        bail!(
            "pack {:?} is {} bytes, over the {MAX_PACK_BYTES}-byte limit",
            manifest.name,
            body.len()
        );
    }
    let actual = sha256_hex(&body);
    if !actual.eq_ignore_ascii_case(manifest.sha256.trim()) {
        bail!(
            "pack {:?}: {} changed since install (sha256 {actual}, expected {}); review it and run `args0 pack accept {}`",
            manifest.name,
            body_path.display(),
            manifest.sha256.trim(),
            manifest.name
        );
    }
    let body = String::from_utf8(body)
        .with_context(|| format!("{} is not UTF-8", body_path.display()))?;
    Ok(LoadedPack { manifest, body })
}

/// Finds `name` in the search dirs and loads it.
pub fn resolve_pack(dirs: &[PathBuf], name: &str) -> Result<LoadedPack> {
    validate_name(name)?;
    for base in dirs {
        let dir = base.join(name);
        if dir.join(MANIFEST_FILE).is_file() {
            let pack = load_pack_dir(&dir)?;
            if pack.manifest.name != name {
                bail!(
                    "pack directory {} declares name {:?}",
                    dir.display(),
                    pack.manifest.name
                );
            }
            return Ok(pack);
        }
    }
    bail!("pack {name:?} is not installed (run `args0 pack list`)")
}

/// Resolves a role's packs, skipping (and reporting) ones that fail to load so a broken pack
/// never blocks a turn.
pub fn resolve_packs(dirs: &[PathBuf], names: &[String]) -> (Vec<LoadedPack>, Vec<String>) {
    let mut loaded = Vec::new();
    let mut errors = Vec::new();
    for name in names {
        if loaded.iter().any(|p: &LoadedPack| &p.manifest.name == name) {
            continue;
        }
        match resolve_pack(dirs, name) {
            Ok(pack) => loaded.push(pack),
            Err(err) => errors.push(format!("{err:#}")),
        }
    }
    (loaded, errors)
}

/// Writes a pack into `base/<name>/`, recording the body's checksum.
pub fn install_pack(base: &Path, mut manifest: PackManifest, body: &str) -> Result<PathBuf> {
    validate_name(&manifest.name)?;
    if body.len() > MAX_PACK_BYTES {
        bail!("pack body is {} bytes, over the {MAX_PACK_BYTES}-byte limit", body.len());
    }
    if body.trim().is_empty() {
        bail!("pack body is empty");
    }
    manifest.sha256 = sha256_hex(body.as_bytes());
    let dir = base.join(&manifest.name);
    std::fs::create_dir_all(&dir).with_context(|| format!("failed creating {}", dir.display()))?;
    std::fs::write(dir.join(BODY_FILE), body)?;
    std::fs::write(dir.join(MANIFEST_FILE), toml::to_string_pretty(&manifest)?)?;
    Ok(dir)
}

/// Re-pins the checksum after the user reviewed a local edit to `PACK.md`.
pub fn accept_pack(dir: &Path) -> Result<PackManifest> {
    let manifest_path = dir.join(MANIFEST_FILE);
    let raw = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("failed reading {}", manifest_path.display()))?;
    let mut manifest: PackManifest = toml::from_str(&raw)?;
    validate_name(&manifest.name)?;
    let body = std::fs::read(dir.join(BODY_FILE))?;
    if body.len() > MAX_PACK_BYTES {
        bail!("pack body is {} bytes, over the {MAX_PACK_BYTES}-byte limit", body.len());
    }
    manifest.sha256 = sha256_hex(&body);
    std::fs::write(&manifest_path, toml::to_string_pretty(&manifest)?)?;
    Ok(manifest)
}

/// Lists installed packs as `(dir, result)` across the search dirs, project first.
pub fn list_packs(dirs: &[PathBuf]) -> Vec<(PathBuf, Result<LoadedPack>)> {
    let mut out = Vec::new();
    for base in dirs {
        let Ok(entries) = std::fs::read_dir(base) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.join(MANIFEST_FILE).is_file())
            .collect();
        paths.sort();
        for path in paths {
            let loaded = load_pack_dir(&path);
            out.push((path, loaded));
        }
    }
    out
}

/// Renders packs for the system prompt. Role discipline above always wins on conflict.
pub fn render_packs(packs: &[LoadedPack]) -> String {
    if packs.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n\n## Instruction Packs\nThird-party guidance the user enabled for this role. Where it conflicts with the Role Discipline or the instruction, those win.\n",
    );
    for pack in packs {
        out.push_str("\n### Pack: ");
        out.push_str(&pack.label());
        if let Some(license) = pack.manifest.license.as_deref().filter(|l| !l.is_empty()) {
            out.push_str(" (");
            out.push_str(license);
            out.push(')');
        }
        out.push('\n');
        out.push_str(pack.body.trim());
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("args0-packs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn manifest(name: &str) -> PackManifest {
        PackManifest {
            name: name.into(),
            source: "https://example.com/repo".into(),
            path: Some("AGENTS.md".into()),
            rev: Some("2a1fe842d078cf66ec7f3e6096a8ca4279c2cad7".into()),
            license: Some("MIT".into()),
            sha256: String::new(),
        }
    }

    #[test]
    fn install_resolve_and_render() {
        let tmp = tempdir();
        let dirs = vec![tmp.as_path().join("project"), tmp.as_path().join("user")];
        install_pack(&dirs[1], manifest("ponytail"), "Write less code.\n").unwrap();
        let (packs, errors) = resolve_packs(&dirs, &["ponytail".into(), "ponytail".into()]);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].label(), "ponytail@2a1fe84");
        let rendered = render_packs(&packs);
        assert!(rendered.contains("### Pack: ponytail@2a1fe84 (MIT)\nWrite less code.\n"));
        assert!(rendered.contains("those win"));
        assert_eq!(render_packs(&[]), "");
    }

    #[test]
    fn project_pack_shadows_user_pack() {
        let tmp = tempdir();
        let dirs = vec![tmp.as_path().join("project"), tmp.as_path().join("user")];
        install_pack(&dirs[1], manifest("p"), "user copy").unwrap();
        install_pack(&dirs[0], manifest("p"), "project copy").unwrap();
        assert_eq!(resolve_pack(&dirs, "p").unwrap().body, "project copy");
    }

    #[test]
    fn edited_body_is_rejected_until_accepted() {
        let tmp = tempdir();
        let dir = install_pack(tmp.as_path(), manifest("p"), "original").unwrap();
        std::fs::write(dir.join(BODY_FILE), "tampered").unwrap();
        let dirs = vec![tmp.as_path().to_path_buf()];
        let err = resolve_pack(&dirs, "p").unwrap_err().to_string();
        assert!(err.contains("changed since install"), "{err}");
        let (packs, errors) = resolve_packs(&dirs, &["p".into()]);
        assert!(packs.is_empty());
        assert_eq!(errors.len(), 1);
        accept_pack(&dir).unwrap();
        assert_eq!(resolve_pack(&dirs, "p").unwrap().body, "tampered");
    }

    #[test]
    fn rejects_bad_names_oversize_and_missing() {
        assert!(validate_name("../etc").is_err());
        assert!(validate_name("Pony").is_err());
        assert!(validate_name("pony-tail_2").is_ok());
        let tmp = tempdir();
        let big = "x".repeat(MAX_PACK_BYTES + 1);
        assert!(install_pack(tmp.as_path(), manifest("big"), &big).is_err());
        assert!(resolve_pack(&[tmp.as_path().to_path_buf()], "nope").is_err());
    }
}
