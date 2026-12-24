use crate::client::binary_exists;
use anyhow::{Context, Result};
use args0_core::config::AcpCommandSpec;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use uuid::Uuid;

const NPM_INSTALL_TIMEOUT: Duration = Duration::from_secs(120);

pub const DEFAULT_REGISTRY_URL: &str =
    "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RegistryIndex {
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub agents: Vec<RegistryAgent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryAgent {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub repository: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub distribution: RegistryDistribution,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RegistryDistribution {
    #[serde(default)]
    pub binary: HashMap<String, BinaryTarget>,
    #[serde(default)]
    pub npx: Option<PackageRunner>,
    #[serde(default)]
    pub uvx: Option<PackageRunner>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryTarget {
    pub archive: String,
    pub cmd: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageRunner {
    pub package: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

/// Clean UI-facing view of an ACP Registry entry (delivery details remain internal).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryAgentView {
    pub id: String,
    pub provider_key: String,
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub repository: Option<String>,
    pub supported_on_platform: bool,
    pub installed: bool,
    pub connected: bool,
    /// Version `program` runs from; `None` when args0 does not manage that binary.
    pub installed_version: Option<String>,
    pub update_available: bool,
}

pub fn current_platform_key() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        other => other,
    };
    format!("{os}-{arch}")
}

pub fn registry_id_to_provider_key(id: &str) -> String {
    args0_core::config::registry_id_to_provider_key(id)
}

pub fn builtin_fallback_registry() -> RegistryIndex {
    RegistryIndex {
        version: Some("fallback".into()),
        agents: vec![
            RegistryAgent {
                id: "antigravity-acp".into(),
                name: "Antigravity".into(),
                version: None,
                description: Some("Google Antigravity ACP agent (`agy acp`).".into()),
                repository: None,
                icon: None,
                distribution: RegistryDistribution::default(),
            },
            RegistryAgent {
                id: "claude-acp".into(),
                name: "Claude Code".into(),
                version: None,
                description: Some(
                    "Anthropic Claude Code via official ACP adapter (@agentclientprotocol/claude-agent-acp)."
                        .into(),
                ),
                repository: Some("https://github.com/agentclientprotocol/claude-agent-acp".into()),
                icon: None,
                distribution: RegistryDistribution {
                    binary: HashMap::new(),
                    npx: Some(PackageRunner {
                        package: "@agentclientprotocol/claude-agent-acp".into(),
                        args: vec![],
                        env: HashMap::new(),
                    }),
                    uvx: None,
                },
            },
            RegistryAgent {
                id: "codex-acp".into(),
                name: "Codex".into(),
                version: None,
                description: Some(
                    "OpenAI Codex CLI via official ACP adapter (@agentclientprotocol/codex-acp)."
                        .into(),
                ),
                repository: Some("https://github.com/agentclientprotocol/codex-acp".into()),
                icon: None,
                distribution: RegistryDistribution {
                    binary: HashMap::new(),
                    npx: Some(PackageRunner {
                        package: "@agentclientprotocol/codex-acp".into(),
                        args: vec![],
                        env: HashMap::new(),
                    }),
                    uvx: None,
                },
            },
        ],
    }
}

pub fn agent_supported_on_platform(agent: &RegistryAgent) -> bool {
    if registry_id_to_provider_key(&agent.id) == "agy" && binary_exists("agy") {
        return true;
    }
    let plat = current_platform_key();
    agent.distribution.binary.contains_key(&plat)
        || agent.distribution.npx.is_some()
        || agent.distribution.uvx.is_some()
}

pub fn has_cached_install(agent: &RegistryAgent, agents_dir: &Path) -> bool {
    let id_dir = agents_dir.join(sanitize_segment(&agent.id));
    if !id_dir.is_dir() {
        return false;
    }
    if let Some(target) = agent.distribution.binary.get(&current_platform_key()) {
        let ver_dir = id_dir.join(sanitize_segment(agent.version.as_deref().unwrap_or("latest")));
        if find_installed_binary(&ver_dir, &target.cmd).is_some() {
            return true;
        }
    }
    if let Some(npx_dist) = &agent.distribution.npx {
        let ver_dir = id_dir.join(npm_version_segment(agent, &npx_dist.package));
        if find_installed_npm_bin(&ver_dir, &npx_dist.package).is_some() {
            return true;
        }
    }
    false
}

/// Version directory under `agents_dir` that the configured `program` runs from.
pub fn installed_version(agent: &RegistryAgent, program: &str, agents_dir: &Path) -> Option<String> {
    let rel = Path::new(program)
        .strip_prefix(agents_dir.join(sanitize_segment(&agent.id)))
        .ok()?;
    Some(rel.iter().next()?.to_string_lossy().into_owned())
}

pub fn update_available(agent: &RegistryAgent, installed: Option<&str>) -> bool {
    match (agent.version.as_deref(), installed) {
        (Some(latest), Some(installed)) => sanitize_segment(latest) != installed,
        _ => false,
    }
}

/// Fetches the ACP Registry JSON (`file://` or `http(s)://`), caching the last successful
/// fetch locally and falling back to cache or built-in defaults if offline.
pub async fn fetch_registry(url: &str, cache_dir: &Path) -> (RegistryIndex, bool, Option<String>) {
    let cache_path = cache_dir.join("registry-cache.json");

    if let Some(local) = url.strip_prefix("file://") {
        match std::fs::read_to_string(local)
            .context("failed reading local registry file")
            .and_then(|s| serde_json::from_str::<RegistryIndex>(&s).map_err(Into::into))
        {
            Ok(idx) => {
                let _ = write_cache(&cache_path, &idx);
                return (idx, true, None);
            }
            Err(err) => {
                return fallback_registry(
                    &cache_path,
                    format!("Failed reading registry `{url}`: {err}"),
                );
            }
        }
    }

    let output = Command::new("curl")
        .args([
            "-fsSL",
            "--connect-timeout",
            "5",
            "--max-time",
            "15",
            url,
        ])
        .output()
        .await;

    match output {
        Ok(out) if out.status.success() => {
            match serde_json::from_slice::<RegistryIndex>(&out.stdout) {
                Ok(idx) => {
                    let _ = write_cache(&cache_path, &idx);
                    (idx, true, None)
                }
                Err(err) => fallback_registry(
                    &cache_path,
                    format!("Invalid ACP registry JSON: {err}"),
                ),
            }
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let reason = if stderr.is_empty() {
                format!("HTTP fetch failed with {}", out.status)
            } else {
                stderr
            };
            fallback_registry(&cache_path, format!("Offline or unreachable registry ({reason})"))
        }
        Err(err) => fallback_registry(&cache_path, format!("Failed running curl: {err}")),
    }
}

fn write_cache(cache_path: &Path, idx: &RegistryIndex) -> Result<()> {
    if let Some(parent) = cache_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(idx)?;
    std::fs::write(cache_path, json)?;
    Ok(())
}

fn fallback_registry(cache_path: &Path, warning: String) -> (RegistryIndex, bool, Option<String>) {
    if let Ok(raw) = std::fs::read_to_string(cache_path) {
        if let Ok(cached) = serde_json::from_str::<RegistryIndex>(&raw) {
            return (
                cached,
                false,
                Some(format!("{warning}; showing cached ACP registry.")),
            );
        }
    }
    (
        builtin_fallback_registry(),
        false,
        Some(format!("{warning}; showing built-in agent catalog.")),
    )
}

/// Installs or resolves a registry agent invisibly:
/// 1. Uses native `agy acp` if connecting Antigravity and `agy` is on `PATH`.
/// 2. Prefers a native platform `binary` archive cached under `agents_dir`.
/// 3. Falls back transparently to an installed binary or `npx` / `uvx` runner.
pub async fn install_registry_agent(
    agent: &RegistryAgent,
    agents_dir: &Path,
) -> Result<AcpCommandSpec> {
    let provider_key = registry_id_to_provider_key(&agent.id);
    if provider_key == "agy" && binary_exists("agy") {
        return Ok(AcpCommandSpec {
            program: "agy".into(),
            args: vec!["acp".into()],
            env: HashMap::new(),
        });
    }

    let plat = current_platform_key();
    if let Some(target) = agent.distribution.binary.get(&plat) {
        let id_seg = sanitize_segment(&agent.id);
        let ver_seg = sanitize_segment(agent.version.as_deref().unwrap_or("latest"));
        let install_dir = agents_dir.join(&id_seg).join(&ver_seg);

        if let Some(existing_bin) = find_installed_binary(&install_dir, &target.cmd) {
            return Ok(AcpCommandSpec {
                program: existing_bin.to_string_lossy().into_owned(),
                args: target.args.clone(),
                env: target.env.clone(),
            });
        }

        std::fs::create_dir_all(agents_dir)?;
        let uid = Uuid::new_v4();
        let tmp_archive = agents_dir.join(format!(".tmp-dl-{uid}.archive"));
        let staging_dir = agents_dir.join(format!(".tmp-stage-{uid}"));
        let _ = std::fs::create_dir_all(&staging_dir);

        let dl_res = download_archive(&target.archive, &tmp_archive).await;
        if let Err(err) = dl_res {
            let _ = std::fs::remove_file(&tmp_archive);
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(err);
        }

        let extract_res = extract_archive(&tmp_archive, &target.archive, &target.cmd, &staging_dir).await;
        let _ = std::fs::remove_file(&tmp_archive);
        if let Err(err) = extract_res {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(err);
        }

        if let Some(parent) = install_dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if install_dir.exists() {
            let _ = std::fs::remove_dir_all(&install_dir);
        }
        if let Err(err) = std::fs::rename(&staging_dir, &install_dir) {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(err).context("failed finalizing extracted agent directory");
        }

        let bin_path = find_installed_binary(&install_dir, &target.cmd).with_context(|| {
            format!(
                "downloaded archive for `{}` did not contain `{}`",
                agent.name, target.cmd
            )
        })?;
        make_executable(&bin_path)?;

        return Ok(AcpCommandSpec {
            program: bin_path.to_string_lossy().into_owned(),
            args: target.args.clone(),
            env: target.env.clone(),
        });
    }

    if let Some(npx_dist) = &agent.distribution.npx {
        if let Some(bin_name) = package_bin_name(&npx_dist.package) {
            if binary_exists(&bin_name) {
                return Ok(AcpCommandSpec {
                    program: bin_name,
                    args: npx_dist.args.clone(),
                    env: npx_dist.env.clone(),
                });
            }
        }

        let install_dir = agents_dir
            .join(sanitize_segment(&agent.id))
            .join(npm_version_segment(agent, &npx_dist.package));
        if let Some(existing_bin) = find_installed_npm_bin(&install_dir, &npx_dist.package) {
            return Ok(AcpCommandSpec {
                program: existing_bin.to_string_lossy().into_owned(),
                args: npx_dist.args.clone(),
                env: npx_dist.env.clone(),
            });
        }

        if binary_exists("npm") {
            let bin_path =
                install_npm_package(&agent.name, &npx_dist.package, agents_dir, &install_dir)
                    .await?;
            return Ok(AcpCommandSpec {
                program: bin_path.to_string_lossy().into_owned(),
                args: npx_dist.args.clone(),
                env: npx_dist.env.clone(),
            });
        }

        if !binary_exists("npx") {
            anyhow::bail!(
                "Node.js (npm/npx) is required to connect {}. Install Node.js and try again.",
                agent.name
            );
        }
        let mut args = vec!["-y".to_string(), npx_dist.package.clone()];
        args.extend(npx_dist.args.clone());
        return Ok(AcpCommandSpec {
            program: "npx".into(),
            args,
            env: npx_dist.env.clone(),
        });
    }

    if let Some(uvx_dist) = &agent.distribution.uvx {
        if !binary_exists("uvx") {
            anyhow::bail!(
                "`uv` is required to connect {}. Install uv and try again.",
                agent.name
            );
        }
        let mut args = vec![uvx_dist.package.clone()];
        args.extend(uvx_dist.args.clone());
        return Ok(AcpCommandSpec {
            program: "uvx".into(),
            args,
            env: uvx_dist.env.clone(),
        });
    }

    anyhow::bail!(
        "{} does not publish a compatible distribution for {}.",
        agent.name,
        plat
    )
}

async fn download_archive(url: &str, dest: &Path) -> Result<()> {
    if let Some(local) = url.strip_prefix("file://") {
        std::fs::copy(local, dest)
            .with_context(|| format!("failed copying local archive `{local}`"))?;
        return Ok(());
    }
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--connect-timeout",
            "10",
            "--max-time",
            "120",
            "-o",
        ])
        .arg(dest)
        .arg(url)
        .output()
        .await
        .context("failed spawning curl for agent archive")?;
    if !out.status.success() {
        anyhow::bail!(
            "failed downloading `{url}`: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

async fn extract_archive(
    archive_path: &Path,
    archive_url: &str,
    cmd_hint: &str,
    staging_dir: &Path,
) -> Result<()> {
    let lower = archive_url
        .split('?')
        .next()
        .unwrap_or(archive_url)
        .to_ascii_lowercase();

    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        run_extract("tar", &["-xzf"], archive_path, staging_dir).await
    } else if lower.ends_with(".tar.xz") {
        run_extract("tar", &["-xJf"], archive_path, staging_dir).await
    } else if lower.ends_with(".tar.bz2") {
        run_extract("tar", &["-xjf"], archive_path, staging_dir).await
    } else if lower.ends_with(".tar") {
        run_extract("tar", &["-xf"], archive_path, staging_dir).await
    } else if lower.ends_with(".zip") {
        let out = Command::new("unzip")
            .args(["-oq"])
            .arg(archive_path)
            .arg("-d")
            .arg(staging_dir)
            .output()
            .await
            .context("failed spawning unzip")?;
        if !out.status.success() {
            anyhow::bail!(
                "unzip failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    } else {
        let clean_name = Path::new(cmd_hint.trim_start_matches("./"))
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "agent-bin".into());
        std::fs::copy(archive_path, staging_dir.join(clean_name))?;
        Ok(())
    }
}

async fn run_extract(
    prog: &str,
    flags: &[&str],
    archive_path: &Path,
    staging_dir: &Path,
) -> Result<()> {
    let out = Command::new(prog)
        .args(flags)
        .arg(archive_path)
        .arg("-C")
        .arg(staging_dir)
        .output()
        .await
        .with_context(|| format!("failed spawning `{prog}`"))?;
    if !out.status.success() {
        anyhow::bail!(
            "{prog} extraction failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn find_installed_binary(install_dir: &Path, cmd: &str) -> Option<PathBuf> {
    if !install_dir.is_dir() {
        return None;
    }
    let clean = cmd.trim().trim_start_matches("./");
    if clean.is_empty() {
        return None;
    }
    let direct = install_dir.join(clean);
    if direct.is_file() {
        return Some(direct);
    }
    let target_name = Path::new(clean).file_name()?;
    find_named_file_recursive(install_dir, target_name, 0, 2)
}

fn find_named_file_recursive(
    dir: &Path,
    target_name: &std::ffi::OsStr,
    depth: usize,
    max_depth: usize,
) -> Option<PathBuf> {
    if depth > max_depth {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.file_name() == Some(target_name) {
            return Some(path);
        }
        if path.is_dir() && depth < max_depth {
            if let Some(found) = find_named_file_recursive(&path, target_name, depth + 1, max_depth)
            {
                return Some(found);
            }
        }
    }
    None
}

fn make_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path)?.permissions();
        perms.set_mode(perms.mode() | 0o755);
        std::fs::set_permissions(path, perms)?;
    }
    let _ = path;
    Ok(())
}

fn npm_package_parts(pkg: &str) -> (&str, Option<&str>) {
    let trimmed = pkg.trim();
    if let Some(rest) = trimmed.strip_prefix('@') {
        if let Some(slash_idx) = rest.find('/') {
            let after_slash = &rest[slash_idx + 1..];
            if let Some(at_rel) = after_slash.find('@') {
                let split_idx = 1 + slash_idx + 1 + at_rel;
                let name = &trimmed[..split_idx];
                let ver = trimmed[split_idx + 1..].trim();
                return (name, if ver.is_empty() { None } else { Some(ver) });
            }
        }
        return (trimmed, None);
    }
    if let Some((name, ver)) = trimmed.split_once('@') {
        let ver = ver.trim();
        return (name, if ver.is_empty() { None } else { Some(ver) });
    }
    (trimmed, None)
}

fn npm_version_segment(agent: &RegistryAgent, pkg: &str) -> String {
    let raw = agent
        .version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| npm_package_parts(pkg).1)
        .unwrap_or("latest");
    sanitize_segment(raw)
}

