//! Idle-gated self-restart into a newly installed `args0` binary.
//!
//! Building and installing stay outside the daemon (`scripts/rebuild-host.sh install` or any
//! atomic `install`). The daemon only notices that the file it was started from has been
//! replaced, through polling (`[self_update] poll_secs`) or an `args0 reload` notification
//! (`POST /api/system/update`). It then re-execs that file with its original argv once every
//! project is idle. The `serve` command line therefore lives wherever the daemon was first
//! launched (shell history, tmux, a systemd unit), never in the repository.
//!
//! Security rules (a restart runs new code with the daemon's credentials):
//! * The only exec target is the daemon's own canonical startup path. Requests carry no path.
//! * The binary is opened with `O_NOFOLLOW`, and every check runs on that open descriptor. It
//!   must be a regular file owned by the startup owner, with no group or world write bit. Its
//!   parent directory must not be world-writable. The file must not sit inside any loaded
//!   project, its data dir (worktrees) or the args0 data dir. A build tree is not a deploy
//!   location (DESIGN.md "Safe Self-Hosting Rules").
//! * `<binary> --version` must succeed and print `args0 …`. On Linux the probe and the final
//!   exec go through `/proc/self/fd/N`, so the inode that passed validation is the inode that
//!   runs, even if the path is swapped again in between.
//! * Only the admin token may request a reload. Any authenticated principal may read status.

use crate::daemon::{Activity, DaemonState};
use args0_core::config::{SelfUpdateMode, UserSelfUpdateConfig};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// While a validated binary waits for idle, re-evaluate this often.
const PENDING_TICK: Duration = Duration::from_secs(5);
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BinaryId {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_ns: i128,
}

#[cfg(unix)]
fn binary_id(meta: &std::fs::Metadata) -> BinaryId {
    use std::os::unix::fs::MetadataExt;
    BinaryId {
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        mtime_ns: meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128,
    }
}

/// A validated replacement binary, pinned by its open descriptor.
pub struct Candidate {
    file: std::fs::File,
    id: BinaryId,
    pub version: String,
    pub sha256: String,
    pub detected_at: i64,
}

impl Candidate {
    /// Path that execs exactly the validated inode.
    fn exec_path(&self, fallback: &Path) -> PathBuf {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let _ = fallback;
            PathBuf::from(format!("/proc/self/fd/{}", self.file.as_raw_fd()))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = &self.file;
            fallback.to_path_buf()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Restart,
    Wait(String),
    Nothing,
}

/// Pure restart policy (unit tested).
pub fn decide(
    mode: SelfUpdateMode,
    has_candidate: bool,
    requested: bool,
    force: bool,
    activity: &Activity,
    idle_for: Option<Duration>,
    grace: Duration,
) -> Decision {
    if !has_candidate || mode == SelfUpdateMode::Off {
        return Decision::Nothing;
    }
    if mode == SelfUpdateMode::Manual && !requested {
        return Decision::Wait("new binary installed; run `args0 reload` to restart".into());
    }
    if force {
        return Decision::Restart;
    }
    if !activity.is_idle() {
        return Decision::Wait(format!("waiting for idle: {}", activity.busy.join(", ")));
    }
    match idle_for {
        Some(d) if d >= grace => Decision::Restart,
        Some(d) => Decision::Wait(format!(
            "idle for {}s of {}s grace",
            d.as_secs(),
            grace.as_secs()
        )),
        None => Decision::Wait(format!("idle for 0s of {}s grace", grace.as_secs())),
    }
}

/// True when `path` is `root` or lies beneath it (both canonicalized when possible).
fn path_within(path: &Path, root: &Path) -> bool {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    path.starts_with(&root)
}

/// Why `exe` can never be a deploy location (startup + every validation).
pub fn location_problem(exe: &Path, forbidden: &[PathBuf]) -> Option<String> {
    forbidden
        .iter()
        .find(|root| path_within(exe, root))
        .map(|root| {
            format!(
                "{} is inside {} (a project, worktree or args0 data dir); install the binary \
                 outside them, e.g. with scripts/rebuild-host.sh install",
                exe.display(),
                root.display()
            )
        })
}

/// Opens `exe` without following symlinks and validates ownership/permissions on the fd.
#[cfg(unix)]
fn open_checked(exe: &Path, owner_uid: u32) -> Result<(std::fs::File, BinaryId), String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(exe)
        .map_err(|e| format!("cannot open {} without following links: {e}", exe.display()))?;
    let meta = file.metadata().map_err(|e| format!("fstat failed: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", exe.display()));
    }
    if meta.uid() != owner_uid {
        return Err(format!(
            "{} is owned by uid {} (expected {owner_uid})",
            exe.display(),
            meta.uid()
        ));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(format!(
            "{} is group/world-writable (mode {:o})",
            exe.display(),
            meta.mode() & 0o7777
        ));
    }
    if meta.mode() & 0o100 == 0 {
        return Err(format!("{} is not executable by its owner", exe.display()));
    }
    let parent = exe.parent().unwrap_or(Path::new("/"));
    let pmeta = std::fs::metadata(parent).map_err(|e| format!("stat {}: {e}", parent.display()))?;
    if pmeta.mode() & 0o002 != 0 {
        return Err(format!("{} is world-writable", parent.display()));
    }
    if pmeta.uid() != owner_uid && pmeta.uid() != 0 {
        return Err(format!(
            "{} is owned by uid {} (expected {owner_uid} or root)",
            parent.display(),
            pmeta.uid()
        ));
    }
    Ok((file, binary_id(&meta)))
}

