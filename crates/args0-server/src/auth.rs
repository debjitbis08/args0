//! Daemon-level authentication: admin token, per-device pairing, revocation and WS tickets.
//!
//! * **Admin token** (`api.token`, CLI / local operator) and **paired devices** (`devices.toml`,
//!   SHA-256 digests only — plaintext device tokens are never stored, SEC-3) both resolve to an
//!   [`AuthPrincipal`]. All comparisons are constant time over SHA-256 digests.
//! * **Pairing codes** are single-use, short-lived and burned under a mutex *before* a device
//!   token is minted, so concurrent exchanges of one code succeed exactly once (SEC-4).
//!   Exchanges are rate limited per client IP (sliding window).
//! * **Revocation** removes the device and signals every live WebSocket registered for it
//!   through a `watch` channel so handlers close immediately (SEC-4). WebSocket registration
//!   and revocation serialize on the same lock, so a socket can't slip in between.
//! * **`devices.toml` is the source of truth** shared by every daemon (and the offline CLI) on
//!   the machine (Unix only; non-Unix file-backed stores fail closed because they lack `flock`
//!   locking and `0600` file permissions): mutations run read-modify-write under an exclusive
//!   `flock`, and each instance re-reads the file whenever its identity or permissions change
//!   (checked on every device lookup and by a background watcher), so a revocation made anywhere
//!   is enforced everywhere and a stale instance can never write a revoked device back.
//! * **WS tickets** are 128-bit, single-use, 30 s credentials bound to a principal, so browsers
//!   never put long-lived tokens in WebSocket URLs (SEC-3).
//!
//! Tokens and pairing codes are never logged.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Default lifetime of a pairing code.
pub const PAIRING_CODE_TTL: Duration = Duration::from_secs(300);
/// Upper bound accepted for a requested pairing-code lifetime.
pub const PAIRING_CODE_MAX_TTL: Duration = Duration::from_secs(3600);
/// Lifetime of a WebSocket ticket.
pub const WS_TICKET_TTL: Duration = Duration::from_secs(30);
/// Pairing-exchange attempts allowed per client IP within [`PAIR_RATE_WINDOW`].
pub const PAIR_RATE_LIMIT: usize = 5;
pub const PAIR_RATE_WINDOW: Duration = Duration::from_secs(60);
/// Bounds on in-memory bookkeeping so unauthenticated callers can't grow it without limit.
const MAX_PENDING_CODES: usize = 64;
const MAX_PENDING_TICKETS: usize = 4096;
const MAX_RATE_ENTRIES: usize = 4096;
const DEVICE_NAME_MAX: usize = 64;
/// `last_used_at` is persisted at most this often per device.
const LAST_USED_PERSIST_INTERVAL: i64 = 300;

/// Who a request is authenticated as. Inserted into request extensions by the daemon so
/// project routers can trust it (clients can't forge extensions).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthPrincipal {
    AdminToken,
    Device { id: String, name: String },
}

impl AuthPrincipal {
    pub fn device_id(&self) -> Option<&str> {
        match self {
            AuthPrincipal::Device { id, .. } => Some(id),
            AuthPrincipal::AdminToken => None,
        }
    }
}

/// Request extension carrying a revocation signal for a device-authenticated WebSocket.
#[derive(Clone, Debug)]
pub struct WsRevoke(pub watch::Receiver<bool>);

/// Persisted paired device (no plaintext token).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeviceRecord {
    pub id: String,
    pub name: String,
    pub token_sha256: String,
    pub created_at: i64,
    #[serde(default)]
    pub last_used_at: Option<i64>,
}

/// Public view of a paired device.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeviceView {
    pub id: String,
    pub name: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

impl From<&DeviceRecord> for DeviceView {
    fn from(d: &DeviceRecord) -> Self {
        Self {
            id: d.id.clone(),
            name: d.name.clone(),
            created_at: d.created_at,
            last_used_at: d.last_used_at,
        }
    }
}

/// Result of a successful pairing exchange; `token` is returned exactly once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PairedDevice {
    pub device_id: String,
    pub name: String,
    pub token: String,
}

/// A freshly minted pairing code.
#[derive(Clone, Debug, Serialize)]
pub struct PairingCode {
    pub code: String,
    pub expires_at: i64,
    pub ttl_secs: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PairError {
    RateLimited,
    InvalidCode,
    Storage(String),
}

#[derive(Default, Serialize, Deserialize)]
struct DevicesFile {
    #[serde(default)]
    devices: Vec<DeviceRecord>,
}

struct PendingCode {
    expires: Instant,
}

struct Ticket {
    expires: Instant,
    principal: AuthPrincipal,
}

/// Identity of the on-disk `devices.toml` (writes are atomic renames, so content changes produce
/// a new inode, while permission/ownership changes update mode/uid/gid/ctime).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StoreStamp {
    Unchecked,
    Missing,
    Error,
    Present(FileStamp),
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    is_file: bool,
    mode: u32,
    uid: u32,
    gid: u32,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
}