fn find_installed_npm_bin(install_dir: &Path, pkg: &str) -> Option<PathBuf> {
    let bin_dir = install_dir.join("node_modules").join(".bin");
    if !bin_dir.is_dir() {
        return None;
    }

    if let Some(name) = package_bin_name(pkg) {
        let candidate = bin_dir.join(&name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    let pkg_name = npm_package_parts(pkg).0;
    let pkg_json_path = install_dir
        .join("node_modules")
        .join(pkg_name)
        .join("package.json");
    if let Ok(raw) = std::fs::read_to_string(&pkg_json_path) {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(bin_obj) = json.get("bin").and_then(|v| v.as_object()) {
                let mut keys: Vec<&String> = bin_obj.keys().collect();
                keys.sort();
                for key in keys {
                    let candidate = bin_dir.join(key);
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        }
    }

    let mut candidates = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&bin_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".cmd") || lower.ends_with(".ps1") || lower.ends_with(".exe") {
                continue;
            }
            candidates.push(path);
        }
    }
    candidates.sort();
    if candidates.len() == 1 {
        return candidates.into_iter().next();
    }
    None
}

async fn install_npm_package(
    agent_name: &str,
    package: &str,
    agents_dir: &Path,
    install_dir: &Path,
) -> Result<PathBuf> {
    std::fs::create_dir_all(agents_dir)?;
    let npm_cache_dir = agents_dir.join(".npm-cache");
    std::fs::create_dir_all(&npm_cache_dir)?;
    let staging_dir = agents_dir.join(format!(".tmp-npm-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&staging_dir)?;

    if let Err(err) = std::fs::write(staging_dir.join("package.json"), "{\"private\":true}\n") {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return Err(err).context("failed writing isolated package.json");
    }

    let child = match Command::new("npm")
        .args(["install", "--prefix"])
        .arg(&staging_dir)
        .arg("--cache")
        .arg(&npm_cache_dir)
        .args([
            "--no-audit",
            "--no-fund",
            "--loglevel=error",
            package,
        ])
        .current_dir(&staging_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(err).context("failed spawning npm to install ACP agent");
        }
    };

    let output = match tokio::time::timeout(NPM_INSTALL_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(err)) => {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(err).context("failed waiting for npm install");
        }
        Err(_) => {
            let _ = std::fs::remove_dir_all(&staging_dir);
            anyhow::bail!(
                "Timed out installing `{package}` via npm after {}s.",
                NPM_INSTALL_TIMEOUT.as_secs()
            );
        }
    };

    if !output.status.success() {
        let _ = std::fs::remove_dir_all(&staging_dir);
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        anyhow::bail!(
            "npm install failed for {agent_name} (`{package}`): {}",
            if detail.is_empty() {
                output.status.to_string()
            } else {
                detail
            }
        );
    }

    if find_installed_npm_bin(&staging_dir, package).is_none() {
        let _ = std::fs::remove_dir_all(&staging_dir);
        anyhow::bail!("installed npm package `{package}` did not expose an executable binary");
    }

    if let Some(parent) = install_dir.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(err.into());
        }
    }
    if install_dir.exists() {
        let _ = std::fs::remove_dir_all(install_dir);
    }
    if let Err(err) = std::fs::rename(&staging_dir, install_dir) {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return Err(err).context("failed finalizing isolated npm agent directory");
    }

    let bin_path = find_installed_npm_bin(install_dir, package)
        .context("failed locating installed npm agent binary after rename")?;
    make_executable(&bin_path)?;
    Ok(bin_path)
}