fn sha256_of(file: &std::fs::File) -> Result<String, String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = file.try_clone().map_err(|e| e.to_string())?;
    f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

/// Runs `<exe> --version` with a scrubbed environment and returns the version line.
async fn probe_version(exec: &Path, argv0: &Path) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new(exec);
    cmd.arg("--version")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.arg0(argv0);
    let out = tokio::time::timeout(VERSION_PROBE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| "`--version` timed out".to_string())?
        .map_err(|e| format!("`--version` failed to start: {e}"))?;
    if !out.status.success() {
        return Err(format!("`--version` exited with {}", out.status));
    }
    let line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    if !line.starts_with("args0 ") {
        return Err(format!(
            "`--version` printed {line:?}, expected `args0 <version>`"
        ));
    }
    Ok(line)
}

#[derive(Default)]
struct Inner {
    candidate: Option<Candidate>,
    rejected: Option<(BinaryId, String)>,
    requested: bool,
    force: bool,
    idle_since: Option<Instant>,
    last_decision: Option<Decision>,
    last_checked_at: Option<i64>,
    /// Set once the restart was triggered; the candidate is handed to `main` for exec.
    restarting: bool,
}

#[derive(Serialize)]
pub struct CandidateView {
    pub version: String,
    pub sha256: String,
    pub detected_at: i64,
}

#[derive(Serialize)]
pub struct StatusView {
    pub mode: SelfUpdateMode,
    pub poll_secs: u64,
    pub idle_grace_secs: u64,
    pub exe: Option<String>,
    pub current_version: String,
    /// Self-update cannot work at all (e.g. running from a build tree).
    pub disabled_reason: Option<String>,
    pub pending: Option<CandidateView>,
    pub rejected: Option<String>,
    pub requested: bool,
    pub restarting: bool,
    pub state: String,
    pub busy: Vec<String>,
    pub notes: Vec<String>,
    pub last_checked_at: Option<i64>,
}

pub struct SelfUpdater {
    cfg: RwLock<UserSelfUpdateConfig>,
    exe: Option<PathBuf>,
    baseline: Option<BinaryId>,
    owner_uid: u32,
    startup_problem: Option<String>,
    inner: Mutex<Inner>,
    check_lock: tokio::sync::Mutex<()>,
    wake: tokio::sync::Notify,
    restart_tx: tokio::sync::watch::Sender<bool>,
}