#[cfg(unix)]
impl FileStamp {
    fn is_private_regular_file(&self) -> bool {
        let perm = self.mode & 0o777;
        self.is_file && (perm & 0o077 == 0) && (perm & 0o400 != 0)
    }
}

#[cfg(not(unix))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    mtime_ns: i128,
    readonly: bool,
    is_file: bool,
}

#[cfg(not(unix))]
impl FileStamp {
    fn is_private_regular_file(&self) -> bool {
        self.is_file
    }
}

fn file_stamp(path: &Path) -> StoreStamp {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return StoreStamp::Missing,
        Err(_) => return StoreStamp::Error,
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        StoreStamp::Present(FileStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            is_file: meta.file_type().is_file(),
            mode: meta.mode(),
            uid: meta.uid(),
            gid: meta.gid(),
            len: meta.len(),
            mtime_sec: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime_sec: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        })
    }
    #[cfg(not(unix))]
    {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i128)
            .unwrap_or(0);
        StoreStamp::Present(FileStamp {
            len: meta.len(),
            mtime_ns,
            readonly: meta.permissions().readonly(),
            is_file: meta.file_type().is_file(),
        })
    }
}

/// In-memory view of the device store plus the file identity it was loaded from.
struct DeviceStore {
    records: Vec<DeviceRecord>,
    stamp: StoreStamp,
}

/// Exclusive cross-process lock on `devices.toml.lock`, released on drop.
struct StoreLock {
    #[cfg(unix)]
    _file: std::fs::File,
}

impl StoreLock {
    #[cfg(unix)]
    fn acquire(devices_path: &Path) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        let mut lock_name = devices_path.as_os_str().to_owned();
        lock_name.push(".lock");
        let lock_path = PathBuf::from(lock_name);
        if let Some(dir) = lock_path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600);
        let file = opts
            .open(&lock_path)
            .with_context(|| format!("failed opening {}", lock_path.display()))?;
        loop {
            // SAFETY: flock on a file descriptor we own; released when `file` closes.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(err).context("failed locking device store");
            }
        }
        Ok(Self { _file: file })
    }

    #[cfg(not(unix))]
    fn acquire(_devices_path: &Path) -> Result<Self> {
        bail!("shared device store requires Unix cross-process file locking (flock)")
    }
}

/// How often a daemon re-checks `devices.toml` for changes made by other processes.
pub const DEVICE_STORE_POLL: Duration = Duration::from_secs(1);

pub struct AuthManager {
    admin_token: String,
    devices_path: Option<PathBuf>,
    /// Lock order: `devices` before `active_ws` / `tickets`.
    devices: Mutex<DeviceStore>,
    /// Keyed by SHA-256 of the normalized code (plaintext codes aren't kept in memory).
    pairing_codes: Mutex<HashMap<String, PendingCode>>,
    pair_attempts: Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
    tickets: Mutex<HashMap<String, Ticket>>,
    active_ws: Mutex<HashMap<String, Vec<watch::Sender<bool>>>>,
}

/// `n` bytes from the OS CSPRNG, hex encoded.
pub fn random_hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf).expect("OS CSPRNG unavailable");
    hex::encode(buf)
}

/// 256-bit hex token from the OS CSPRNG.
pub fn generate_token() -> String {
    random_hex(32)
}

fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// Constant-time equality of two equal-length byte strings (length is not secret here).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 32 unambiguous symbols (no `I`, `L`, `O`, `1`).
const BASE32: &[u8; 32] = b"ABCDEFGHJKMNPQRSTUVWXYZ023456789";

/// 128-bit pairing code rendered as 26 base32 chars in dash-separated groups.
fn generate_pairing_code() -> String {
    let mut buf = [0u8; 16];
    getrandom::fill(&mut buf).expect("OS CSPRNG unavailable");
    let mut bits: u128 = u128::from_be_bytes(buf);
    let mut chars = Vec::with_capacity(26);
    for _ in 0..26 {
        chars.push(BASE32[(bits & 31) as usize] as char);
        bits >>= 5;
    }
    let s: String = chars.into_iter().collect();
    format!(
        "{}-{}-{}-{}-{}-{}",
        &s[0..4],
        &s[4..8],
        &s[8..12],
        &s[12..16],
        &s[16..21],
        &s[21..26]
    )
}