fn package_bin_name(pkg: &str) -> Option<String> {
    let without_scope = pkg.rsplit('/').next().unwrap_or(pkg);
    let without_ver = without_scope.split('@').next().unwrap_or(without_scope);
    let trimmed = without_ver.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn sanitize_segment(raw: &str) -> String {
    args0_core::config::sanitize_registry_segment(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::probe_provider_catalog;
    use std::process::Command as StdCommand;
    use std::time::Duration;

    #[test]
    fn parses_registry_distributions_and_maps_provider_keys() {
        let json = r#"{
            "version": "1",
            "agents": [
                {
                    "id": "claude-acp",
                    "name": "Claude Code",
                    "version": "0.10.0",
                    "distribution": {
                        "npx": { "package": "@agentclientprotocol/claude-agent-acp" }
                    }
                },
                {
                    "id": "codex-acp",
                    "name": "Codex",
                    "version": "0.9.0",
                    "distribution": {
                        "binary": {
                            "linux-x86_64": {
                                "archive": "https://example.com/codex.tar.gz",
                                "cmd": "./codex-acp"
                            }
                        }
                    }
                },
                {
                    "id": "goose",
                    "name": "Goose",
                    "distribution": {
                        "uvx": { "package": "goose-acp", "args": ["--acp"] }
                    }
                }
            ]
        }"#;
        let idx: RegistryIndex = serde_json::from_str(json).unwrap();
        assert_eq!(idx.agents.len(), 3);
        assert_eq!(registry_id_to_provider_key(&idx.agents[0].id), "claude-code");
        assert_eq!(registry_id_to_provider_key(&idx.agents[1].id), "codex");
        assert_eq!(registry_id_to_provider_key(&idx.agents[2].id), "goose");
        assert!(agent_supported_on_platform(&idx.agents[0]));
        assert!(agent_supported_on_platform(&idx.agents[2]));
    }

    #[tokio::test]
    async fn installs_tar_gz_binary_from_registry_and_captures_auth_diagnostics() {
        let root = std::env::temp_dir().join(format!("args0-reg-test-{}", Uuid::new_v4()));
        let pkg_src = root.join("src");
        let agents_dir = root.join("agents");
        let cache_dir = root.join("cache");
        std::fs::create_dir_all(&pkg_src).unwrap();

        let mock_bin = pkg_src.join("mock-agent");
        std::fs::write(
            &mock_bin,
            r#"#!/usr/bin/env python3
import json, sys

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "Mock Binary Agent", "version": "0.2.0"},
                "agentCapabilities": {},
                "authMethods": [
                    {"id": "oauth", "name": "Sign in with Browser", "description": "Authenticate via CLI login"}
                ]
            }
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/new":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {"code": -32001, "message": "Authentication required"}
        }) + "\n")
        sys.stdout.flush()