impl SelfUpdater {
    /// Records the startup binary. Self-update is disabled (with a reason) when the path can't
    /// be resolved or validated.
    pub fn new(cfg: UserSelfUpdateConfig) -> Self {
        let mut startup_problem = None;
        let exe = match std::env::current_exe().and_then(|p| p.canonicalize()) {
            Ok(p) => Some(p),
            Err(e) => {
                startup_problem = Some(format!("cannot resolve own executable path: {e}"));
                None
            }
        };
        let mut baseline = None;
        let mut owner_uid = 0;
        #[cfg(unix)]
        if let Some(ref p) = exe {
            use std::os::unix::fs::MetadataExt;
            match std::fs::metadata(p) {
                Ok(m) => {
                    owner_uid = m.uid();
                    baseline = Some(binary_id(&m));
                }
                Err(e) => startup_problem = Some(format!("stat {}: {e}", p.display())),
            }
        }
        #[cfg(not(unix))]
        {
            startup_problem = Some("self-update is only supported on unix".into());
        }
        let (restart_tx, _) = tokio::sync::watch::channel(false);
        Self {
            cfg: RwLock::new(cfg),
            exe,
            baseline,
            owner_uid,
            startup_problem,
            inner: Mutex::new(Inner::default()),
            check_lock: tokio::sync::Mutex::new(()),
            wake: tokio::sync::Notify::new(),
            restart_tx,
        }
    }

    pub fn config(&self) -> UserSelfUpdateConfig {
        self.cfg.read().unwrap().clone()
    }

    /// Updates `[self_update]` settings live from a reloaded user config.
    /// Returns `true` if the settings changed.
    pub fn update_config(&self, next: UserSelfUpdateConfig) -> bool {
        let changed = {
            let mut guard = self.cfg.write().unwrap();
            if *guard == next {
                false
            } else {
                *guard = next.clone();
                true
            }
        };
        if changed {
            info!(
                mode = ?next.mode,
                poll_secs = next.poll_secs,
                idle_grace_secs = next.idle_grace_secs,
                "Reloaded [self_update] config"
            );
            self.wake.notify_one();
        }
        changed
    }

    pub fn restart_signal(&self) -> tokio::sync::watch::Receiver<bool> {
        self.restart_tx.subscribe()
    }

    fn disabled_reason(&self, d: &DaemonState) -> Option<String> {
        if let Some(p) = &self.startup_problem {
            return Some(p.clone());
        }
        location_problem(self.exe.as_deref()?, &d.self_update_forbidden_roots())
    }

    /// Background loop: poll the binary and restart once allowed.
    pub async fn run(self: std::sync::Arc<Self>, d: DaemonState) {
        let initial_cfg = self.config();
        if initial_cfg.mode == SelfUpdateMode::Off {
            info!("Self-update disabled ([self_update] mode = \"off\"); waiting for config reload");
        } else {
            match self.disabled_reason(&d) {
                Some(reason) => warn!(%reason, "Self-update unavailable"),
                None => info!(
                    exe = %self.exe.as_deref().unwrap_or(Path::new("?")).display(),
                    mode = ?initial_cfg.mode,
                    poll_secs = initial_cfg.poll_secs,
                    "Self-update watching installed binary"
                ),
            }
        }
        loop {
            let cfg = self.config();
            if cfg.mode == SelfUpdateMode::Off {
                self.wake.notified().await;
                continue;
            }
            let pending = self.inner.lock().unwrap().candidate.is_some();
            let wait = if pending {
                PENDING_TICK
            } else if cfg.poll_secs > 0 {
                Duration::from_secs(cfg.poll_secs)
            } else {
                Duration::from_secs(3600)
            };
            tokio::select! {
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(wait) => {}
            }
            if self.config().mode == SelfUpdateMode::Off {
                continue;
            }
            if self.check(&d).await {
                return;
            }
        }
    }

