use anyhow::{bail, Context, Result};
use args0_core::config::expand_tilde;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteTarget {
    LocalDir(PathBuf),
    Ssh {
        destination: String,
        port: Option<u16>,
        base_path: String,
    },
    S3 {
        bucket: String,
        prefix: String,
    },
    Rclone {
        spec: String,
    },
}

impl RemoteTarget {
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("remote URI cannot be empty");
        }

        if let Some(rest) = trimmed.strip_prefix("file://") {
            let path_str = if let Some(after_host) = rest.strip_prefix("localhost/") {
                format!("/{after_host}")
            } else if rest.starts_with('/') {
                rest.to_string()
            } else if rest.starts_with("~/") || rest == "~" {
                rest.to_string()
            } else {
                rest.to_string()
            };
            if path_str.trim().is_empty() {
                bail!("invalid file:// remote URI `{trimmed}`");
            }
            return Ok(Self::LocalDir(expand_tilde(Path::new(&path_str))));
        }

        if let Some(rest) = trimmed.strip_prefix("ssh://") {
            let (authority, path_rest) = rest
                .split_once('/')
                .context("ssh:// URI must include remote path, e.g. ssh://host/path")?;
            if authority.trim().is_empty() || path_rest.trim().is_empty() {
                bail!("invalid ssh:// URI `{trimmed}`");
            }
            let (user_part, host_port) = match authority.rsplit_once('@') {
                Some((u, hp)) => {
                    if u.trim().is_empty() || hp.trim().is_empty() {
                        bail!("invalid ssh:// authority `{authority}`");
                    }
                    (Some(u.trim()), hp.trim())
                }
                None => (None, authority.trim()),
            };
            let (host, port) = parse_host_port(host_port)?;
            let destination = match user_part {
                Some(u) => format!("{u}@{host}"),
                None => host,
            };
            let base_path = if path_rest == "~" || path_rest.starts_with("~/") {
                path_rest.trim_end_matches('/').to_string()
            } else {
                format!("/{}", path_rest.trim_start_matches('/').trim_end_matches('/'))
            };
            return Ok(Self::Ssh {
                destination,
                port,
                base_path,
            });
        }

        if let Some(rest) = trimmed.strip_prefix("s3://") {
            let (bucket, prefix) = match rest.split_once('/') {
                Some((b, p)) => (b.trim(), p.trim().trim_matches('/')),
                None => (rest.trim(), ""),
            };
            if bucket.is_empty() {
                bail!("invalid s3:// URI `{trimmed}` (missing bucket)");
            }
            return Ok(Self::S3 {
                bucket: bucket.to_string(),
                prefix: prefix.to_string(),
            });
        }

        if let Some(spec) = trimmed.strip_prefix("rclone:") {
            let clean = spec.trim().trim_end_matches('/');
            if clean.is_empty() || !clean.contains(':') {
                bail!("invalid rclone remote `{trimmed}` (expected rclone:<remote>:<path>)");
            }
            return Ok(Self::Rclone {
                spec: clean.to_string(),
            });
        }

        if trimmed.contains("://") {
            bail!("unsupported remote URI scheme `{trimmed}` (supported: file://, ssh://, s3://, rclone:, or local path)");
        }

        Ok(Self::LocalDir(expand_tilde(Path::new(trimmed))))
    }

    pub fn display_uri(&self) -> String {
        match self {
            Self::LocalDir(p) => p.to_string_lossy().into_owned(),
            Self::Ssh {
                destination,
                port,
                base_path,
            } => {
                let port_part = port.map(|p| format!(":{p}")).unwrap_or_default();
                let path_part = base_path.trim_start_matches('/');
                format!("ssh://{destination}{port_part}/{path_part}")
            }
            Self::S3 { bucket, prefix } => {
                if prefix.is_empty() {
                    format!("s3://{bucket}")
                } else {
                    format!("s3://{bucket}/{prefix}")
                }
            }
            Self::Rclone { spec } => format!("rclone:{spec}"),
        }
    }

    pub fn exists(&self, rel_key: &str) -> Result<bool> {
        let key = validate_rel_key(rel_key)?;
        match self {
            Self::LocalDir(root) => Ok(root.join(&key).is_file()),
            Self::Ssh {
                destination,
                port,
                base_path,
            } => {
                let remote_expr = ssh_remote_path_expr(base_path, &key);
                let out = ssh_command(destination, *port, &format!("test -f {remote_expr}"))
                    .output()
                    .context("failed running ssh")?;
                match out.status.code() {
                    Some(0) => Ok(true),
                    Some(1) => Ok(false),
                    _ => bail!(
                        "ssh exists check failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                }
            }
            Self::S3 { bucket, prefix } => {
                let full_key = s3_full_key(prefix, &key);
                if binary_exists("aws") {
                    let mut cmd = aws_command();
                    cmd.args([
                        "s3api",
                        "head-object",
                        "--bucket",
                        bucket,
                        "--key",
                        &full_key,
                    ]);
                    let out = cmd.output().context("failed running aws s3api")?;
                    if out.status.success() {
                        return Ok(true);
                    }
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    if stderr.contains("Not Found") || stderr.contains("404") {
                        return Ok(false);
                    }
                    bail!("aws s3api head-object failed: {}", stderr.trim());
                } else if binary_exists("rclone") {
                    let target = format!(":s3:{bucket}/{full_key}");
                    let out = Command::new("rclone")
                        .args(["lsf", &target])
                        .output()
                        .context("failed running rclone")?;
                    Ok(out.status.success()
                        && !String::from_utf8_lossy(&out.stdout).trim().is_empty())
                } else {
                    bail!("neither `aws` nor `rclone` CLI found in PATH for s3:// remote")
                }
            }
            Self::Rclone { spec } => {
                let target = format!("{}/{}", spec.trim_end_matches('/'), key);
                let out = Command::new("rclone")
                    .args(["lsf", &target])
                    .output()
                    .context("failed running rclone")?;
                if !out.status.success() {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    if stderr.contains("directory not found") || stderr.contains("object not found")
                    {
                        return Ok(false);
                    }
                    bail!("rclone lsf failed: {}", stderr.trim());
                }
                Ok(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
            }
        }
    }

    pub fn put_file(&self, local_path: &Path, rel_key: &str) -> Result<()> {
        let key = validate_rel_key(rel_key)?;
        if !local_path.is_file() {
            bail!("local file does not exist: {}", local_path.display());
        }
        match self {
            Self::LocalDir(root) => {
                let dest = root.join(&key);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let tmp = dest.with_extension(format!("tmp.{}", std::process::id()));
                std::fs::copy(local_path, &tmp).with_context(|| {
                    format!("failed copying {} to {}", local_path.display(), tmp.display())
                })?;
                if dest.exists() {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if let Ok(meta) = std::fs::metadata(&dest) {
                            let mut perms = meta.permissions();
                            perms.set_mode(0o644);
                            let _ = std::fs::set_permissions(&dest, perms);
                        }
                    }
                }
                std::fs::rename(&tmp, &dest)?;
                Ok(())
            }
            Self::Ssh {
                destination,
                port,
                base_path,
            } => {
                let remote_expr = ssh_remote_path_expr(base_path, &key);
                let tmp_key = format!("{key}.tmp.{}", std::process::id());
                let tmp_expr = ssh_remote_path_expr(base_path, &tmp_key);
                let parent_rel = Path::new(&key)
                    .parent()
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                let parent_expr = if parent_rel.is_empty() {
                    ssh_remote_path_expr(base_path, "")
                } else {
                    ssh_remote_path_expr(base_path, &parent_rel)
                };
                let script = format!(
                    "mkdir -p {parent_expr} && cat > {tmp_expr} && mv -f {tmp_expr} {remote_expr}"
                );
                let file = File::open(local_path)?;
                let out = ssh_command(destination, *port, &script)
                    .stdin(Stdio::from(file))
                    .output()
                    .context("failed streaming file over ssh")?;
                if !out.status.success() {
                    bail!(
                        "ssh upload failed for `{key}`: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }
                Ok(())
            }
            Self::S3 { bucket, prefix } => {
                let full_key = s3_full_key(prefix, &key);
                let uri = format!("s3://{bucket}/{full_key}");
                if binary_exists("aws") {
                    let out = aws_command()
                        .args(["s3", "cp"])
                        .arg(local_path)
                        .arg(&uri)
                        .output()
                        .context("failed running aws s3 cp")?;
                    if !out.status.success() {
                        bail!(
                            "aws s3 cp upload failed: {}",
                            String::from_utf8_lossy(&out.stderr).trim()
                        );
                    }
                    Ok(())
                } else if binary_exists("rclone") {
                    let target = format!(":s3:{bucket}/{full_key}");
                    let out = Command::new("rclone")
                        .arg("copyto")
                        .arg(local_path)
                        .arg(&target)
                        .output()
                        .context("failed running rclone copyto")?;
                    if !out.status.success() {
                        bail!(
                            "rclone s3 upload failed: {}",
                            String::from_utf8_lossy(&out.stderr).trim()
                        );
                    }
                    Ok(())
                } else {
                    bail!("neither `aws` nor `rclone` CLI found in PATH for s3:// remote")
                }
            }
            Self::Rclone { spec } => {
                let target = format!("{}/{}", spec.trim_end_matches('/'), key);
                let out = Command::new("rclone")
                    .arg("copyto")
                    .arg(local_path)
                    .arg(&target)
                    .output()
                    .context("failed running rclone copyto")?;
                if !out.status.success() {
                    bail!(
                        "rclone upload failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }
                Ok(())
            }
        }
    }

    pub fn get_file(&self, rel_key: &str, dest_path: &Path) -> Result<()> {
        let key = validate_rel_key(rel_key)?;
        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = dest_path.with_extension(format!("dl.tmp.{}", std::process::id()));

        let res: Result<()> = match self {
            Self::LocalDir(root) => {
                let src = root.join(&key);
                if !src.is_file() {
                    bail!("remote file not found: {}", src.display());
                }
                std::fs::copy(&src, &tmp).with_context(|| {
                    format!("failed copying {} to {}", src.display(), tmp.display())
                })?;
                Ok(())
            }
            Self::Ssh {
                destination,
                port,
                base_path,
            } => {
                let remote_expr = ssh_remote_path_expr(base_path, &key);
                let out = ssh_command(destination, *port, &format!("cat {remote_expr}"))
                    .output()
                    .context("failed downloading over ssh")?;
                if !out.status.success() {
                    bail!(
                        "ssh download failed for `{key}`: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }
                let mut f = File::create(&tmp)?;
                f.write_all(&out.stdout)?;
                Ok(())
            }
            Self::S3 { bucket, prefix } => {
                let full_key = s3_full_key(prefix, &key);
                let uri = format!("s3://{bucket}/{full_key}");
                if binary_exists("aws") {
                    let out = aws_command()
                        .args(["s3", "cp", &uri])
                        .arg(&tmp)
                        .output()
                        .context("failed running aws s3 cp")?;
                    if !out.status.success() {
                        bail!(
                            "aws s3 cp download failed: {}",
                            String::from_utf8_lossy(&out.stderr).trim()
                        );
                    }
                    Ok(())
                } else if binary_exists("rclone") {
                    let target = format!(":s3:{bucket}/{full_key}");
                    let out = Command::new("rclone")
                        .args(["copyto", &target])
                        .arg(&tmp)
                        .output()
                        .context("failed running rclone copyto")?;
                    if !out.status.success() {
                        bail!(
                            "rclone s3 download failed: {}",
                            String::from_utf8_lossy(&out.stderr).trim()
                        );
                    }
                    Ok(())
                } else {
                    bail!("neither `aws` nor `rclone` CLI found in PATH for s3:// remote")
                }
            }
            Self::Rclone { spec } => {
                let target = format!("{}/{}", spec.trim_end_matches('/'), key);
                let out = Command::new("rclone")
                    .args(["copyto", &target])
                    .arg(&tmp)
                    .output()
                    .context("failed running rclone copyto")?;
                if !out.status.success() {
                    bail!(
                        "rclone download failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }
                Ok(())
            }
        };

        if let Err(err) = res {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        std::fs::rename(&tmp, dest_path)?;
        Ok(())
    }
}

pub fn validate_rel_key(rel_key: &str) -> Result<String> {
    let norm = rel_key.replace('\\', "/");
    if norm.is_empty()
        || norm.starts_with('/')
        || norm.contains('\0')
        || norm.chars().any(|c| c.is_control())
    {
        bail!("invalid remote key `{rel_key}`");
    }
    let parts: Vec<&str> = norm.split('/').collect();
    if parts.iter().any(|p| p.is_empty() || *p == "." || *p == "..") {
        bail!("unsafe path component in remote key `{rel_key}`");
    }
    Ok(norm)
}

fn parse_host_port(host_port: &str) -> Result<(String, Option<u16>)> {
    if let Some(rest) = host_port.strip_prefix('[') {
        let (host, after) = rest
            .split_once(']')
            .context("unterminated IPv6 host in ssh:// URI")?;
        if let Some(port_str) = after.strip_prefix(':') {
            let port: u16 = port_str.parse().context("invalid port in ssh:// URI")?;
            return Ok((format!("[{host}]"), Some(port)));
        }
        return Ok((format!("[{host}]"), None));
    }
    if let Some((host, port_str)) = host_port.rsplit_once(':') {
        if !host.is_empty() && !port_str.is_empty() && port_str.chars().all(|c| c.is_ascii_digit())
        {
            let port: u16 = port_str.parse().context("invalid port in ssh:// URI")?;
            return Ok((host.to_string(), Some(port)));
        }
    }
    Ok((host_port.to_string(), None))
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn ssh_remote_path_expr(base_path: &str, rel: &str) -> String {
    let trimmed_rel = rel.trim_matches('/');
    if base_path == "~" {
        if trimmed_rel.is_empty() {
            "\"$HOME\"".to_string()
        } else {
            format!("\"$HOME\"/{}", shell_single_quote(trimmed_rel))
        }
    } else if let Some(after_tilde) = base_path.strip_prefix("~/") {
        let joined = if trimmed_rel.is_empty() {
            after_tilde.trim_matches('/').to_string()
        } else if after_tilde.trim_matches('/').is_empty() {
            trimmed_rel.to_string()
        } else {
            format!("{}/{}", after_tilde.trim_matches('/'), trimmed_rel)
        };
        if joined.is_empty() {
            "\"$HOME\"".to_string()
        } else {
            format!("\"$HOME\"/{}", shell_single_quote(&joined))
        }
    } else {
        let base_clean = base_path.trim_end_matches('/');
        let joined = if trimmed_rel.is_empty() {
            if base_clean.is_empty() {
                "/".to_string()
            } else {
                base_clean.to_string()
            }
        } else {
            format!("{base_clean}/{trimmed_rel}")
        };
        shell_single_quote(&joined)
    }
}

fn ssh_command(destination: &str, port: Option<u16>, remote_cmd: &str) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.args(["-o", "BatchMode=yes"]);
    if let Some(p) = port {
        cmd.args(["-p", &p.to_string()]);
    }
    cmd.arg(destination);
    cmd.arg(remote_cmd);
    cmd
}

fn s3_full_key(prefix: &str, rel_key: &str) -> String {
    let p = prefix.trim_matches('/');
    if p.is_empty() {
        rel_key.to_string()
    } else {
        format!("{p}/{rel_key}")
    }
}

fn aws_command() -> Command {
    let mut cmd = Command::new("aws");
    if let Ok(ep) = std::env::var("ARGS0_S3_ENDPOINT") {
        let trimmed = ep.trim();
        if !trimmed.is_empty() {
            cmd.args(["--endpoint-url", trimmed]);
        }
    }
    cmd
}

fn binary_exists(bin: &str) -> bool {
    let path = Path::new(bin);
    if path.components().count() > 1 {
        return path.is_file();
    }
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| dir.join(bin).is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_remote_uris_and_validates_keys() {
        assert_eq!(
            RemoteTarget::parse("file:///tmp/args0-cas").unwrap(),
            RemoteTarget::LocalDir(PathBuf::from("/tmp/args0-cas"))
        );
        assert_eq!(
            RemoteTarget::parse("ssh://debjit@gpu01:2222/data/args0-cas").unwrap(),
            RemoteTarget::Ssh {
                destination: "debjit@gpu01".into(),
                port: Some(2222),
                base_path: "/data/args0-cas".into(),
            }
        );
        assert_eq!(
            RemoteTarget::parse("s3://lab-bucket/args0/cas").unwrap(),
            RemoteTarget::S3 {
                bucket: "lab-bucket".into(),
                prefix: "args0/cas".into(),
            }
        );
        assert_eq!(
            RemoteTarget::parse("rclone:r2:args0-backups").unwrap(),
            RemoteTarget::Rclone {
                spec: "r2:args0-backups".into(),
            }
        );
        assert!(RemoteTarget::parse("ftp://bad/path").is_err());

        assert_eq!(validate_rel_key("objects/ab/abcdef").unwrap(), "objects/ab/abcdef");
        assert!(validate_rel_key("../secret").is_err());
        assert!(validate_rel_key("/abs/key").is_err());
        assert!(validate_rel_key("a//b").is_err());
    }

    #[test]
    fn roundtrips_local_dir_remote() {
        let root = std::env::temp_dir().join(format!("args0-remote-test-{}", std::process::id()));
        let src = root.join("src.txt");
        let dst = root.join("dst.txt");
        let remote_dir = root.join("remote");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&src, b"sealed bytes").unwrap();

        let target = RemoteTarget::parse(&format!("file://{}", remote_dir.display())).unwrap();
        assert!(!target.exists("objects/aa/file.bin").unwrap());
        target.put_file(&src, "objects/aa/file.bin").unwrap();
        assert!(target.exists("objects/aa/file.bin").unwrap());
        target.get_file("objects/aa/file.bin", &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"sealed bytes");

        let _ = std::fs::remove_dir_all(&root);
    }
}