"#,
        )
        .unwrap();
        make_executable(&mock_bin).unwrap();

        let archive_path = root.join("mock-agent.tar.gz");
        let tar_out = StdCommand::new("tar")
            .args(["-czf"])
            .arg(&archive_path)
            .arg("-C")
            .arg(&pkg_src)
            .arg("mock-agent")
            .output()
            .unwrap();
        assert!(tar_out.status.success());

        let plat = current_platform_key();
        let registry_file = root.join("registry.json");
        let reg_json = serde_json::json!({
            "version": "1",
            "agents": [{
                "id": "mock-binary-agent",
                "name": "Mock Binary Agent",
                "version": "0.2.0",
                "description": "Test binary agent",
                "distribution": {
                    "binary": {
                        plat: {
                            "archive": format!("file://{}", archive_path.display()),
                            "cmd": "./mock-agent",
                            "args": []
                        }
                    }
                }
            }]
        });
        std::fs::write(&registry_file, serde_json::to_string_pretty(&reg_json).unwrap()).unwrap();

        let (idx, from_net, warn) =
            fetch_registry(&format!("file://{}", registry_file.display()), &cache_dir).await;
        assert!(from_net);
        assert!(warn.is_none());
        assert_eq!(idx.agents.len(), 1);

        let spec = install_registry_agent(&idx.agents[0], &agents_dir)
            .await
            .unwrap();
        assert!(Path::new(&spec.program).is_file());
        assert!(has_cached_install(&idx.agents[0], &agents_dir));

        let mut agent = idx.agents[0].clone();
        let running = installed_version(&agent, &spec.program, &agents_dir);
        assert_eq!(running.as_deref(), Some("0.2.0"));
        assert!(!update_available(&agent, running.as_deref()));
        agent.version = Some("0.3.0".into());
        assert!(update_available(&agent, running.as_deref()));
        agent.version = None;
        assert!(!update_available(&agent, running.as_deref()));
        assert_eq!(installed_version(&agent, "mock-agent", &agents_dir), None);

        let cat = probe_provider_catalog(
            "mock-binary-agent",
            &spec,
            &root,
            &HashMap::new(),
            Duration::from_secs(5),
        )
        .await;
        assert!(cat.available);
        assert!(cat.probed);
        assert_eq!(cat.agent_name.as_deref(), Some("Mock Binary Agent"));
        assert_eq!(cat.agent_version.as_deref(), Some("0.2.0"));
        assert_eq!(cat.auth_methods.len(), 1);
        assert_eq!(cat.auth_methods[0].name, "Sign in with Browser");
        assert!(cat.latency_ms.is_some());
        assert!(cat.error.unwrap().contains("Authentication required"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_npm_package_parts() {
        assert_eq!(
            npm_package_parts("@agentclientprotocol/codex-acp@2.14.1"),
            ("@agentclientprotocol/codex-acp", Some("2.14.1"))
        );
        assert_eq!(
            npm_package_parts("@agentclientprotocol/codex-acp"),
            ("@agentclientprotocol/codex-acp", None)
        );
        assert_eq!(
            npm_package_parts("codex-acp@2.14.1"),
            ("codex-acp", Some("2.14.1"))
        );
        assert_eq!(npm_package_parts("codex-acp"), ("codex-acp", None));
    }

    #[tokio::test]
    async fn installs_npx_package_into_isolated_agents_dir_and_probes() {
        let root = std::env::temp_dir().join(format!("args0-npm-reg-test-{}", Uuid::new_v4()));
        let pkg_dir = root.join("package");
        let bin_dir = pkg_dir.join("bin");
        let agents_dir = root.join("agents");
        std::fs::create_dir_all(&bin_dir).unwrap();

        std::fs::write(
            pkg_dir.join("package.json"),
            r#"{"name":"@mock/codex-acp","version":"1.2.3","bin":{"mock-codex-acp":"bin/mock-codex-acp.js"}}"#,
        )
        .unwrap();

        let script_path = bin_dir.join("mock-codex-acp.js");
        std::fs::write(
            &script_path,
            r#"#!/usr/bin/env node
const readline = require("readline");
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", (line) => {
  const raw = line.trim();
  if (!raw) return;
  const msg = JSON.parse(raw);
  if (msg.method === "initialize") {
    process.stdout.write(JSON.stringify({
      jsonrpc: "2.0",
      id: msg.id,
      result: {
        protocolVersion: 1,
        agentInfo: { name: "Mock Npm Codex", version: "1.2.3" },
        agentCapabilities: {}
      }
    }) + "\n");
  } else if (msg.method === "session/new") {
    process.stdout.write(JSON.stringify({
      jsonrpc: "2.0",
      id: msg.id,
      result: {
        sessionId: "npm-sess-1",
        configOptions: [{
          id: "model",
          name: "Model",
          category: "model",
          type: "select",
          currentValue: "gpt-5-codex",
          options: [{ value: "gpt-5-codex", name: "GPT-5 Codex" }]
        }]
      }
    }) + "\n");
  }
});
"#,
        )
        .unwrap();
        make_executable(&script_path).unwrap();

        let tgz_path = root.join("mock-codex-acp.tgz");
        let tar_out = StdCommand::new("tar")
            .args(["-czf"])
            .arg(&tgz_path)
            .arg("-C")
            .arg(&root)
            .arg("package")
            .output()
            .unwrap();
        assert!(tar_out.status.success());

        let agent = RegistryAgent {
            id: "mock-npm-codex".into(),
            name: "Mock Codex".into(),
            version: Some("1.2.3".into()),
            description: Some("Mock npm ACP package".into()),
            repository: None,
            icon: None,
            distribution: RegistryDistribution {
                binary: HashMap::new(),
                npx: Some(PackageRunner {
                    package: tgz_path.to_string_lossy().into_owned(),
                    args: vec![],
                    env: HashMap::new(),
                }),
                uvx: None,
            },
        };

        let spec = install_registry_agent(&agent, &agents_dir).await.unwrap();
        assert_ne!(spec.program, "npx");
        assert!(Path::new(&spec.program).starts_with(&agents_dir));
        assert!(Path::new(&spec.program).is_file());
        assert!(has_cached_install(&agent, &agents_dir));

        let spec_cached = install_registry_agent(&agent, &agents_dir).await.unwrap();
        assert_eq!(spec_cached.program, spec.program);

        let cat = probe_provider_catalog(
            "codex",
            &spec,
            &root,
            &HashMap::new(),
            Duration::from_secs(10),
        )
        .await;
        assert!(cat.available, "cat={cat:?}");
        assert!(cat.error.is_none(), "unexpected error: {:?}", cat.error);
        assert_eq!(cat.agent_name.as_deref(), Some("Mock Npm Codex"));
        assert_eq!(cat.models.len(), 1);
        assert_eq!(cat.models[0].model_id, "gpt-5-codex");

        let _ = std::fs::remove_dir_all(&root);
    }
}