    /// `POST /api/system/update` (`args0 reload`): re-check now; `now` skips the idle wait.
    pub async fn request(&self, d: &DaemonState, now: bool) -> Result<StatusView, String> {
        if self.config().mode == SelfUpdateMode::Off {
            return Err("self-update is disabled ([self_update] mode = \"off\")".into());
        }
        if let Some(reason) = self.disabled_reason(d) {
            return Err(reason);
        }
        {
            let mut inner = self.inner.lock().unwrap();
            inner.requested = true;
            inner.force |= now;
        }
        self.check(d).await;
        Ok(self.status(d))
    }

    /// Re-inspects the binary and applies the policy. Returns true once a restart was triggered.
    async fn check(&self, d: &DaemonState) -> bool {
        let _guard = self.check_lock.lock().await;
        if self.inner.lock().unwrap().restarting {
            return true;
        }
        if self.disabled_reason(d).is_none() {
            self.refresh().await;
        }
        let activity = d.activity();
        let mut inner = self.inner.lock().unwrap();
        inner.last_checked_at = Some(chrono::Utc::now().timestamp());
        if activity.is_idle() {
            inner.idle_since.get_or_insert_with(Instant::now);
        } else {
            inner.idle_since = None;
        }
        let cfg = self.config();
        let decision = decide(
            cfg.mode,
            inner.candidate.is_some(),
            inner.requested,
            inner.force,
            &activity,
            inner.idle_since.map(|t| t.elapsed()),
            Duration::from_secs(cfg.idle_grace_secs),
        );
        if decision == Decision::Restart {
            let version = inner
                .candidate
                .as_ref()
                .map(|c| c.version.clone())
                .unwrap_or_default();
            info!(%version, forced = inner.force, "Restarting into newly installed binary");
            inner.restarting = true;
            inner.last_decision = Some(decision);
            drop(inner);
            let _ = self.restart_tx.send(true);
            return true;
        }
        if inner.last_decision.as_ref() != Some(&decision) {
            if let Decision::Wait(ref why) = decision {
                info!(reason = %why, "Self-update pending");
            }
        }
        inner.last_decision = Some(decision);
        false
    }

    /// Detects a replaced binary and validates it (once per distinct file identity).
    async fn refresh(&self) {
        let (Some(exe), Some(baseline)) = (self.exe.clone(), self.baseline) else {
            return;
        };
        #[cfg(unix)]
        {
            let current = match std::fs::symlink_metadata(&exe) {
                Ok(m) => binary_id(&m),
                // Removed or mid-install: keep the current state until it reappears.
                Err(_) => return,
            };
            {
                let mut inner = self.inner.lock().unwrap();
                if current == baseline {
                    inner.candidate = None;
                    inner.rejected = None;
                    return;
                }
                if inner.candidate.as_ref().is_some_and(|c| c.id == current)
                    || inner
                        .rejected
                        .as_ref()
                        .is_some_and(|(id, _)| *id == current)
                {
                    return;
                }
            }
            match self.validate(&exe).await {
                Ok(c) => {
                    info!(version = %c.version, sha256 = %c.sha256, "New args0 binary installed");
                    let mut inner = self.inner.lock().unwrap();
                    inner.rejected = None;
                    inner.candidate = Some(c);
                }
                Err((id, reason)) => {
                    warn!(%reason, "Ignoring replaced args0 binary");
                    let mut inner = self.inner.lock().unwrap();
                    inner.candidate = None;
                    inner.rejected = Some((id.unwrap_or(current), reason));
                }
            }
        }
    }