/// Uppercases and drops separators so users can type codes loosely.
pub fn normalize_pairing_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn sanitize_device_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(DEVICE_NAME_MAX)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "Device".to_string()
    } else {
        trimmed.to_string()
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Writes `contents` to `path` atomically (temp file created `0600`, fsync, rename).
pub fn write_private_file(path: &Path, contents: &str) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().context("file path has no parent directory")?;
    std::fs::create_dir_all(dir)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(".{name}.{}.tmp", random_hex(8)));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let res: Result<()> = (|| {
        let mut f = opts.open(&tmp)?;
        f.write_all(contents.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn load_devices(path: &Path) -> Result<Vec<DeviceRecord>> {
    Ok(match read_private_file(path)? {
        Some(raw) => {
            toml::from_str::<DevicesFile>(&raw)
                .with_context(|| format!("failed parsing {}", path.display()))?
                .devices
        }
        None => Vec::new(),
    })
}

/// Reads a daemon file, refusing anything but a regular file without group/other access.
/// Returns `Ok(None)` when it does not exist.
pub fn read_private_file(path: &Path) -> Result<Option<String>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !meta.file_type().is_file() {
        bail!("{} must be a regular file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            bail!(
                "refusing to load {} with overly permissive mode {:04o}; restrict it to 0600",
                path.display(),
                mode
            );
        }
        if mode & 0o400 == 0 {
            bail!(
                "refusing to load {} with unreadable mode {:04o}; restrict it to 0600",
                path.display(),
                mode
            );
        }
    }
    Ok(Some(std::fs::read_to_string(path)?))
}

impl AuthManager {
    /// Creates a manager for `admin_token`, loading paired devices from `devices_path`
    /// (`None` keeps devices in memory only, e.g. for tests).
    pub fn new(admin_token: impl Into<String>, devices_path: Option<PathBuf>) -> Result<Self> {
        let store = match &devices_path {
            Some(p) => {
                #[cfg(not(unix))]
                {
                    let _ = p;
                    bail!(
                        "file-backed device store is only supported on Unix (requires flock locking and 0600 file permissions)"
                    );
                }
                #[cfg(unix)]
                {
                    let stamp = file_stamp(p);
                    DeviceStore {
                        records: load_devices(p)?,
                        stamp,
                    }
                }
            }
            None => DeviceStore {
                records: Vec::new(),
                stamp: StoreStamp::Missing,
            },
        };
        Ok(Self {
            admin_token: admin_token.into(),
            devices_path,
            devices: Mutex::new(store),
            pairing_codes: Mutex::new(HashMap::new()),
            pair_attempts: Mutex::new(HashMap::new()),
            tickets: Mutex::new(HashMap::new()),
            active_ws: Mutex::new(HashMap::new()),
        })
    }

    pub fn admin_token(&self) -> &str {
        &self.admin_token
    }

    /// Re-reads `devices.toml` if another process changed it, then signals sockets and drops
    /// tickets of every device that disappeared. Must be called with `store` locked.
    /// Unreadable or invalid files fail closed (no devices accepted).
    fn refresh_locked(&self, store: &mut DeviceStore) {
        let Some(path) = &self.devices_path else {
            return;
        };
        let stamp = file_stamp(path);
        if stamp == store.stamp {
            return;
        }
        let records = load_devices(path).unwrap_or_else(|err| {
            tracing::warn!(error = %err, "device store unreadable; rejecting all paired devices");
            Vec::new()
        });
        self.replace_records_locked(store, records);
        store.stamp = stamp;
    }

    /// Installs `records` and closes sessions of every device no longer present. Runs with
    /// `devices` locked, so `register_ws` can't interleave with the signalling.
    fn replace_records_locked(&self, store: &mut DeviceStore, records: Vec<DeviceRecord>) {
        let removed: Vec<String> = store
            .records
            .iter()
            .filter(|old| !records.iter().any(|r| r.id == old.id))
            .map(|old| old.id.clone())
            .collect();
        store.records = records;
        for id in &removed {
            self.close_device_sessions(id);
        }
    }

    /// Signals live WebSockets and drops pending tickets for `id`.
    fn close_device_sessions(&self, id: &str) {
        self.tickets
            .lock()
            .unwrap()
            .retain(|_, t| t.principal.device_id() != Some(id));
        if let Some(senders) = self.active_ws.lock().unwrap().remove(id) {
            for tx in senders {
                let _ = tx.send(true);
            }
        }
    }

    /// Picks up changes other processes made to `devices.toml` (revocations take effect on
    /// this instance's live sockets). Cheap when nothing changed: one `stat`.
    pub fn refresh_devices(&self) {
        let mut store = self.devices.lock().unwrap();
        self.refresh_locked(&mut store);
    }

    /// Polls `devices.toml` for out-of-process changes until the manager is dropped.
    pub fn spawn_store_watcher(self: &std::sync::Arc<Self>) {
        if self.devices_path.is_none() {
            return;
        }
        let weak = std::sync::Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(DEVICE_STORE_POLL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let Some(m) = weak.upgrade() else { break };
                m.refresh_devices();
            }
        });
    }

    /// Read-modify-write of the device store under the cross-process lock: reloads the file,
    /// applies `f` (which returns whether anything changed), and persists atomically.
    fn mutate<T>(&self, f: impl FnOnce(&mut Vec<DeviceRecord>) -> (bool, T)) -> Result<T> {
        let _flock = match &self.devices_path {
            Some(p) => Some(StoreLock::acquire(p)?),
            None => None,
        };
        let mut store = self.devices.lock().unwrap();
        if let Some(path) = &self.devices_path {
            // Under the flock nobody else can write; always start from what's on disk.
            let stamp = file_stamp(path);
            let records = match load_devices(path) {
                Ok(records) => records,
                Err(err) => {
                    self.replace_records_locked(&mut store, Vec::new());
                    store.stamp = stamp;
                    return Err(err);
                }
            };
            self.replace_records_locked(&mut store, records);
            store.stamp = stamp;
        }
        let mut next = store.records.clone();
        let (changed, out) = f(&mut next);
        if changed {
            if let Some(path) = &self.devices_path {
                let body = toml::to_string_pretty(&DevicesFile {
                    devices: next.clone(),
                })?;
                write_private_file(path, &body)?;
                store.stamp = match file_stamp(path) {
                    StoreStamp::Present(fs) if fs.is_private_regular_file() => {
                        StoreStamp::Present(fs)
                    }
                    _ => StoreStamp::Unchecked,
                };
            }
            self.replace_records_locked(&mut store, next);
        }
        Ok(out)
    }

    /// Resolves a bearer token to a principal (admin token or paired device).
    pub fn authenticate(&self, provided: Option<&str>) -> Option<AuthPrincipal> {
        let tok = provided.map(str::trim).filter(|s| !s.is_empty())?;
        if args0_core::config::verify_api_token(&self.admin_token, Some(tok)) {
            return Some(AuthPrincipal::AdminToken);
        }
        let digest = Sha256::digest(tok.as_bytes());
        let (principal, stale) = {
            let mut store = self.devices.lock().unwrap();
            self.refresh_locked(&mut store);
            // Scan every entry without early exit so timing doesn't reveal which one matched.
            let mut found: Option<usize> = None;
            for (i, d) in store.records.iter().enumerate() {
                let stored = hex::decode(&d.token_sha256).unwrap_or_default();
                if ct_eq(&stored, digest.as_slice()) {
                    found = Some(i);
                }
            }
            let d = &store.records[found?];
            let stale = d
                .last_used_at
                .is_none_or(|t| now_unix() - t >= LAST_USED_PERSIST_INTERVAL);
            let principal = AuthPrincipal::Device {
                id: d.id.clone(),
                name: d.name.clone(),
            };
            (principal, stale)
        };
        if stale {
            let id = principal.device_id().unwrap_or_default().to_string();
            let now = now_unix();
            // Only touches a device that is still on disk, so a stale instance can never
            // resurrect a device revoked elsewhere.
            let res = self.mutate(|devices| match devices.iter_mut().find(|d| d.id == id) {
                Some(d) => {
                    d.last_used_at = Some(now);
                    (true, true)
                }
                None => (false, false),
            });
            match res {
                Ok(true) => {}
                Ok(false) => return None,
                Err(err) => {
                    tracing::warn!(error = %err, "failed persisting device last_used_at");
                    if !self.device_exists(&id) {
                        return None;
                    }
                }
            }
        }
        Some(principal)
    }

    /// Mints a single-use pairing code valid for `ttl` (clamped to 1 s..1 h).
    pub fn create_pairing_code(&self, ttl: Option<Duration>) -> PairingCode {
        let ttl = ttl
            .unwrap_or(PAIRING_CODE_TTL)
            .clamp(Duration::from_secs(1), PAIRING_CODE_MAX_TTL);
        let code = generate_pairing_code();
        let now = Instant::now();
        let mut codes = self.pairing_codes.lock().unwrap();
        codes.retain(|_, c| c.expires > now);
        if codes.len() >= MAX_PENDING_CODES {
            // Drop the oldest-expiring code rather than refusing the operator.
            if let Some(k) = codes
                .iter()
                .min_by_key(|(_, c)| c.expires)
                .map(|(k, _)| k.clone())
            {
                codes.remove(&k);
            }
        }
        codes.insert(
            sha256_hex(&normalize_pairing_code(&code)),
            PendingCode { expires: now + ttl },
        );
        PairingCode {
            code,
            expires_at: now_unix() + ttl.as_secs() as i64,
            ttl_secs: ttl.as_secs(),
        }
    }

    fn check_rate_limit(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let mut attempts = self.pair_attempts.lock().unwrap();
        if attempts.len() >= MAX_RATE_ENTRIES {
            attempts.retain(|_, q| q.back().is_some_and(|t| now - *t < PAIR_RATE_WINDOW));
        }
        let q = attempts.entry(ip).or_default();
        while q.front().is_some_and(|t| now - *t >= PAIR_RATE_WINDOW) {
            q.pop_front();
        }
        if q.len() >= PAIR_RATE_LIMIT {
            return false;
        }
        q.push_back(now);
        true
    }

    /// Exchanges a pairing code for a new device token (exactly once per code).
    pub fn exchange_pairing_code(
        &self,
        code: &str,
        device_name: &str,
        client_ip: IpAddr,
    ) -> Result<PairedDevice, PairError> {
        if !self.check_rate_limit(client_ip) {
            return Err(PairError::RateLimited);
        }
        let key = sha256_hex(&normalize_pairing_code(code));
        // Burn the code under the mutex before minting anything.
        let pending = self.pairing_codes.lock().unwrap().remove(&key);
        match pending {
            Some(p) if p.expires > Instant::now() => {}
            _ => return Err(PairError::InvalidCode),
        }
        let token = generate_token();
        let record = DeviceRecord {
            id: format!("dev_{}", random_hex(8)),
            name: sanitize_device_name(device_name),
            token_sha256: sha256_hex(&token),
            created_at: now_unix(),
            last_used_at: None,
        };
        self.mutate(|devices| {
            devices.push(record.clone());
            (true, ())
        })
        .map_err(|err| PairError::Storage(err.to_string()))?;
        Ok(PairedDevice {
            device_id: record.id,
            name: record.name,
            token,
        })
    }

    pub fn list_devices(&self) -> Vec<DeviceView> {
        let mut store = self.devices.lock().unwrap();
        self.refresh_locked(&mut store);
        store.records.iter().map(DeviceView::from).collect()
    }

    /// Whether `id` is a currently paired device (re-checking the shared store).
    fn device_exists(&self, id: &str) -> bool {
        let mut store = self.devices.lock().unwrap();
        self.refresh_locked(&mut store);
        store.records.iter().any(|d| d.id == id)
    }

    /// Removes a device, persists, and closes its live WebSockets. `Ok(false)` if unknown.
    pub fn revoke_device(&self, id: &str) -> Result<bool> {
        self.mutate(|devices| {
            let before = devices.len();
            devices.retain(|d| d.id != id);
            let removed = devices.len() != before;
            (removed, removed)
        })
    }

    /// Registers a live WebSocket for a device principal; the receiver flips to `true` (or
    /// its sender drops) when the device is revoked. Membership check and registration happen
    /// under the `devices` lock that revocation also holds while signalling, so a socket is
    /// either registered before the revocation (and signalled) or sees the device gone.
    pub fn register_ws(&self, principal: &AuthPrincipal) -> Option<watch::Receiver<bool>> {
        let id = principal.device_id()?;
        let (tx, rx) = watch::channel(false);
        let mut store = self.devices.lock().unwrap();
        self.refresh_locked(&mut store);
        if !store.records.iter().any(|d| d.id == id) {
            let _ = tx.send(true);
            return Some(rx);
        }
        let mut active = self.active_ws.lock().unwrap();
        let list = active.entry(id.to_string()).or_default();
        list.retain(|s| !s.is_closed());
        list.push(tx);
        Some(rx)
    }

    /// Mints a single-use 128-bit WebSocket ticket valid for [`WS_TICKET_TTL`].
    pub fn mint_ws_ticket(&self, principal: AuthPrincipal) -> String {
        let ticket = random_hex(16);
        let now = Instant::now();
        let mut tickets = self.tickets.lock().unwrap();
        tickets.retain(|_, t| t.expires > now);
        if tickets.len() >= MAX_PENDING_TICKETS {
            if let Some(k) = tickets
                .iter()
                .min_by_key(|(_, t)| t.expires)
                .map(|(k, _)| k.clone())
            {
                tickets.remove(&k);
            }
        }
        tickets.insert(
            sha256_hex(&ticket),
            Ticket {
                expires: now + WS_TICKET_TTL,
                principal,
            },
        );
        ticket
    }

    /// Atomically consumes a WebSocket ticket.
    pub fn consume_ws_ticket(&self, ticket: &str) -> Option<AuthPrincipal> {
        let t = self
            .tickets
            .lock()
            .unwrap()
            .remove(&sha256_hex(ticket.trim()))?;
        if t.expires <= Instant::now() {
            return None;
        }
        if let Some(id) = t.principal.device_id() {
            if !self.device_exists(id) {
                return None;
            }
        }
        Some(t.principal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn ip(n: u8) -> IpAddr {
        IpAddr::from([10, 0, 0, n])
    }

    #[test]
    fn pairing_code_is_single_use_and_device_token_authenticates() {
        let m = AuthManager::new("admin-token-xyz", None).unwrap();
        assert_eq!(
            m.authenticate(Some("admin-token-xyz")),
            Some(AuthPrincipal::AdminToken)
        );
        assert_eq!(m.authenticate(Some("nope")), None);
        assert_eq!(m.authenticate(None), None);

        let code = m.create_pairing_code(None);
        assert_eq!(normalize_pairing_code(&code.code).len(), 26);
        let loose = code.code.to_ascii_lowercase().replace('-', " ");
        let paired = m.exchange_pairing_code(&loose, "Phone", ip(1)).unwrap();
        assert_eq!(paired.token.len(), 64);
        assert_eq!(
            m.exchange_pairing_code(&code.code, "Phone", ip(1)),
            Err(PairError::InvalidCode)
        );
        match m.authenticate(Some(&paired.token)) {
            Some(AuthPrincipal::Device { id, name }) => {
                assert_eq!(id, paired.device_id);
                assert_eq!(name, "Phone");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn concurrent_exchanges_succeed_exactly_once() {
        let m = Arc::new(AuthManager::new("admin", None).unwrap());
        let code = m.create_pairing_code(None).code;
        let handles: Vec<_> = (0..20u8)
            .map(|i| {
                let m = Arc::clone(&m);
                let code = code.clone();
                std::thread::spawn(move || m.exchange_pairing_code(&code, "d", ip(i)).is_ok())
            })
            .collect();
        let wins = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|ok| *ok)
            .count();
        assert_eq!(wins, 1);
        assert_eq!(m.list_devices().len(), 1);
    }

    #[test]
    fn rate_limit_blocks_brute_force_per_ip() {
        let m = AuthManager::new("admin", None).unwrap();
        for _ in 0..PAIR_RATE_LIMIT {
            assert_eq!(
                m.exchange_pairing_code("WRONG", "d", ip(9)),
                Err(PairError::InvalidCode)
            );
        }
        assert_eq!(
            m.exchange_pairing_code("WRONG", "d", ip(9)),
            Err(PairError::RateLimited)
        );
        // Other clients are unaffected.
        assert_eq!(
            m.exchange_pairing_code("WRONG", "d", ip(10)),
            Err(PairError::InvalidCode)
        );
    }

    #[test]
    fn revoke_signals_live_sockets_and_invalidates_token_and_tickets() {
        let m = AuthManager::new("admin", None).unwrap();
        let code = m.create_pairing_code(None).code;
        let paired = m.exchange_pairing_code(&code, "Tablet", ip(1)).unwrap();
        let principal = m.authenticate(Some(&paired.token)).unwrap();
        let rx = m.register_ws(&principal).unwrap();
        assert!(!*rx.borrow());
        let ticket = m.mint_ws_ticket(principal.clone());
        assert!(m.revoke_device(&paired.device_id).unwrap());
        assert!(*rx.borrow());
        assert!(m.authenticate(Some(&paired.token)).is_none());
        assert!(m.consume_ws_ticket(&ticket).is_none());
        assert!(!m.revoke_device(&paired.device_id).unwrap());
        // Registering after revocation yields an already-fired signal.
        assert!(*m.register_ws(&principal).unwrap().borrow());
    }

    #[test]
    fn ws_tickets_are_single_use() {
        let m = AuthManager::new("admin", None).unwrap();
        let t = m.mint_ws_ticket(AuthPrincipal::AdminToken);
        assert_eq!(t.len(), 32);
        assert_eq!(m.consume_ws_ticket(&t), Some(AuthPrincipal::AdminToken));
        assert_eq!(m.consume_ws_ticket(&t), None);
        assert_eq!(m.consume_ws_ticket("bogus"), None);
    }

    #[cfg(unix)]
    #[test]
    fn devices_file_is_private_hashed_and_reloadable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("args0-auth-{}", random_hex(6)));
        let path = dir.join("devices.toml");
        let m = AuthManager::new("admin", Some(path.clone())).unwrap();
        let code = m.create_pairing_code(None).code;
        let paired = m.exchange_pairing_code(&code, "Laptop", ip(1)).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains(&paired.token));
        assert!(raw.contains(&sha256_hex(&paired.token)));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let reloaded = AuthManager::new("admin", Some(path.clone())).unwrap();
        assert!(reloaded.authenticate(Some(&paired.token)).is_some());

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(AuthManager::new("admin", Some(path.clone())).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// SEC-4 regression: `register_ws` racing `revoke_device` must never leave a registered
    /// socket unsignalled once both calls have returned.
    #[test]
    fn register_ws_racing_revocation_is_always_signalled() {
        let m = Arc::new(AuthManager::new("admin", None).unwrap());
        for round in 0..500u32 {
            let code = m.create_pairing_code(None).code;
            let paired = m
                .exchange_pairing_code(&code, "d", IpAddr::from((round + 1).to_be_bytes()))
                .unwrap();
            let principal = m.authenticate(Some(&paired.token)).unwrap();
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let (m1, b1, p1) = (Arc::clone(&m), Arc::clone(&barrier), principal.clone());
            let reg = std::thread::spawn(move || {
                b1.wait();
                m1.register_ws(&p1).unwrap()
            });
            let (m2, b2, id) = (Arc::clone(&m), Arc::clone(&barrier), paired.device_id);
            let rev = std::thread::spawn(move || {
                b2.wait();
                m2.revoke_device(&id).unwrap()
            });
            let rx = reg.join().unwrap();
            assert!(rev.join().unwrap());
            assert!(*rx.borrow(), "round {round}: socket survived revocation");
        }
    }

    fn temp_store() -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("args0-auth-{}", random_hex(6)));
        let path = dir.join("devices.toml");
        (dir, path)
    }

    /// Two daemons sharing one `devices.toml`: a revocation through either is enforced by the
    /// other (tokens, tickets and live sockets), and the stale one can't write it back.
    #[cfg(unix)]
    #[test]
    fn revocation_is_enforced_across_instances_sharing_the_store() {
        let (dir, path) = temp_store();
        let a = AuthManager::new("admin", Some(path.clone())).unwrap();
        let b = AuthManager::new("admin", Some(path.clone())).unwrap();
        let code = a.create_pairing_code(None).code;
        let paired = a.exchange_pairing_code(&code, "Phone", ip(1)).unwrap();

        // B picks up the device paired through A.
        let principal = b
            .authenticate(Some(&paired.token))
            .expect("B sees new device");
        let rx = b.register_ws(&principal).unwrap();
        let ticket = b.mint_ws_ticket(principal.clone());
        assert!(!*rx.borrow());

        assert!(a.revoke_device(&paired.device_id).unwrap());
        // The watcher's poll (or any lookup) makes B notice; live socket closes.
        b.refresh_devices();
        assert!(*rx.borrow(), "B's live socket must close");
        assert!(b.consume_ws_ticket(&ticket).is_none());
        assert!(b.authenticate(Some(&paired.token)).is_none());
        assert!(b.list_devices().is_empty());

        // B writing its own changes must not resurrect the revoked device.
        let code = b.create_pairing_code(None).code;
        b.exchange_pairing_code(&code, "Tablet", ip(2)).unwrap();
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains(&paired.device_id));
        assert_eq!(a.list_devices().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An instance loaded before an out-of-process revocation (e.g. offline
    /// `args0 device revoke`) must reject the token on its next lookup, and its `last_used_at`
    /// bookkeeping must not write the device back.
    #[cfg(unix)]
    #[test]
    fn stale_instance_rejects_token_revoked_by_another_process() {
        let (dir, path) = temp_store();
        let a = AuthManager::new("admin", Some(path.clone())).unwrap();
        let code = a.create_pairing_code(None).code;
        let paired = a.exchange_pairing_code(&code, "Phone", ip(1)).unwrap();
        let b = AuthManager::new("admin", Some(path.clone())).unwrap();
        let cli = AuthManager::new("", Some(path.clone())).unwrap();
        assert!(cli.revoke_device(&paired.device_id).unwrap());
        assert!(b.authenticate(Some(&paired.token)).is_none());
        assert!(!std::fs::read_to_string(&path)
            .unwrap()
            .contains(&paired.device_id));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn store_watcher_closes_sockets_revoked_by_another_process() {
        let (dir, path) = temp_store();
        let daemon = Arc::new(AuthManager::new("admin", Some(path.clone())).unwrap());
        daemon.spawn_store_watcher();
        let code = daemon.create_pairing_code(None).code;
        let paired = daemon.exchange_pairing_code(&code, "Phone", ip(1)).unwrap();
        let principal = daemon.authenticate(Some(&paired.token)).unwrap();
        let mut rx = daemon.register_ws(&principal).unwrap();

        let cli = AuthManager::new("", Some(path.clone())).unwrap();
        assert!(cli.revoke_device(&paired.device_id).unwrap());
        tokio::time::timeout(DEVICE_STORE_POLL * 3, rx.wait_for(|v| *v))
            .await
            .expect("watcher should close the socket")
            .unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn permission_changes_on_live_store_fail_closed_and_close_sockets() {
        use std::os::unix::fs::PermissionsExt;

        struct CleanupDir(PathBuf);
        impl Drop for CleanupDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        struct ModeGuard(PathBuf, u32);
        impl Drop for ModeGuard {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
            }
        }

        let (dir, path) = temp_store();
        let _cleanup = CleanupDir(dir.clone());
        let m = AuthManager::new("admin", Some(path.clone())).unwrap();
        let code = m.create_pairing_code(None).code;
        let paired = m.exchange_pairing_code(&code, "Phone", ip(1)).unwrap();
        let _file_guard = ModeGuard(path.clone(), 0o600);
        let _dir_guard = ModeGuard(dir.clone(), 0o700);

        let principal = m.authenticate(Some(&paired.token)).unwrap();
        let rx = m.register_ws(&principal).unwrap();
        let ticket = m.mint_ws_ticket(principal.clone());
        assert!(!*rx.borrow());

        // Making devices.toml unreadable invalidates cached records and signals live sockets.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        m.refresh_devices();
        assert!(*rx.borrow(), "live socket must close when store is 0000");
        assert!(m.consume_ws_ticket(&ticket).is_none());
        assert!(m.authenticate(Some(&paired.token)).is_none());
        assert!(m.list_devices().is_empty());
        assert!(*m.register_ws(&principal).unwrap().borrow());

        // Restoring 0600 recovers access.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(m.authenticate(Some(&paired.token)).is_some());
        assert_eq!(m.list_devices().len(), 1);

        // Overly permissive mode (0644) must also fail closed and close sockets.
        let rx2 = m.register_ws(&principal).unwrap();
        let ticket2 = m.mint_ws_ticket(principal.clone());
        assert!(!*rx2.borrow());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(m.authenticate(Some(&paired.token)).is_none());
        assert!(*rx2.borrow(), "live socket must close when store is 0644");
        assert!(m.consume_ws_ticket(&ticket2).is_none());
        assert!(m.list_devices().is_empty());

        // Restoring 0600, then making parent directory unreadable (0000), must also fail closed.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let rx3 = m.register_ws(&principal).unwrap();
        let ticket3 = m.mint_ws_ticket(principal);
        assert!(!*rx3.borrow());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        m.refresh_devices();
        assert!(*rx3.borrow(), "live socket must close when dir is 0000");
        assert!(m.authenticate(Some(&paired.token)).is_none());
        assert!(m.consume_ws_ticket(&ticket3).is_none());

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_store_writers_preserve_revocations() {
        let (dir, path) = temp_store();
        let seed = AuthManager::new("admin", Some(path.clone())).unwrap();
        let code = seed.create_pairing_code(None).code;
        let revoked = seed.exchange_pairing_code(&code, "OldPhone", ip(1)).unwrap();

        const WRITERS: usize = 8;
        let barrier = Arc::new(std::sync::Barrier::new(WRITERS));
        let mut handles = Vec::with_capacity(WRITERS);

        // Thread 0 revokes `revoked` concurrently while threads 1..WRITERS pair new devices.
        {
            let b = Arc::clone(&barrier);
            let p = path.clone();
            let id = revoked.device_id.clone();
            handles.push(std::thread::spawn(move || {
                let m = AuthManager::new("admin", Some(p)).unwrap();
                b.wait();
                assert!(m.revoke_device(&id).unwrap());
                None
            }));
        }
        for i in 1..WRITERS {
            let b = Arc::clone(&barrier);
            let p = path.clone();
            handles.push(std::thread::spawn(move || {
                let m = AuthManager::new("admin", Some(p)).unwrap();
                let code = m.create_pairing_code(None).code;
                b.wait();
                let paired = m
                    .exchange_pairing_code(&code, &format!("Dev{i}"), ip(i as u8 + 10))
                    .unwrap();
                Some(paired)
            }));
        }

        let paired_devices: Vec<PairedDevice> = handles
            .into_iter()
            .filter_map(|h| h.join().unwrap())
            .collect();
        assert_eq!(paired_devices.len(), WRITERS - 1);

        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains(&revoked.device_id));
        let fresh = AuthManager::new("admin", Some(path.clone())).unwrap();
        assert!(fresh.authenticate(Some(&revoked.token)).is_none());
        assert_eq!(fresh.list_devices().len(), WRITERS - 1);
        for dev in &paired_devices {
            assert!(on_disk.contains(&dev.device_id));
            assert!(fresh.authenticate(Some(&dev.token)).is_some());
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(not(unix))]
    #[test]
    fn file_backed_device_store_is_rejected_on_non_unix() {
        let (_dir, path) = temp_store();
        assert!(AuthManager::new("admin", Some(path.clone())).is_err());
        assert!(StoreLock::acquire(&path).is_err());
    }
}