    #[cfg(unix)]
    async fn validate(&self, exe: &Path) -> Result<Candidate, (Option<BinaryId>, String)> {
        // File checks + hashing are blocking (a debug binary is hundreds of MB).
        let (path, uid) = (exe.to_path_buf(), self.owner_uid);
        let (file, id, sha256) = tokio::task::spawn_blocking(move || {
            let (file, id) = open_checked(&path, uid).map_err(|e| (None, e))?;
            let sha256 = sha256_of(&file).map_err(|e| (Some(id), e))?;
            Ok::<_, (Option<BinaryId>, String)>((file, id, sha256))
        })
        .await
        .map_err(|e| (None, format!("validation task failed: {e}")))??;
        let candidate = Candidate {
            file,
            id,
            version: String::new(),
            sha256,
            detected_at: chrono::Utc::now().timestamp(),
        };
        let version = probe_version(&candidate.exec_path(exe), exe)
            .await
            .map_err(|e| (Some(id), e))?;
        Ok(Candidate {
            version,
            ..candidate
        })
    }

    pub fn status(&self, d: &DaemonState) -> StatusView {
        let activity = d.activity();
        let inner = self.inner.lock().unwrap();
        let state = if inner.restarting {
            "restarting".to_string()
        } else {
            match &inner.last_decision {
                Some(Decision::Wait(why)) => why.clone(),
                _ if inner.candidate.is_some() => "pending".into(),
                _ if inner.rejected.is_some() => {
                    "rejected installed binary; still running the old one".into()
                }
                _ => "up to date".into(),
            }
        };
        let cfg = self.config();
        StatusView {
            mode: cfg.mode,
            poll_secs: cfg.poll_secs,
            idle_grace_secs: cfg.idle_grace_secs,
            exe: self.exe.as_ref().map(|p| p.display().to_string()),
            current_version: format!("args0 {}", env!("CARGO_PKG_VERSION")),
            disabled_reason: if cfg.mode == SelfUpdateMode::Off {
                Some("[self_update] mode = \"off\"".into())
            } else {
                self.disabled_reason(d)
            },
            pending: inner.candidate.as_ref().map(|c| CandidateView {
                version: c.version.clone(),
                sha256: c.sha256.clone(),
                detected_at: c.detected_at,
            }),
            rejected: inner.rejected.as_ref().map(|(_, r)| r.clone()),
            requested: inner.requested,
            restarting: inner.restarting,
            state,
            busy: activity.busy,
            notes: activity.notes,
            last_checked_at: inner.last_checked_at,
        }
    }

    /// After a triggered restart and full shutdown: the pinned binary to exec, if any.
    pub fn take_restart(&self) -> Option<(Candidate, PathBuf)> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.restarting {
            return None;
        }
        Some((inner.candidate.take()?, self.exe.clone()?))
    }
}

/// Replaces the current process with the validated binary, keeping argv and environment.
/// Only returns on failure.
#[cfg(unix)]
pub fn exec_restart(candidate: Candidate, exe: &Path) -> anyhow::Error {
    use std::os::unix::process::CommandExt;
    let exec_path = candidate.exec_path(exe);
    info!(version = %candidate.version, exe = %exe.display(), "Re-executing");
    let err = std::process::Command::new(&exec_path)
        .arg0(exe)
        .args(std::env::args_os().skip(1))
        .exec();
    drop(candidate);
    anyhow::anyhow!("failed to exec {}: {err}", exe.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle() -> Activity {
        Activity::default()
    }

    fn busy() -> Activity {
        Activity {
            busy: vec!["1 active run in demo".into()],
            notes: vec![],
        }
    }

    const G: Duration = Duration::from_secs(30);

    #[test]
    fn decide_policy() {
        use SelfUpdateMode::*;
        let long = Some(Duration::from_secs(60));
        let short = Some(Duration::from_secs(5));
        // No candidate or disabled: nothing to do.
        assert_eq!(
            decide(Auto, false, true, true, &idle(), long, G),
            Decision::Nothing
        );
        assert_eq!(
            decide(Off, true, true, true, &idle(), long, G),
            Decision::Nothing
        );
        // Auto restarts only after the idle grace period.
        assert_eq!(
            decide(Auto, true, false, false, &idle(), long, G),
            Decision::Restart
        );
        assert!(matches!(
            decide(Auto, true, false, false, &idle(), short, G),
            Decision::Wait(_)
        ));
        assert!(matches!(
            decide(Auto, true, false, false, &idle(), None, G),
            Decision::Wait(_)
        ));
        match decide(Auto, true, false, false, &busy(), long, G) {
            Decision::Wait(w) => assert!(w.contains("1 active run in demo"), "{w}"),
            d => panic!("{d:?}"),
        }
        // Manual needs an explicit request, then still waits for idle.
        assert!(matches!(
            decide(Manual, true, false, false, &idle(), long, G),
            Decision::Wait(_)
        ));
        assert!(matches!(
            decide(Manual, true, true, false, &busy(), long, G),
            Decision::Wait(_)
        ));
        assert_eq!(
            decide(Manual, true, true, false, &idle(), long, G),
            Decision::Restart
        );
        // `--now` skips the idle wait.
        assert_eq!(
            decide(Auto, true, true, true, &busy(), None, G),
            Decision::Restart
        );
    }

    #[test]
    fn build_trees_and_data_dirs_are_not_deploy_locations() {
        let tmp = std::env::temp_dir().join(format!("args0-su-{}", uuid::Uuid::new_v4()));
        let proj = tmp.join("proj");
        std::fs::create_dir_all(proj.join("target/release")).unwrap();
        let bin_dir = tmp.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let proj = proj.canonicalize().unwrap();
        let bin_dir = bin_dir.canonicalize().unwrap();
        let forbidden = vec![proj.clone()];
        assert!(location_problem(&proj.join("target/release/args0"), &forbidden).is_some());
        assert!(location_problem(&bin_dir.join("args0"), &forbidden).is_none());
        // Sibling prefix (`proj2`) is not "inside" `proj`.
        assert!(
            location_problem(&tmp.canonicalize().unwrap().join("proj2/args0"), &forbidden)
                .is_none()
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn open_checked_rejects_symlinks_and_writable_files() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let tmp = std::env::temp_dir().join(format!("args0-su-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let uid = std::fs::metadata(&tmp).unwrap().uid();
        let bin = tmp.join("args0");
        std::fs::write(&bin, b"#!/bin/sh\necho args0 9.9.9\n").unwrap();

        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(open_checked(&bin, uid).is_ok());
        assert!(open_checked(&bin, uid.wrapping_add(1))
            .unwrap_err()
            .contains("owned by"));

        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(open_checked(&bin, uid).unwrap_err().contains("writable"));
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(open_checked(&bin, uid)
            .unwrap_err()
            .contains("not executable"));
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let link = tmp.join("args0-link");
        std::os::unix::fs::symlink(&bin, &link).unwrap();
        assert!(open_checked(&link, uid)
            .unwrap_err()
            .contains("without following links"));

        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(open_checked(&bin, uid)
            .unwrap_err()
            .contains("world-writable"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_version_requires_args0_banner() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("args0-su-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let good = tmp.join("good");
        std::fs::write(&good, "#!/bin/sh\necho 'args0 9.9.9'\n").unwrap();
        let bad = tmp.join("bad");
        std::fs::write(&bad, "#!/bin/sh\necho 'evil 1.0'\n").unwrap();
        let fails = tmp.join("fails");
        std::fs::write(&fails, "#!/bin/sh\nexit 3\n").unwrap();
        for p in [&good, &bad, &fails] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(probe_version(&good, &good).await.unwrap(), "args0 9.9.9");
        assert!(probe_version(&bad, &bad)
            .await
            .unwrap_err()
            .contains("expected"));
        assert!(probe_version(&fails, &fails)
            .await
            .unwrap_err()
            .contains("exited"));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
