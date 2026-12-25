mod api;
mod backup;
mod checks;
mod commit_message;
mod daemon;
mod delegation;
mod dispatch;
mod evidence_cache;
mod git_readonly;
mod kernel;
mod mcp;
mod repo_index;
mod routing;
mod runner;
mod self_update;
mod services;
mod state;
mod thread_queue;
mod thread_title;
mod web_assets;
mod workflow;

use anyhow::{bail, Context, Result};
use args0_acp::client::{binary_exists, probe_provider_catalog, ProviderCatalog};
use args0_core::config::{expand_tilde, external_data_dir, ProjectConfig};
use args0_core::models::{ArtifactManifest, MessageKind, Turn, WorkspaceProfile};
use args0_core::optimizer::{ExternalStdioOptimizer, OptimizationPipeline};
use args0_core::packet::{ContextPacket, PacketContextMeta};
use args0_store::artifacts::{ArtifactCas, LinkMode};
use args0_store::backup::{
    list_backups, restore_backup_file, run_backup, verify_backup_file,
};
use args0_store::db::Store;
use clap::{Parser, Subcommand, ValueEnum};
use runner::daemon::{serve_runner_stdio, serve_runner_tcp, RunnerDaemonState};
use state::AppState;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tower_http::services::{ServeDir, ServeFile};
use tracing::{info, warn};

#[derive(Parser)]
#[command(
    name = "args0",
    version,
    about = "Open-source ACP multi-agent research workbench"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliWorkspaceProfile {
    Research,
    Dev,
}

impl From<CliWorkspaceProfile> for WorkspaceProfile {
    fn from(value: CliWorkspaceProfile) -> Self {
        match value {
            CliWorkspaceProfile::Research => WorkspaceProfile::Research,
            CliWorkspaceProfile::Dev => WorkspaceProfile::Dev,
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize `.args0/config.toml` in a project directory.
    Init {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long, value_enum)]
        profile: Option<CliWorkspaceProfile>,
    },
    /// Run the args0 HTTP + WebSocket daemon (and serve the SolidJS PWA).
    Serve {
        /// Project directory to load (repeatable). Without `--project`/`--root`, the projects
        /// saved in `projects.toml` are loaded (or `.` if none).
        #[arg(long = "project")]
        projects: Vec<PathBuf>,
        /// Parent folder to scan 1–2 levels deep for `.args0/config.toml` projects (repeatable).
        #[arg(long = "root")]
        roots: Vec<PathBuf>,
        #[arg(long, default_value = "127.0.0.1:7420")]
        bind: SocketAddr,
        #[arg(long)]
        web_dist: Option<PathBuf>,
        #[arg(long)]
        auth_token: Option<String>,
        #[arg(long)]
        auth_token_env: Option<String>,
        #[arg(long = "allow-origin")]
        allow_origins: Vec<String>,
        /// Extra allowed `Host` header value (repeatable; exact host/IP or `*.suffix` such as
        /// `*.ts.net`). Also read from comma-separated `ARGS0_ALLOWED_HOSTS`.
        #[arg(long = "allow-host")]
        allow_hosts: Vec<String>,
        /// Require authentication for every API/WebSocket request, even from loopback
        /// (also `ARGS0_REQUIRE_AUTH=1`). Always on when bound to a non-loopback address.
        #[arg(long)]
        require_auth: bool,
        /// Listen address of the origin-isolated app preview proxy (SEC-7). Must differ from
        /// `--bind`; `none` (or an empty value) disables previews.
        #[arg(long, default_value = "127.0.0.1:7422")]
        preview_bind: String,
        /// Disable the app preview proxy (same as `--preview-bind none`).
        #[arg(long)]
        no_preview: bool,
        /// Externally reachable preview origin (e.g. a Tailscale or self-hosted reverse proxy
        /// in front of `--preview-bind`), used to build preview URLs. Origin only, no path.
        #[arg(long)]
        preview_base_url: Option<String>,
    },
    /// Create a single-use pairing code for a new remote device (talks to the running daemon).
    Pair {
        /// Code lifetime in seconds.
        #[arg(long, default_value_t = 300)]
        ttl: u64,
        /// Daemon URL (defaults to the one recorded in `daemon.addr`).
        #[arg(long)]
        url: Option<String>,
    },
    /// Reload the running daemon: either pick up a newly installed binary (default) or
    /// reload `.args0/config.toml` and `~/.config/args0/config.toml` in place (`--config`).
    Reload {
        /// Restart immediately instead of waiting for in-flight work to finish.
        #[arg(long)]
        now: bool,
        /// Only print the daemon's self-update status.
        #[arg(long, conflicts_with = "now")]
        status: bool,
        /// Reload user and project configuration files from disk without restarting.
        #[arg(long, conflicts_with_all = ["now", "status"])]
        config: bool,
        /// Daemon URL (defaults to the one recorded in `daemon.addr`).
        #[arg(long)]
        url: Option<String>,
    },
    /// List or revoke paired devices.
    Device {
        #[command(subcommand)]
        action: DeviceCommands,
    },
    /// Create, list, verify, or restore hot, zstd-compressed SQLite backup snapshots.
    Backup {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        keep: Option<usize>,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        list: bool,
        #[arg(long)]
        verify_file: Option<PathBuf>,
        #[arg(long)]
        restore: Option<PathBuf>,
    },
    /// Seal, verify, link, push, pull, or GC Tier-2 experiment artifacts.
    Artifact {
        #[command(subcommand)]
        action: ArtifactCommands,
    },
    /// Run a remote RunnerNode daemon (TCP or stdio/SSH) for ACP & Kernel execution.
    Runner {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long, default_value = "127.0.0.1:7421")]
        bind: SocketAddr,
        #[arg(long)]
        stdio: bool,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        token: Option<String>,
        #[arg(long)]
        token_env: Option<String>,
    },
    /// Inspect token metrics, probe external optimizer plugins, or test packet optimization.
    Optimizer {
        #[command(subcommand)]
        action: OptimizerCommands,
    },
    /// Install, list, or re-pin text-only instruction packs that roles opt into via `packs = [...]`.
    Pack {
        #[command(subcommand)]
        action: PackCommands,
    },
    /// Relay stdio MCP JSON-RPC requests to a local authenticated args0 HTTP MCP bridge.
    McpBridge {
        #[arg(long)]
        endpoint: String,
        #[arg(long)]
        token: Option<String>,
        #[arg(long, default_value = "ARGS0_MCP_TOKEN")]
        token_env: String,
    },
}

#[derive(Subcommand)]
enum DeviceCommands {
    /// List paired devices.
    List {
        #[arg(long)]
        url: Option<String>,
    },
    /// Revoke a paired device (closes its live sessions immediately).
    Revoke {
        id: String,
        #[arg(long)]
        url: Option<String>,
    },
}

#[derive(Subcommand)]
enum PackCommands {
    /// Install a pack from a git repo at a pinned commit (`--git URL --rev SHA --path FILE`)
    /// or from a local file (`--file PATH`). Text only; nothing is executed.
    Add {
        name: String,
        #[arg(long, conflicts_with = "file", requires_all = ["rev", "path"])]
        git: Option<String>,
        /// Full 40-hex commit SHA to pin (required with `--git`).
        #[arg(long)]
        rev: Option<String>,
        /// File inside the repo, e.g. `AGENTS.md`.
        #[arg(long)]
        path: Option<String>,
        #[arg(long, required_unless_present = "git")]
        file: Option<PathBuf>,
        #[arg(long)]
        license: Option<String>,
        /// Install into `~/.config/args0/packs` (all projects) instead of `.args0/packs`.
        #[arg(long)]
        user: bool,
        /// Replace an existing pack with the same name.
        #[arg(long)]
        force: bool,
        #[arg(long, default_value = ".")]
        project: PathBuf,
    },
    /// List installed packs and whether they verify.
    List {
        #[arg(long, default_value = ".")]
        project: PathBuf,
    },
    /// Re-pin a pack's checksum after reviewing a local edit to its `PACK.md`.
    Accept {
        name: String,
        #[arg(long, default_value = ".")]
        project: PathBuf,
    },
}

#[derive(Subcommand)]
enum OptimizerCommands {
    /// Show token optimization & cost-equivalent metrics from state.db.
    Status {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long, default_value_t = 14)]
        days: u32,
        #[arg(long)]
        json: bool,
    },
    /// Inspect repository entry-point analysis or force a rebuild.
    Analyze {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        refresh: bool,
        #[arg(long)]
        json: bool,
    },
    /// Probe the configured (or --cmd) external stdio optimizer plugin.
    Probe {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long, num_args = 1..)]
        cmd: Vec<String>,
        #[arg(long)]
        timeout_ms: Option<u64>,
    },
    /// Dry-run the optimization pipeline on prompt text or a file.
    Test {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long)]
        input: Option<PathBuf>,
        #[arg(long, default_value_t = 0)]
        turns: usize,
    },
}

#[derive(Subcommand)]
enum ArtifactCommands {
    /// Seal an artifact directory into the CAS and optionally write a Tier-1 manifest JSON.
    Seal {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        name: String,
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        manifest_out: Option<PathBuf>,
        #[arg(long)]
        command: Option<String>,
        #[arg(long)]
        record: bool,
    },
    /// Verify a CAS artifact or directory against a sealed SHA-256 manifest.
    Verify {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        manifest: Option<PathBuf>,
        #[arg(long)]
        strict: bool,
    },
    /// List sealed artifacts in the project CAS.
    List {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Link a sealed artifact read-only into a worktree or destination directory.
    Link {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        name: String,
        #[arg(long)]
        dest: PathBuf,
        #[arg(long, default_value = "symlink")]
        mode: String,
    },
    /// Push a sealed artifact and its objects to a remote store.
    Push {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        name: String,
        #[arg(long)]
        remote: Option<String>,
    },
    /// Pull a sealed artifact from a remote store with SHA-256 verification.
    Pull {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        manifest: Option<PathBuf>,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        dest: Option<PathBuf>,
        #[arg(long, default_value = "symlink")]
        mode: String,
    },
    /// Garbage-collect unreferenced objects in the artifact CAS.
    Gc {
        #[arg(long, default_value = ".")]
        project: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let use_stderr_logs = matches!(
        &cli.command,
        Commands::McpBridge { .. } | Commands::Runner { stdio: true, .. }
    );
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "args0=info,tower_http=info".into());
    if use_stderr_logs {
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_writer(std::io::stderr)
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .init();
    }

    match cli.command {
        Commands::Init { project, profile } => {
            let cfg = match profile {
                Some(p) => ProjectConfig::default_for_profile(&project, p.into()),
                None => ProjectConfig::default_for_project(&project),
            };
            let path = cfg.save(&project)?;
            println!("Initialized {}", path.display());
        }
        Commands::Backup {
            project,
            out,
            keep,
            remote,
            list,
            verify_file,
            restore,
        } => {
            handle_backup_cli(project, out, keep, remote, list, verify_file, restore)?;
        }
        Commands::Artifact { action } => {
            handle_artifact_cli(action)?;
        }
        Commands::Runner {
            project,
            bind,
            stdio,
            name,
            token,
            token_env,
        } => {
            handle_runner_cli(project, bind, stdio, name, token, token_env).await?;
        }
        Commands::Optimizer { action } => {
            handle_optimizer_cli(action).await?;
        }
        Commands::Pack { action } => {
            handle_pack_cli(action)?;
        }
        Commands::McpBridge {
            endpoint,
            token,
            token_env,
        } => {
            let resolved_token = token
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| std::env::var(&token_env).ok())
                .unwrap_or_default();
            mcp::run_mcp_bridge_stdio(&endpoint, &resolved_token).await?;
        }
        Commands::Pair { ttl, url } => {
            daemon::cli_pair(url, ttl).await?;
        }
        Commands::Reload {
            now,
            status,
            config,
            url,
        } => {
            if config {
                daemon::cli_reload_config(url).await?;
            } else {
                daemon::cli_reload(url, now, status).await?;
            }
        }
        Commands::Device { action } => match action {
            DeviceCommands::List { url } => daemon::cli_device_list(url).await?,
            DeviceCommands::Revoke { id, url } => daemon::cli_device_revoke(id, url).await?,
        },
        Commands::Serve {
            projects,
            roots,
            bind,
            web_dist,
            auth_token,
            auth_token_env,
            allow_origins,
            allow_hosts,
            require_auth,
            preview_bind,
            no_preview,
            preview_base_url,
        } => {
            let preview = PreviewOptions::from_cli(&preview_bind, no_preview, preview_base_url)?;
            let updater = Arc::new(self_update::SelfUpdater::new(
                args0_core::config::UserConfig::load_or_default().self_update,
            ));
            run_server(ServeOptions {
                projects,
                roots,
                bind,
                web_dist,
                auth_token,
                auth_token_env,
                allow_origins,
                allow_hosts,
                require_auth,
                preview,
                self_update: Arc::clone(&updater),
            })
            .await?;
            // Everything is shut down (listeners closed, services reaped): swap in the new binary.
            #[cfg(unix)]
            if let Some((candidate, exe)) = updater.take_restart() {
                return Err(self_update::exec_restart(candidate, &exe));
            }
        }
    }

    Ok(())
}

enum ExistingApiToken {
    Missing,
    Empty,
    Present(String),
}

fn read_existing_api_token(token_path: &std::path::Path) -> Result<ExistingApiToken> {
    use std::io::Read;

    let link_meta = match std::fs::symlink_metadata(token_path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ExistingApiToken::Missing);
        }
        Err(err) => return Err(err.into()),
    };
    if !link_meta.file_type().is_file() {
        bail!(
            "API token file {} must be a regular file",
            token_path.display()
        );
    }
    let mut file = std::fs::File::open(token_path)?;
    let file_meta = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if !file_meta.is_file() {
            bail!(
                "API token file {} must be a regular file",
                token_path.display()
            );
        }
        if file_meta.dev() != link_meta.dev() || file_meta.ino() != link_meta.ino() {
            let refreshed = std::fs::symlink_metadata(token_path)?;
            if !refreshed.file_type().is_file() {
                bail!(
                    "API token file {} must be a regular file",
                    token_path.display()
                );
            }
            if file_meta.dev() != refreshed.dev() || file_meta.ino() != refreshed.ino() {
                bail!(
                    "API token file {} changed while opening",
                    token_path.display()
                );
            }
        }
        let mode = file_meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            bail!(
                "refusing to load API token from {} with overly permissive mode {:04o}; restrict permissions to 0600 or remove the file to regenerate",
                token_path.display(),
                mode
            );
        }
    }
    let mut existing = String::new();
    file.read_to_string(&mut existing)?;
    let trimmed = existing.trim();
    if trimmed.is_empty() {
        Ok(ExistingApiToken::Empty)
    } else {
        Ok(ExistingApiToken::Present(trimmed.to_string()))
    }
}

fn generate_hex_api_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn write_temp_api_token_file(data_dir: &std::path::Path, token: &str) -> Result<PathBuf> {
    use std::io::Write;

    let tmp_path = data_dir.join(format!(".api.token.{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp_path)?;
    let write_res: Result<()> = (|| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = file.metadata()?.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                bail!(
                    "created temporary API token file {} with unexpected permissions {:04o}",
                    tmp_path.display(),
                    mode
                );
            }
        }
        file.write_all(format!("{token}\n").as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(tmp_path)
}

struct InitLockGuard(PathBuf);

impl Drop for InitLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn try_serialized_token_init(
    data_dir: &std::path::Path,
    token_path: &std::path::Path,
    allow_replace_empty: bool,
) -> Result<Option<String>> {
    let lock_path = data_dir.join(".api.token.init.lock");
    for _ in 0..200 {
        if let ExistingApiToken::Present(tok) = read_existing_api_token(token_path)? {
            return Ok(Some(tok));
        }
        std::fs::create_dir_all(data_dir)?;
        let mut lock_opts = std::fs::OpenOptions::new();
        lock_opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            lock_opts.mode(0o600);
        }
        match lock_opts.open(&lock_path) {
            Ok(_lock) => {
                let _guard = InitLockGuard(lock_path);
                match read_existing_api_token(token_path)? {
                    ExistingApiToken::Present(tok) => return Ok(Some(tok)),
                    ExistingApiToken::Missing => {
                        let generated = generate_hex_api_token();
                        let tmp_path = write_temp_api_token_file(data_dir, &generated)?;
                        return match std::fs::hard_link(&tmp_path, token_path) {
                            Ok(()) => {
                                let _ = std::fs::remove_file(&tmp_path);
                                Ok(Some(generated))
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                                let _ = std::fs::remove_file(&tmp_path);
                                match read_existing_api_token(token_path)? {
                                    ExistingApiToken::Present(tok) => Ok(Some(tok)),
                                    _ => Ok(None),
                                }
                            }
                            Err(_) => {
                                if let Err(err) = std::fs::rename(&tmp_path, token_path) {
                                    let _ = std::fs::remove_file(&tmp_path);
                                    Err(err.into())
                                } else {
                                    Ok(Some(generated))
                                }
                            }
                        };
                    }
                    ExistingApiToken::Empty => {
                        if !allow_replace_empty {
                            return Ok(None);
                        }
                        let generated = generate_hex_api_token();
                        let tmp_path = write_temp_api_token_file(data_dir, &generated)?;
                        if let Err(err) = std::fs::rename(&tmp_path, token_path) {
                            let _ = std::fs::remove_file(&tmp_path);
                            return Err(err.into());
                        }
                        return Ok(Some(generated));
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(err.into()),
        }
    }
    bail!(
        "timed out waiting for API token initialization lock {}",
        lock_path.display()
    );
}

fn load_or_create_api_token_file(data_dir: &std::path::Path) -> Result<(String, PathBuf)> {
    let token_path = data_dir.join("api.token");
    for _attempt in 0..16 {
        match read_existing_api_token(&token_path)? {
            ExistingApiToken::Present(tok) => return Ok((tok, token_path)),
            ExistingApiToken::Missing => {
                std::fs::create_dir_all(data_dir)?;
                let generated = generate_hex_api_token();
                let tmp_path = write_temp_api_token_file(data_dir, &generated)?;
                match std::fs::hard_link(&tmp_path, &token_path) {
                    Ok(()) => {
                        let _ = std::fs::remove_file(&tmp_path);
                        return Ok((generated, token_path));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        let _ = std::fs::remove_file(&tmp_path);
                        continue;
                    }
                    Err(err) => {
                        let _ = std::fs::remove_file(&tmp_path);
                        if let Some(tok) = try_serialized_token_init(data_dir, &token_path, false)? {
                            return Ok((tok, token_path));
                        }
                        return Err(err.into());
                    }
                }
            }
            ExistingApiToken::Empty => {
                if let Some(tok) = try_serialized_token_init(data_dir, &token_path, true)? {
                    return Ok((tok, token_path));
                }
            }
        }
    }
    bail!(
        "failed to initialize API token file {} after repeated contention",
        token_path.display()
    );
}

fn resolve_or_create_server_api_token(
    data_dir: &std::path::Path,
    auth_token: Option<String>,
    auth_token_env: Option<String>,
) -> Result<(String, Option<PathBuf>)> {
    if let Some(tok) = auth_token.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        return Ok((tok, None));
    }
    if let Some(var) = auth_token_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(tok) = std::env::var(var)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            return Ok((tok, None));
        }
    }
    if let Some(tok) = std::env::var("ARGS0_API_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return Ok((tok, None));
    }

    let (token, token_path) = load_or_create_api_token_file(data_dir)?;
    Ok((token, Some(token_path)))
}

fn resolve_allowed_origins(cli_origins: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_norm = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let Some(norm) = api::canonical_origin(trimmed) else {
            warn!(origin = %trimmed, "ignoring invalid --allow-origin/ARGS0_ALLOWED_ORIGINS entry");
            return;
        };
        if !out.iter().any(|existing| existing == &norm) {
            out.push(norm);
        }
    };
    for origin in cli_origins {
        push_norm(&origin);
    }
    if let Ok(env_origins) = std::env::var("ARGS0_ALLOWED_ORIGINS") {
        for origin in env_origins.split(',') {
            push_norm(origin);
        }
    }
    out
}

/// Preview proxy settings for `args0 serve` (SEC-7).
struct PreviewOptions {
    /// `None` disables the preview listener.
    bind: Option<SocketAddr>,
    /// Normalized external origin override (`scheme://host[:port]`).
    base_url: Option<String>,
}

impl PreviewOptions {
    fn from_cli(bind: &str, disabled: bool, base_url: Option<String>) -> Result<Self> {
        let raw = bind.trim();
        let bind = if disabled || raw.is_empty() || raw.eq_ignore_ascii_case("none") {
            None
        } else {
            Some(
                raw.parse::<SocketAddr>()
                    .with_context(|| format!("invalid --preview-bind `{raw}`"))?,
            )
        };
        let base_url = match base_url.map(|s| s.trim().to_string()) {
            Some(url) if !url.is_empty() => {
                let Some(canonical) = api::canonical_origin(&url) else {
                    bail!(
                        "--preview-base-url must be an http(s) origin without path, query or credentials (got `{url}`)"
                    );
                };
                Some(canonical)
            }
            _ => None,
        };
        Ok(Self { bind, base_url })
    }
}

/// Origin browsers use to reach a local listener (unspecified binds map to loopback).
fn local_origin(addr: SocketAddr) -> String {
    let ip = if addr.ip().is_unspecified() {
        match addr {
            SocketAddr::V4(_) => std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            SocketAddr::V6(_) => std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        }
    } else {
        addr.ip()
    };
    let raw = format!("http://{}", SocketAddr::new(ip, addr.port()));
    api::canonical_origin(&raw).unwrap_or(raw)
}

/// Resolves on Ctrl-C or SIGTERM.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
}

/// Upper bound for draining HTTP connections after a shutdown signal.
const SERVER_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

struct ServeOptions {
    self_update: Arc<self_update::SelfUpdater>,
    projects: Vec<PathBuf>,
    roots: Vec<PathBuf>,
    bind: SocketAddr,
    web_dist: Option<PathBuf>,
    auth_token: Option<String>,
    auth_token_env: Option<String>,
    allow_origins: Vec<String>,
    allow_hosts: Vec<String>,
    require_auth: bool,
    preview: PreviewOptions,
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Project roots for `args0 serve`: `--project` + `--root` discovery, else `projects.toml`,
/// else the current directory.
fn resolve_project_roots(projects: Vec<PathBuf>, roots: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    let mut out = projects;
    for root in &roots {
        let root = expand_tilde(root);
        let found = daemon::discover_projects(&root);
        if found.is_empty() {
            warn!(root = %root.display(), "no `.args0/config.toml` projects found under --root");
        }
        out.extend(found);
    }
    if out.is_empty() && roots.is_empty() {
        out = daemon::load_registry(&daemon::registry_path())?;
    }
    if out.is_empty() {
        out.push(PathBuf::from("."));
    }
    Ok(out)
}

/// Default `Host` allowlist: loopback names, the bound IP, hosts of trusted origins, and
/// `--allow-host` / `ARGS0_ALLOWED_HOSTS` entries (SEC-2).
fn build_host_allowlist(
    bind: SocketAddr,
    allowed_origins: &[String],
    allow_hosts: Vec<String>,
) -> args0_server::http_security::HostAllowlist {
    let mut entries: Vec<String> = vec!["127.0.0.1".into(), "localhost".into(), "[::1]".into()];
    if !bind.ip().is_unspecified() {
        entries.push(match bind.ip() {
            std::net::IpAddr::V6(v6) => format!("[{v6}]"),
            ip => ip.to_string(),
        });
    }
    entries.extend(allowed_origins.iter().cloned());
    entries.extend(allow_hosts);
    if let Ok(env_hosts) = std::env::var("ARGS0_ALLOWED_HOSTS") {
        entries.extend(env_hosts.split(',').map(str::to_string));
    }
    let (allow, invalid) = args0_server::http_security::HostAllowlist::new(entries);
    for bad in invalid {
        warn!(host = %bad, "ignoring invalid --allow-host/ARGS0_ALLOWED_HOSTS entry");
    }
    allow
}

async fn run_server(opts: ServeOptions) -> Result<()> {
    let ServeOptions {
        projects,
        roots,
        bind,
        web_dist,
        auth_token,
        auth_token_env,
        allow_origins,
        allow_hosts,
        require_auth,
        preview,
        self_update,
    } = opts;
    let project_roots = resolve_project_roots(projects, roots)?;
    let data_base = args0_core::config::args0_data_base();
    if let Some(pb) = preview.bind {
        // Port 0 means "ephemeral", which can never collide with the workbench listener.
        if pb.port() != 0
            && pb.port() == bind.port()
            && (pb.ip() == bind.ip() || pb.ip().is_unspecified() || bind.ip().is_unspecified())
        {
            bail!(
                "--preview-bind ({pb}) must use a different port than --bind ({bind}): previews must be served on a separate origin (SEC-7)"
            );
        }
    }
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let preview_listener = match preview.bind {
        Some(addr) => Some(
            tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("failed binding preview listener on {addr} (use --preview-bind or --no-preview)"))?,
        ),
        None => None,
    };
    let workbench_origin = local_origin(listener.local_addr()?);
    let preview_origin = match &preview_listener {
        Some(l) => Some(
            preview
                .base_url
                .clone()
                .unwrap_or_else(|| local_origin(l.local_addr().unwrap_or(bind))),
        ),
        None => None,
    };
    if let Some(ref po) = preview_origin {
        if api::origins_equivalent(po, &workbench_origin) {
            bail!("the preview origin ({po}) must differ from the workbench origin (SEC-7)");
        }
    }
    let credential_env_names: Vec<String> = auth_token_env
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let (api_token, token_file) =
        resolve_or_create_server_api_token(&data_base, auth_token, auth_token_env)?;
    let mut allowed_origins = resolve_allowed_origins(allow_origins);
    if let Some(ref po) = preview_origin {
        // SEC-7: preview origins run untrusted app code and must never be trusted workbench
        // CORS origins, even if configured by mistake. That covers the advertised origin
        // (`--preview-base-url`) *and* every origin that reaches the preview listener
        // directly: any http(s) origin on the listener's port (127.0.0.1, localhost, a LAN
        // or tailnet name, ...).
        let listener_port = preview_listener
            .as_ref()
            .and_then(|l| l.local_addr().ok())
            .map(|a| a.port());
        allowed_origins.retain(|o| {
            let excluded = api::origins_equivalent(o, po)
                || listener_port.is_some_and(|p| api::origin_port(o) == Some(p));
            if excluded {
                warn!(origin = %o, "ignoring --allow-origin/ARGS0_ALLOWED_ORIGINS entry that targets the preview origin");
            }
            !excluded
        });
    }
    let hosts = Arc::new(build_host_allowlist(bind, &allowed_origins, allow_hosts));
    let require_auth_always =
        require_auth || env_flag("ARGS0_REQUIRE_AUTH") || !bind.ip().is_loopback();
    let auth = Arc::new(args0_server::auth::AuthManager::new(
        api_token,
        Some(daemon::devices_path()),
    )?);
    // Other daemons / the offline CLI may revoke devices in the shared store.
    auth.spawn_store_watcher();

    if let Some(ref path) = token_file {
        info!(
            token_file = %path.display(),
            "Admin API token (Authorization: Bearer <token>); pair other devices with `args0 pair`"
        );
    }
    info!(
        require_auth_always,
        allowed_hosts = ?hosts.entries(),
        "Remote access: unauthenticated requests are refused whenever auth is required"
    );
    if bind.ip().is_unspecified() {
        info!("Bound to all interfaces: add your LAN/tailnet host names with --allow-host");
    }

    let web = attach_web_ui(axum::Router::new(), web_dist)?;
    let d = daemon::DaemonState::new(
        daemon::DaemonConfig {
            auth,
            allowed_origins: Arc::new(allowed_origins),
            require_auth_always,
            preview_origin: preview_origin.clone(),
            registry_path: Some(daemon::registry_path()),
            credential_env_names,
            self_update: Some(Arc::clone(&self_update)),
        },
        web,
    );
    for root in project_roots {
        if let Err(err) = d.add_project(root.clone(), false).await {
            warn!(root = %root.display(), error = %err, "failed loading project");
        }
    }
    if d.project_count() == 0 {
        bail!("no project could be loaded");
    }
    let app = daemon::daemon_router(d.clone())
        .layer(axum::middleware::from_fn_with_state(
            hosts,
            args0_server::http_security::enforce_allowed_host,
        ))
        .layer(axum::middleware::from_fn(
            args0_server::http_security::workbench_headers_layer,
        ));

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let wait_shutdown = |mut rx: tokio::sync::watch::Receiver<bool>| async move {
        while !*rx.borrow() {
            if rx.changed().await.is_err() {
                break;
            }
        }
    };
    tokio::spawn(Arc::clone(&self_update).run(d.clone()));
    #[cfg(unix)]
    {
        let sighup_daemon = d.clone();
        let mut sighup_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            let mut hup = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            {
                Ok(s) => s,
                Err(err) => {
                    warn!(error = %err, "Failed registering SIGHUP config reload handler");
                    return;
                }
            };
            loop {
                let got_hup = tokio::select! {
                    _ = sighup_shutdown.wait_for(|s| *s) => false,
                    sig = hup.recv() => sig.is_some(),
                };
                if !got_hup {
                    break;
                }
                info!("Received SIGHUP; reloading user and project configs");
                let report = sighup_daemon.reload_all_configs().await;
                for proj in report.projects {
                    if let Some(r) = proj.report {
                        info!(
                            project_id = %proj.id,
                            project = %r.project,
                            changed = ?r.changed_sections,
                            sessions_reset = r.sessions_reset,
                            "Reloaded project config"
                        );
                    } else if let Some(err) = proj.error {
                        warn!(
                            project_id = %proj.id,
                            root = %proj.root,
                            error = %err,
                            "Failed reloading project config on SIGHUP"
                        );
                    }
                }
            }
        });
    }
    let mut restart_rx = self_update.restart_signal();
    tokio::spawn(async move {
        tokio::select! {
            _ = shutdown_signal() => info!("Shutdown requested; stopping services"),
            _ = restart_rx.wait_for(|r| *r) => info!("Self-update restart; stopping services"),
        }
        let _ = shutdown_tx.send(true);
    });

    let _addr_guard = match daemon::DaemonAddrGuard::write(&workbench_origin) {
        Ok(g) => Some(g),
        Err(err) => {
            warn!(error = %err, "failed writing daemon.addr");
            None
        }
    };
    info!("Listening on {workbench_origin} (bind {bind})");
    let workbench = async {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(wait_shutdown(shutdown_rx.clone()))
        .await
    };
    let preview_server = async {
        match preview_listener {
            Some(l) => {
                info!(
                    preview_origin = preview_origin.as_deref().unwrap_or_default(),
                    bind = %l.local_addr().map(|a| a.to_string()).unwrap_or_default(),
                    "Serving origin-isolated app previews"
                );
                let resolver: Arc<dyn args0_server::preview::PreviewTargetResolver> =
                    Arc::new(d.clone());
                axum::serve(
                    l,
                    args0_server::preview::preview_router(resolver, preview_origin.clone()),
                )
                    .with_graceful_shutdown(wait_shutdown(shutdown_rx.clone()))
                    .await
            }
            None => {
                info!("App preview proxy disabled");
                Ok(())
            }
        }
    };
    let servers = async { tokio::join!(workbench, preview_server) };
    let drain_deadline = async {
        wait_shutdown(shutdown_rx.clone()).await;
        tokio::time::sleep(SERVER_DRAIN_TIMEOUT).await;
    };
    let mut result = Ok(());
    tokio::select! {
        (wb, pv) = servers => {
            if let Err(err) = wb.and(pv) {
                result = Err(err.into());
            }
        }
        _ = drain_deadline => warn!("Timed out draining HTTP connections; forcing shutdown"),
    }
    // Reap every supervised service process group before exiting.
    d.shutdown_all().await;
    result
}

fn resolve_cli_cas(project: &PathBuf) -> Result<(ProjectConfig, PathBuf, ArtifactCas)> {
    let project_root = project.canonicalize().unwrap_or_else(|_| project.clone());
    let cfg = ProjectConfig::load_or_default(&project_root)?;
    let data_dir = external_data_dir(&project_root);
    let cas_dir = cfg
        .artifacts
        .cas_dir
        .as_deref()
        .map(expand_tilde)
        .unwrap_or_else(|| data_dir.join("artifacts"));
    let cas = ArtifactCas::open(&cas_dir)?;
    Ok((cfg, project_root, cas))
}

fn parse_link_mode(raw: &str) -> Result<LinkMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "symlink" => Ok(LinkMode::Symlink),
        "hardlink" => Ok(LinkMode::Hardlink),
        other => bail!("unsupported link mode `{other}` (expected symlink or hardlink)"),
    }
}

fn cli_git_head(project_root: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.is_empty() {
        None
    } else {
        Some(sha)
    }
}

fn handle_backup_cli(
    project: PathBuf,
    out: Option<PathBuf>,
    keep: Option<usize>,
    remote: Option<String>,
    list: bool,
    verify_file: Option<PathBuf>,
    restore: Option<PathBuf>,
) -> Result<()> {
    let project_root = project.canonicalize().unwrap_or(project);
    let cfg = ProjectConfig::load_or_default(&project_root)?;
    let data_dir = external_data_dir(&project_root);

    if let Some(vf) = verify_file {
        let rep = verify_backup_file(&vf)?;
        println!(
            "{}: {} (bytes={}, uncompressed={}, sha256={}, integrity={}, conversations={}, messages={})",
            if rep.ok { "OK" } else { "FAILED" },
            rep.filename,
            rep.bytes,
            rep.uncompressed_bytes,
            rep.sha256,
            rep.integrity_check,
            rep.conversation_count,
            rep.message_count
        );
        if !rep.ok {
            if let Some(err) = rep.error {
                eprintln!("ERROR: {err}");
            }
            std::process::exit(1);
        }
        return Ok(());
    }

    if let Some(snap_path) = restore {
        let db_path = data_dir.join("state.db");
        let rep = restore_backup_file(&snap_path, &db_path)?;
        println!(
            "Restored {} -> {} (conversations={}, messages={}, integrity={})",
            snap_path.display(),
            db_path.display(),
            rep.conversation_count,
            rep.message_count,
            rep.integrity_check
        );
        return Ok(());
    }

    let target_dir = out
        .as_deref()
        .map(expand_tilde)
        .or_else(|| cfg.backup.target_dir.as_deref().map(expand_tilde))
        .unwrap_or_else(|| data_dir.join("backups"));

    if list {
        let snaps = list_backups(&target_dir)?;
        if snaps.is_empty() {
            println!("No backup snapshots in {}", target_dir.display());
        } else {
            for s in snaps {
                println!("{}  {} B  sha256={}", s.filename, s.bytes, &s.sha256[..12]);
            }
        }
        return Ok(());
    }

    let store = Store::open(data_dir.join("state.db"))?;
    let keep_n = keep.unwrap_or(cfg.backup.keep_snapshots);
    let remote_uri = remote.or(cfg.backup.remote);
    let res = run_backup(&store, &target_dir, keep_n, remote_uri.as_deref())?;
    println!(
        "Created backup snapshot: {} ({} bytes, sha256={})",
        res.snapshot.path, res.snapshot.bytes, res.snapshot.sha256
    );
    if !res.pruned.is_empty() {
        println!("Pruned {} old snapshot(s): {}", res.pruned.len(), res.pruned.join(", "));
    }
    if res.remote_pushed {
        println!(
            "Uploaded snapshot to remote: {}",
            res.remote_uri.as_deref().unwrap_or("")
        );
    } else if let Some(err) = res.remote_error {
        eprintln!("Remote upload failed: {err}");
        std::process::exit(1);
    }
    Ok(())
}

fn handle_artifact_cli(action: ArtifactCommands) -> Result<()> {
    match action {
        ArtifactCommands::Seal {
            project,
            name,
            dir,
            manifest_out,
            command,
            record,
        } => {
            let (_cfg, project_root, cas) = resolve_cli_cas(&project)?;
            let git_commit = cli_git_head(&project_root);
            let manifest = cas.seal(
                &name,
                &dir,
                git_commit,
                None,
                command,
                manifest_out.as_deref(),
            )?;
            println!(
                "Sealed {} ({} files, {} bytes, root={}) in {}",
                manifest.name,
                manifest.files.len(),
                manifest.total_bytes,
                manifest.sha256_root,
                cas.root().display()
            );
            if let Some(out) = manifest_out {
                println!("Wrote manifest: {}", out.display());
            }
            if record {
                let data_dir = external_data_dir(&project_root);
                let store = Store::open(data_dir.join("state.db"))?;
                let mut meta = HashMap::new();
                meta.insert("artifact_name".into(), serde_json::json!(manifest.name));
                meta.insert("sha256_root".into(), serde_json::json!(manifest.sha256_root));
                meta.insert("file_count".into(), serde_json::json!(manifest.files.len()));
                meta.insert("total_bytes".into(), serde_json::json!(manifest.total_bytes));
                meta.insert(
                    "title".into(),
                    serde_json::json!(format!("Sealed artifact: {}", manifest.name)),
                );
                let content = format!(
                    "Sealed artifact `{}`\n- sha256_root: `{}`\n- files: {} ({} bytes)",
                    manifest.name,
                    manifest.sha256_root,
                    manifest.files.len(),
                    manifest.total_bytes
                );
                let msg = store.insert_message(
                    "main",
                    MessageKind::Artifact,
                    None,
                    &content,
                    &[],
                    None,
                    None,
                    None,
                    &meta,
                )?;
                println!("Recorded stream message #{}", msg.id);
            }
        }
        ArtifactCommands::Verify {
            project,
            name,
            dir,
            manifest,
            strict,
        } => {
            let (_cfg, _root, cas) = resolve_cli_cas(&project)?;
            let report = match (dir, manifest, name) {
                (Some(d), Some(mpath), _) => {
                    let raw = std::fs::read_to_string(&mpath)?;
                    let parsed: ArtifactManifest = serde_json::from_str(&raw)?;
                    cas.verify_dir(&d, &parsed, strict)?
                }
                (Some(d), None, Some(n)) => {
                    let m = cas.resolve_manifest(&n)?;
                    cas.verify_dir(&d, &m, strict)?
                }
                (None, None, Some(n)) => cas.verify_cas(&n)?,
                (None, Some(mpath), None) | (None, Some(mpath), Some(_)) => {
                    let raw = std::fs::read_to_string(&mpath)?;
                    let parsed: ArtifactManifest = serde_json::from_str(&raw)?;
                    cas.verify_cas(&parsed.sha256_root)?
                }
                (Some(_), None, None) => {
                    bail!("specify --name or --manifest along with --dir")
                }
                (None, None, None) => {
                    bail!("specify --name or --manifest to verify")
                }
            };

            if report.ok {
                println!(
                    "OK: {} verified ({} files, {} bytes, root={})",
                    report.name, report.checked_files, report.total_bytes, report.sha256_root
                );
            } else {
                if report.root_hash_mismatch {
                    eprintln!("MISMATCH: root sha256 verification failed");
                }
                for m in &report.missing {
                    eprintln!("MISSING: {m}");
                }
                for m in &report.modified {
                    eprintln!("MODIFIED: {m}");
                }
                for e in &report.extra {
                    eprintln!("EXTRA: {e}");
                }
                std::process::exit(1);
            }
        }
        ArtifactCommands::List { project, json } => {
            let (_cfg, _root, cas) = resolve_cli_cas(&project)?;
            let items = cas.list_manifests()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else if items.is_empty() {
                println!("No sealed artifacts in {}", cas.root().display());
            } else {
                for a in items {
                    println!(
                        "{}  root={}  files={}  bytes={}  objects={}",
                        a.name,
                        &a.sha256_root[..12],
                        a.file_count,
                        a.total_bytes,
                        a.present_objects
                    );
                }
            }
        }
        ArtifactCommands::Link {
            project,
            name,
            dest,
            mode,
        } => {
            let (_cfg, _root, cas) = resolve_cli_cas(&project)?;
            let link_mode = parse_link_mode(&mode)?;
            let res = cas.link_into(&name, &dest, link_mode)?;
            println!(
                "Linked {} ({} files, {} bytes) -> {}",
                res.name, res.file_count, res.total_bytes, res.dest
            );
        }
        ArtifactCommands::Push {
            project,
            name,
            remote,
        } => {
            let (cfg, _root, cas) = resolve_cli_cas(&project)?;
            let remote_uri = remote
                .or(cfg.artifacts.remote)
                .context("specify --remote or set [artifacts].remote in .args0/config.toml")?;
            let rep = cas.push(&name, &remote_uri)?;
            println!(
                "Pushed {} (root={}) to {}: {} uploaded ({} B), {} skipped",
                rep.name,
                &rep.sha256_root[..12],
                rep.remote,
                rep.transferred_objects,
                rep.transferred_bytes,
                rep.skipped_objects
            );
        }
        ArtifactCommands::Pull {
            project,
            name,
            manifest,
            remote,
            dest,
            mode,
        } => {
            let (cfg, _root, cas) = resolve_cli_cas(&project)?;
            let remote_uri = remote
                .or(cfg.artifacts.remote)
                .context("specify --remote or set [artifacts].remote in .args0/config.toml")?;
            let rep = cas.pull(name.as_deref(), &remote_uri, manifest.as_deref())?;
            println!(
                "Pulled {} (root={}) from {}: {} downloaded ({} B), {} cached",
                rep.name,
                &rep.sha256_root[..12],
                rep.remote,
                rep.transferred_objects,
                rep.transferred_bytes,
                rep.skipped_objects
            );
            if let Some(d) = dest {
                let link_mode = parse_link_mode(&mode)?;
                let lres = cas.link_into(&rep.sha256_root, &d, link_mode)?;
                println!("Linked {} -> {}", lres.name, lres.dest);
            }
        }
        ArtifactCommands::Gc { project } => {
            let (_cfg, _root, cas) = resolve_cli_cas(&project)?;
            let rep = cas.gc()?;
            println!(
                "GC complete: removed {} object(s), reclaimed {} bytes ({} remaining)",
                rep.removed_objects, rep.reclaimed_bytes, rep.remaining_objects
            );
        }
    }
    Ok(())
}

async fn handle_runner_cli(
    project: PathBuf,
    bind: SocketAddr,
    stdio: bool,
    name: Option<String>,
    token: Option<String>,
    token_env: Option<String>,
) -> Result<()> {
    let project_root = project.canonicalize().unwrap_or(project);
    let config = ProjectConfig::load_layered(&project_root)?;
    let data_dir = external_data_dir(&project_root).join("runner");
    std::fs::create_dir_all(&data_dir)?;

    let resolved_token = token
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            token_env
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|var| std::env::var(var).ok())
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            std::env::var("ARGS0_RUNNER_TOKEN")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });

    let node_name = name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            std::env::var("HOSTNAME")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("{}-runner", config.project_name))
        });

    let daemon_state = Arc::new(RunnerDaemonState::new(
        node_name.clone(),
        project_root.clone(),
        data_dir,
        config,
        resolved_token.clone(),
    ));

    if stdio {
        serve_runner_stdio(daemon_state).await
    } else {
        if !bind.ip().is_loopback() && resolved_token.is_none() {
            warn!(
                bind = %bind,
                "Runner listening on non-loopback address without an auth token; set --token or --token-env ARGS0_RUNNER_TOKEN"
            );
        }
        let listener = tokio::net::TcpListener::bind(bind).await?;
        info!(
            node = %node_name,
            project = %project_root.display(),
            bind = %bind,
            auth_required = resolved_token.is_some(),
            "Starting args0 runner daemon"
        );
        serve_runner_tcp(daemon_state, listener).await
    }
}

fn handle_pack_cli(action: PackCommands) -> Result<()> {
    use args0_core::packs;
    match action {
        PackCommands::Add {
            name,
            git,
            rev,
            path,
            file,
            license,
            user,
            force,
            project,
        } => {
            packs::validate_name(&name)?;
            let base = if user {
                packs::user_packs_dir()
            } else {
                packs::project_packs_dir(&project)
            };
            if base.join(&name).exists() && !force {
                anyhow::bail!("pack {name:?} already exists in {}; pass --force to replace it", base.display());
            }
            let (source, body) = match (git, file) {
                (Some(url), _) => {
                    let body = fetch_git_file(
                        &url,
                        rev.as_deref().unwrap_or_default(),
                        path.as_deref().unwrap_or_default(),
                    )?;
                    (url, body)
                }
                (None, Some(file)) => {
                    let body = std::fs::read_to_string(&file)
                        .with_context(|| format!("failed reading {}", file.display()))?;
                    (file.display().to_string(), body)
                }
                (None, None) => anyhow::bail!("pass --git URL --rev SHA --path FILE, or --file PATH"),
            };
            let manifest = packs::PackManifest {
                name: name.clone(),
                source,
                path,
                rev,
                license,
                sha256: String::new(),
            };
            let dir = packs::install_pack(&base, manifest, &body)?;
            println!(
                "Installed pack {name:?} into {} ({} bytes, sha256 {}).",
                dir.display(),
                body.len(),
                packs::sha256_hex(body.as_bytes())
            );
            println!("Review {}/{} before enabling it, then add `packs = [\"{name}\"]` to a [[roles]] entry.", dir.display(), packs::BODY_FILE);
        }
        PackCommands::List { project } => {
            let found = packs::list_packs(&packs::search_dirs(&project));
            if found.is_empty() {
                println!("No packs installed.");
            }
            for (dir, loaded) in found {
                match loaded {
                    Ok(pack) => println!(
                        "{:<24} ok   {} bytes  {}  {}",
                        pack.label(),
                        pack.body.len(),
                        pack.manifest.license.as_deref().unwrap_or("-"),
                        dir.display()
                    ),
                    Err(err) => println!("{:<24} FAIL {err:#}", dir.display()),
                }
            }
        }
        PackCommands::Accept { name, project } => {
            packs::validate_name(&name)?;
            let dir = packs::search_dirs(&project)
                .into_iter()
                .map(|base| base.join(&name))
                .find(|dir| dir.join(packs::MANIFEST_FILE).is_file())
                .ok_or_else(|| anyhow::anyhow!("pack {name:?} is not installed"))?;
            let manifest = packs::accept_pack(&dir)?;
            println!("Re-pinned {name:?} at sha256 {}.", manifest.sha256);
        }
    }
    Ok(())
}

/// Fetches one file from `url` at exactly `rev` with plain git (no checkout, nothing executed).
fn fetch_git_file(url: &str, rev: &str, path: &str) -> Result<String> {
    if rev.len() != 40 || !rev.chars().all(|c| c.is_ascii_hexdigit()) {
        anyhow::bail!("--rev must be a full 40-hex commit SHA so the pack stays pinned");
    }
    if path.is_empty() || path.starts_with('-') || path.contains("..") {
        anyhow::bail!("invalid --path {path:?}");
    }
    // Only plain transports: no `ext::`/`fd::` helpers, which could run commands.
    if !(url.starts_with("https://") || url.starts_with("file://")) {
        anyhow::bail!("--git must be an https:// (or file://) URL, got {url:?}");
    }
    let tmp = std::env::temp_dir().join(format!("args0-pack-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp)?;
    let git = |args: &[&str]| -> Result<String> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&tmp)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .context("failed to run git")?;
        if !out.status.success() {
            anyhow::bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let result = (|| {
        git(&["init", "-q"])?;
        git(&["fetch", "-q", "--depth", "1", "--", url, rev])?;
        let fetched = git(&["rev-parse", "FETCH_HEAD"])?;
        if !fetched.trim().eq_ignore_ascii_case(rev) {
            anyhow::bail!("fetched {} instead of pinned {rev}", fetched.trim());
        }
        git(&["show", &format!("{rev}:{path}")])
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

async fn handle_optimizer_cli(action: OptimizerCommands) -> Result<()> {
    match action {
        OptimizerCommands::Analyze {
            project,
            refresh,
            json,
        } => {
            let project_root = project.canonicalize()?;
            let cfg = ProjectConfig::load_or_default(&project_root)?;
            let data_dir = external_data_dir(&project_root);
            let store = Store::open(data_dir.join("state.db"))?;
            let manager = Arc::new(repo_index::RepoAnalysisManager::new(&project_root, &data_dir, &cfg));
            manager.refresh(cfg.clone(), store, refresh).await?;
            let snapshot = manager.saved_snapshot(&cfg);
            if json {
                println!("{}", serde_json::to_string_pretty(&snapshot.as_deref())?);
            } else if let Some(snapshot) = snapshot {
                let symbols: usize = snapshot.indexed_files.iter().map(|file| file.symbols.len()).sum();
                println!("HEAD {}", snapshot.head_sha);
                println!(
                    "{} indexed files, {symbols} symbols, {} commits, {} completed tasks mined",
                    snapshot.indexed_files.len(),
                    snapshot.git_commits.len(),
                    snapshot.thread_history.len(),
                );
                if !snapshot.repo_orientation.is_empty() {
                    println!("{}", snapshot.repo_orientation);
                }
                let usage = &snapshot.usage_profile;
                println!(
                    "Unused reads {:.1}% ({} of {} across {} turns)",
                    usage.unused_read_pct, usage.unused_reads, usage.unique_reads, usage.turns_analyzed,
                );
                println!(
                    "Mean pre-edit tool calls: {:.1} cold, {:.1} warm",
                    usage.avg_pre_edit_calls_cold, usage.avg_pre_edit_calls_warm,
                );
                for (path, count) in usage.chunk_hunted_files.iter().take(5) {
                    println!("Chunk-hunted file {path} ({count} ranged reads)");
                }
                println!("Signal weights {}", serde_json::to_string(&snapshot.calibrated_weights)?);
                let test = &snapshot.backtest_summary;
                println!(
                    "Backtest across {} tasks: Hit@1 {}, Hit@3 {}, Hit@5 {}",
                    test.evaluated_tasks, test.hit_at_1, test.hit_at_3, test.hit_at_5,
                );
            } else {
                println!("Repository analysis is disabled.");
            }
        }
        OptimizerCommands::Status {
            project,
            days,
            json,
        } => {
            let project_root = project.canonicalize().unwrap_or(project);
            let cfg = ProjectConfig::load_or_default(&project_root)?;
            let data_dir = external_data_dir(&project_root);
            let store = Store::open(data_dir.join("state.db"))?;
            let dash = store.query_token_metrics(
                days,
                None,
                cfg.optimizer.daily_token_budget,
                cfg.optimizer.budget_warn_pct,
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&dash)?);
            } else {
                println!(
                    "Token Optimizer Status ({}, {}d window):",
                    cfg.project_name, days
                );
                println!(
                    "  Runs: {} | Input: {} | Output: {} | Cached: {} ({:.1}% hit)",
                    dash.totals.runs,
                    dash.totals.input_tokens,
                    dash.totals.output_tokens,
                    dash.totals.cached_tokens,
                    dash.totals.cache_hit_rate_pct
                );
                println!(
                    "  Saved Est: {} tokens ({:.1}% compaction) | Prefix Stability: {:.1}%",
                    dash.totals.saved_tokens_estimate,
                    dash.totals.compaction_ratio_pct,
                    dash.totals.cache_prefix_stability_pct
                );
                println!(
                    "  Est. API Value: ${:.4} | Est. Saved: ${:.4} | Budget: {}",
                    dash.totals.cost_equivalent_usd,
                    dash.totals.saved_cost_equivalent_usd,
                    dash.totals
                        .daily_token_budget
                        .map(|b| format!("{}/{} ({})", dash.totals.today_tokens, b, dash.totals.budget_status))
                        .unwrap_or_else(|| "unconfigured".into())
                );
                if dash.by_pack.iter().any(|p| !p.packs.is_empty()) {
                    println!("  By instruction pack (per run averages):");
                    for p in &dash.by_pack {
                        let runs = p.runs.max(1) as f64;
                        println!(
                            "    {:<12} {:<28} runs {:>4} | out/run {:>8.0} | in/run {:>9.0} | $/run {:.4}",
                            p.role,
                            if p.packs.is_empty() { "(none)" } else { p.packs.as_str() },
                            p.runs,
                            p.output_tokens as f64 / runs,
                            p.input_tokens as f64 / runs,
                            p.cost_equivalent_usd / runs
                        );
                    }
                }
                if let Some(ref cmd) = cfg.optimizer.external_plugin_cmd {
                    println!("  External plugin: {}", cmd.join(" "));
                } else {
                    println!("  External plugin: none");
                }
            }
        }
        OptimizerCommands::Probe {
            project,
            cmd,
            timeout_ms,
        } => {
            let project_root = project.canonicalize().unwrap_or(project);
            let cfg = ProjectConfig::load_or_default(&project_root)?;
            let effective_cmd = if cmd.is_empty() {
                cfg.optimizer.external_plugin_cmd.unwrap_or_default()
            } else {
                cmd
            };
            if effective_cmd.is_empty() {
                bail!("no external optimizer command configured (pass --cmd or set [optimizer].external_plugin_cmd)");
            }
            let ext = ExternalStdioOptimizer::new(
                effective_cmd,
                timeout_ms.unwrap_or(cfg.optimizer.external_plugin_timeout_ms),
                cfg.optimizer.external_plugin_env,
            );
            let info = ext.probe().await?;
            println!("{}", serde_json::to_string_pretty(&info)?);
        }
        OptimizerCommands::Test {
            project,
            prompt,
            input,
            turns,
        } => {
            let project_root = project.canonicalize().unwrap_or(project);
            let cfg = ProjectConfig::load_or_default(&project_root)?;
            let user_prompt = if let Some(path) = input {
                std::fs::read_to_string(&path)
                    .with_context(|| format!("failed reading {}", path.display()))?
            } else {
                prompt.unwrap_or_else(|| {
                    "## Referenced Items\n### #1 [Result]\nExample verbose output\n\n## Instruction\nVerify #1".into()
                })
            };
            let history_turns: Vec<Turn> = (0..turns)
                .map(|i| Turn {
                    role: if i % 2 == 0 { "user" } else { "assistant" }.into(),
                    content: format!("Sample thread turn #{i}"),
                })
                .collect();
            let pkt = ContextPacket {
                system_prompt: cfg
                    .roles
                    .first()
                    .map(|r| r.standing_discipline.clone())
                    .unwrap_or_default(),
                user_prompt,
                referenced_ids: Vec::new(),
                estimated_input_chars: 0,
                history_turns,
                include_system: true,
                context: PacketContextMeta::default(),
            };
            let pipeline = OptimizationPipeline::from_config(&cfg.optimizer);
            let (_opt, rep) = pipeline.run(pkt).await?;
            println!("{}", serde_json::to_string_pretty(&rep)?);
        }
    }
    Ok(())
}

fn attach_web_ui(app: axum::Router, web_dist: Option<PathBuf>) -> Result<axum::Router> {
    if let Some(dir) = web_dist {
        if !dir.is_dir() {
            anyhow::bail!("--web-dist directory does not exist: {}", dir.display());
        }
        let index = dir.join("index.html");
        info!(web_ui = %dir.display(), source = "disk", "Serving web UI");
        return Ok(
            app.fallback_service(ServeDir::new(dir).not_found_service(ServeFile::new(index))),
        );
    }

    if web_assets::has_embedded_web() {
        info!(
            web_ui = "embedded",
            files = web_assets::embedded_file_count(),
            "Serving web UI"
        );
        return Ok(app.fallback(web_assets::serve_embedded));
    }

    let fallback_dir = PathBuf::from("web/dist");
    if fallback_dir.is_dir() {
        let index = fallback_dir.join("index.html");
        info!(web_ui = "web/dist", source = "disk-fallback", "Serving web UI");
        return Ok(app.fallback_service(
            ServeDir::new(fallback_dir).not_found_service(ServeFile::new(index)),
        ));
    }

    warn!(
        "No embedded web UI and no web/dist directory found; serving API only. Run `pnpm --dir web build` before building or pass --web-dist."
    );
    Ok(app)
}

fn spawn_startup_catalog_probe(state: AppState) {
    let cfg = state.config_snapshot();
    let targets = api::collect_configured_providers(&cfg.acp);
    for (name, spec) in targets {
        if !binary_exists(&spec.program) {
            continue;
        }
        {
            let mut map = state.provider_catalogs.lock().unwrap();
            let entry = map
                .entry(name.clone())
                .or_insert_with(|| ProviderCatalog::unprobed(&name, &spec.program, true));
            entry.probing = true;
        }
        let st = state.clone();
        tokio::spawn(async move {
            let cat = probe_provider_catalog(
                &name,
                &spec,
                &st.project_root,
                &HashMap::new(),
                Duration::from_secs(20),
            )
            .await;
            st.set_catalog(cat.clone());
            st.broadcast_json(&serde_json::json!({
                "type": "provider_catalog",
                "catalog": cat,
            }));
            api::sync_quota_after_catalog_probe(&st, &name, &spec, &cat).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use args0_acp::worktree::WorktreeManager;
    use args0_store::blobs::BlobStore;
    use args0_acp::client::PermissionDecision;
    use args0_core::config::{AcpCommandSpec, ProjectConfig};
    use args0_core::models::{AcpProvider, GitPolicy, MessageKind, Role, RoleClass, SessionMode};
    use serde_json::Value;
    use std::collections::HashMap;
    use std::process::Command as StdCommand;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use uuid::Uuid;

    struct TestWsClient {
        reader: BufReader<tokio::net::TcpStream>,
    }

    impl TestWsClient {
        async fn send_frame(&mut self, opcode: u8, payload: &[u8]) {
            let mut frame = Vec::with_capacity(payload.len() + 14);
            frame.push(0x80 | (opcode & 0x0f));
            let len = payload.len();
            if len < 126 {
                frame.push(0x80 | (len as u8));
            } else if len <= u16::MAX as usize {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(len as u16).to_be_bytes());
            } else {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(len as u64).to_be_bytes());
            }
            let mask = [0x12u8, 0x34, 0x56, 0x78];
            frame.extend_from_slice(&mask);
            for (i, b) in payload.iter().enumerate() {
                frame.push(b ^ mask[i % 4]);
            }
            let stream = self.reader.get_mut();
            stream.write_all(&frame).await.unwrap();
            stream.flush().await.unwrap();
        }

        async fn send_text(&mut self, text: &str) {
            self.send_frame(0x1, text.as_bytes()).await;
        }

        async fn recv_text(&mut self) -> Option<String> {
            let mut text_buf = Vec::new();
            loop {
                let mut hdr = [0u8; 2];
                if self.reader.read_exact(&mut hdr).await.is_err() {
                    return None;
                }
                let fin = (hdr[0] & 0x80) != 0;
                let opcode = hdr[0] & 0x0f;
                let masked = (hdr[1] & 0x80) != 0;
                let len_byte = hdr[1] & 0x7f;
                let len: usize = match len_byte {
                    0..=125 => len_byte as usize,
                    126 => {
                        let mut ext = [0u8; 2];
                        self.reader.read_exact(&mut ext).await.ok()?;
                        u16::from_be_bytes(ext) as usize
                    }
                    127 => {
                        let mut ext = [0u8; 8];
                        self.reader.read_exact(&mut ext).await.ok()?;
                        u64::from_be_bytes(ext) as usize
                    }
                    _ => unreachable!(),
                };
                let mask = if masked {
                    let mut m = [0u8; 4];
                    self.reader.read_exact(&mut m).await.ok()?;
                    Some(m)
                } else {
                    None
                };
                let mut payload = vec![0u8; len];
                self.reader.read_exact(&mut payload).await.ok()?;
                if let Some(m) = mask {
                    for (i, b) in payload.iter_mut().enumerate() {
                        *b ^= m[i % 4];
                    }
                }
                match opcode {
                    0x8 => return None,
                    0x9 => self.send_frame(0xA, &payload).await,
                    0xA => {}
                    0x1 | 0x0 => {
                        text_buf.extend_from_slice(&payload);
                        if fin {
                            return Some(String::from_utf8(text_buf).unwrap());
                        }
                    }
                    _ => {}
                }
            }
        }

        async fn recv_json_timeout(&mut self, dur: std::time::Duration) -> Value {
            let txt = tokio::time::timeout(dur, self.recv_text())
                .await
                .expect("timed out waiting for ws frame")
                .expect("ws closed unexpectedly");
            serde_json::from_str(&txt).unwrap()
        }
    }

    async fn ws_connect(
        addr: std::net::SocketAddr,
        headers: &[(&str, &str)],
    ) -> (u16, String, Option<TestWsClient>) {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut extra = String::new();
        for (k, v) in headers {
            extra.push_str(&format!("{k}: {v}\r\n"));
        }
        let req = format!(
            "GET /ws HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{extra}\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        let mut reader = BufReader::new(stream);
        let mut head = String::new();
        let mut status_code: Option<u16> = None;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.unwrap();
            if n == 0 {
                break;
            }
            if status_code.is_none() {
                status_code = line.split_whitespace().nth(1).and_then(|s| s.parse().ok());
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            head.push_str(&line);
        }
        let code = status_code.unwrap_or(0);
        let client = if code == 101 {
            Some(TestWsClient { reader })
        } else {
            None
        };
        (code, head, client)
    }

    async fn http_request_with_headers(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> (u16, String, String) {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut extra = String::new();
        for (k, v) in headers {
            extra.push_str(&format!("{k}: {v}\r\n"));
        }
        let req = if let Some(b) = body {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                b.len()
            )
        } else {
            format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{extra}Connection: close\r\n\r\n")
        };
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let raw = String::from_utf8_lossy(&buf).into_owned();
        let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap();
        let status_line = head.lines().next().unwrap();
        let code: u16 = status_line.split_whitespace().nth(1).unwrap().parse().unwrap();
        (code, head.to_string(), resp_body.to_string())
    }

    async fn http_request_full(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> (u16, String, String) {
        http_request_with_headers(addr, method, path, &[], body).await
    }

    async fn http_request(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> (u16, String) {
        let (code, _, resp_body) = http_request_full(addr, method, path, body).await;
        (code, resp_body)
    }

    async fn http_get(addr: std::net::SocketAddr, path: &str) -> (u16, String) {
        http_request(addr, "GET", path, None).await
    }

    async fn http_request_auth(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        token: &str,
        body: Option<&str>,
    ) -> (u16, String) {
        let auth = format!("Bearer {token}");
        let (code, _, resp_body) =
            http_request_with_headers(addr, method, path, &[("Authorization", &auth)], body).await;
        (code, resp_body)
    }

    async fn http_get_auth(addr: std::net::SocketAddr, path: &str, token: &str) -> (u16, String) {
        http_request_auth(addr, "GET", path, token, None).await
    }

    fn run_git(dir: &std::path::Path, args: &[&str]) {
        let out = StdCommand::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[tokio::test]
    async fn end_to_end_dispatch_streams_resolves_permission_captures_diff_and_serves_rest() {
        let root = std::env::temp_dir().join(format!("args0-e2e-test-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();

        run_git(&repo, &["init"]);
        std::fs::write(repo.join("README.md"), "# test\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let mock_script = root.join("mock_e2e_acp.py");
        std::fs::write(
            &mock_script,
            r#"import json, os, sys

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
            "result": {"protocolVersion": 1, "agentCapabilities": {}}
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/new":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"sessionId": "e2e-sess-1"}
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/prompt":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "e2e-sess-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_edit",
                    "title": "Edit README.md",
                    "kind": "edit",
                    "status": "pending",
                    "rawInput": {"file": "README.md"}
                }
            }
        }) + "\n")
        sys.stdout.flush()

        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "session/request_permission",
            "params": {
                "sessionId": "e2e-sess-1",
                "toolCall": {"toolCallId": "tc_edit", "title": "Edit README.md"},
                "options": [{"optionId": "allow_once", "name": "Allow", "kind": "allow_once"}]
            }
        }) + "\n")
        sys.stdout.flush()

        resp = json.loads(sys.stdin.readline())
        assert resp["result"]["outcome"]["optionId"] == "allow_once"

        with open(os.path.join(os.getcwd(), "README.md"), "a") as f:
            f.write("Updated by mock ACP\n")

        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "e2e-sess-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_edit",
                    "status": "completed",
                    "rawOutput": "ok"
                }
            }
        }) + "\n")
        sys.stdout.flush()

        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "e2e-sess-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"text": "Updated README.md cleanly."}
                }
            }
        }) + "\n")
        sys.stdout.flush()

        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"stopReason": "end_turn"}
        }) + "\n")
        sys.stdout.flush()
"#,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.acp.agy = AcpCommandSpec {
            program: "python3".into(),
            args: vec![mock_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.roles = vec![Role {
            name: "Proposer".into(),
            provider: AcpProvider::Agy,
            model: None,
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: RoleClass::Worker,
            default_mode: SessionMode::Continue,
            git_policy: GitPolicy::ReviewGated,
            worktree_scope: None,
            default_lease: None,
            kernel_access: true,
            want_verdict: false,
            verdict_schema: None,
            can_record: true,
            can_search_records: true,
            can_delegate: true,
            auto_approve_permissions: Some(false),
            runner_node: None,
            standing_discipline: "Be concise.".into(),
            packs: Vec::new(),
            tool_isolation: None,
            models: Vec::new(),
            review_strategy: None,
            routing: args0_core::models::RoleRoutingPolicy::default(),
        }];

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let mut state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        state.agents_dir = root.join("agents");

        let inv = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Proposer"),
                "@Proposer update README",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();

        let mut rx = state.tx.subscribe();
        let role = state.config_snapshot().roles[0].clone();
        let st_dispatch = state.clone();
        let handle = tokio::spawn(async move {
            dispatch::run_role_dispatch(
                st_dispatch,
                "main".into(),
                inv.id,
                role,
                "@Proposer update README".into(),
                vec![],
                None,
                None,
            )
            .await
        });

        let mut seen_events = Vec::new();
        let mut perm_resolved = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            let Ok(Ok(raw)) =
                tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await
            else {
                break;
            };
            let val: Value = serde_json::from_str(&raw).unwrap();
            let evt_type = val["type"].as_str().unwrap_or("").to_string();
            seen_events.push(evt_type.clone());
            if evt_type == "permission_request" {
                let req_id = val["permission"]["request_id"].as_str().unwrap().to_string();
                let entry = state.pending_permissions.lock().unwrap().remove(&req_id).unwrap();
                let _ = entry.tx.send(PermissionDecision::Selected {
                    option_id: "allow_once".into(),
                });
                perm_resolved = true;
            } else if evt_type == "run_finished" {
                break;
            }
        }

        let res_msg = handle.await.unwrap().unwrap();
        assert!(perm_resolved);
        assert!(seen_events.contains(&"run_started".to_string()));
        assert!(seen_events.contains(&"run_tool_call".to_string()));
        assert!(seen_events.contains(&"permission_request".to_string()));
        assert!(seen_events.contains(&"run_delta".to_string()));
        assert!(seen_events.contains(&"message".to_string()));
        assert!(seen_events.contains(&"run_finished".to_string()));

        assert_eq!(res_msg.content, "Updated README.md cleanly.");
        assert!(res_msg.diff_blob.is_some());

        // Verify REST endpoints over live axum server:
        // /api/diffs, /api/messages/{id}/diff, /api/blobs/{hash}, /api/worktrees
        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (code, diffs_body) = http_get(addr, "/api/diffs").await;
        assert_eq!(code, 200);
        let diffs_json: Vec<Value> = serde_json::from_str(&diffs_body).unwrap();
        assert_eq!(diffs_json.len(), 1);
        assert_eq!(diffs_json[0]["id"].as_i64().unwrap(), res_msg.id);
        assert_eq!(diffs_json[0]["additions"].as_u64().unwrap(), 1);

        let (code, msg_diff_body) =
            http_get(addr, &format!("/api/messages/{}/diff", res_msg.id)).await;
        assert_eq!(code, 200);
        let msg_diff_json: Value = serde_json::from_str(&msg_diff_body).unwrap();
        assert!(msg_diff_json["unified_diff"]
            .as_str()
            .unwrap()
            .contains("Updated by mock ACP"));

        let blob_hash = res_msg.diff_blob.unwrap();
        let (code, blob_body) = http_get(addr, &format!("/api/blobs/{blob_hash}")).await;
        assert_eq!(code, 200);
        assert!(blob_body.contains("Updated by mock ACP"));

        let (code, wt_body) = http_get(addr, "/api/worktrees").await;
        assert_eq!(code, 200);
        let wt_json: Vec<Value> = serde_json::from_str(&wt_body).unwrap();
        assert_eq!(wt_json.len(), 1);
        assert_eq!(wt_json[0]["slug"].as_str().unwrap(), "thread-main");

        server_task.abort();
        // Shutdown persistent session cleanly before removing temp dir.
        state.sessions.reset_session("main", "Proposer", None).await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn probes_catalog_updates_roles_and_dispatches_model_thinking_and_mode() {
        let root = std::env::temp_dir().join(format!("args0-roles-test-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();

        let mock_script = root.join("mock_catalog_acp.py");
        std::fs::write(
            &mock_script,
            r#"import json, sys

state = {"model": "gemini-2.5-pro", "thought_level": "medium", "mode": "code"}

def cfg_opts():
    return [
        {
            "id": "model",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": state["model"],
            "options": [
                {"value": "orchestrator-neon", "name": "Orchestrator (Neon)"},
                {"value": "gemini-2.5-pro", "name": "Gemini 2.5 Pro"},
            ],
        },
        {
            "id": "thought_level",
            "name": "Thinking Level",
            "category": "thought_level",
            "type": "select",
            "currentValue": state["thought_level"],
            "options": [
                {"value": "low", "name": "Low"},
                {"value": "high", "name": "High"},
            ],
        },
        {
            "id": "mode",
            "name": "Mode",
            "category": "mode",
            "type": "select",
            "currentValue": state["mode"],
            "options": [
                {"value": "code", "name": "Code"},
                {"value": "plan", "name": "Plan"},
            ],
        },
    ]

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
                "agentInfo": {"name": "Antigravity ACP", "version": "1.5.30"},
                "agentCapabilities": {}
            }
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/new":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"sessionId": "cat-sess-1", "configOptions": cfg_opts()}
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/set_config_option":
        cid = msg["params"]["configId"]
        val = msg["params"]["value"]
        if cid in state:
            state[cid] = val
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"configOptions": cfg_opts()}
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/prompt":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "cat-sess-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"text": f"cfg={state['model']}/{state['thought_level']}/{state['mode']}"}
                }
            }
        }) + "\n")
        sys.stdout.flush()
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"stopReason": "end_turn"}
        }) + "\n")
        sys.stdout.flush()
"#,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.acp.agy = AcpCommandSpec {
            program: "python3".into(),
            args: vec![mock_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let mut state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        state.agents_dir = root.join("agents");

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Probe agy provider catalog over HTTP.
        let (code, probe_body) =
            http_request(addr, "POST", "/api/acp/probe", Some(r#"{"provider":"agy"}"#)).await;
        assert_eq!(code, 200);
        let catalogs: Vec<Value> = serde_json::from_str(&probe_body).unwrap();
        assert_eq!(catalogs.len(), 1);
        assert_eq!(catalogs[0]["models"][0]["name"], "Orchestrator (Neon)");
        assert_eq!(catalogs[0]["thinking_levels"][1]["value"], "high");

        // 2. Save updated role configuration via PUT /api/roles.
        let update_payload = serde_json::json!({
            "default_role": "Planner",
            "roles": [{
                "name": "Planner",
                "provider": "agy",
                "model": "orchestrator-neon",
                "thinking_level": "high",
                "agent_mode": "plan",
                "acp_config": {},
                "role_class": "worker",
                "default_mode": "fresh",
                "git_policy": "scratch",
                "kernel_access": true,
                "want_verdict": false,
                "can_record": true,
                "can_search_records": true,
                "can_delegate": true,
                "standing_discipline": "Think deeply."
            }]
        })
        .to_string();
        let (code, roles_body) =
            http_request(addr, "PUT", "/api/roles", Some(&update_payload)).await;
        assert_eq!(code, 200);
        let roles_resp: Value = serde_json::from_str(&roles_body).unwrap();
        assert_eq!(roles_resp["default_role"], "Planner");
        assert!(repo.join(".args0/config.toml").exists());

        // Verify persisted config reloads cleanly with model/thinking/mode.
        let reloaded = ProjectConfig::load_or_default(&repo).unwrap();
        assert_eq!(reloaded.roles[0].model.as_deref(), Some("orchestrator-neon"));
        assert_eq!(reloaded.roles[0].thinking_level.as_deref(), Some("high"));
        assert_eq!(reloaded.roles[0].agent_mode.as_deref(), Some("plan"));

        // 3. Dispatch using the updated role and verify ACP session received all overrides.
        let inv = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Planner"),
                "@Planner run check",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let role = state.config_snapshot().roles[0].clone();
        let res_msg = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv.id,
            role,
            "@Planner run check".into(),
            vec![],
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(res_msg.content, "cfg=orchestrator-neon/high/plan");
        assert_eq!(
            res_msg.meta.get("model").and_then(Value::as_str),
            Some("orchestrator-neon")
        );
        assert_eq!(
            res_msg.meta.get("thinking_level").and_then(Value::as_str),
            Some("high")
        );
        assert_eq!(
            res_msg.meta.get("agent_mode").and_then(Value::as_str),
            Some("plan")
        );

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn manages_agents_tests_auth_diagnostics_and_installs_from_registry() {
        let root = std::env::temp_dir().join(format!("args0-agents-test-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        let pkg_src = root.join("pkg_src");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&pkg_src).unwrap();

        let mock_bin = pkg_src.join("codex-acp");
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
                "agentInfo": {"name": "Codex ACP", "version": "0.9.1"},
                "agentCapabilities": {},
                "authMethods": [{"id": "chatgpt", "name": "Sign in with ChatGPT"}]
            }
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/new":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": "codex-sess-1",
                "configOptions": [{
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "gpt-5-codex",
                    "options": [{"value": "gpt-5-codex", "name": "GPT-5 Codex"}]
                }]
            }
        }) + "\n")
        sys.stdout.flush()
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&mock_bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&mock_bin, perms).unwrap();
        }

        let archive_path = root.join("codex-acp.tar.gz");
        let tar_out = StdCommand::new("tar")
            .args(["-czf"])
            .arg(&archive_path)
            .arg("-C")
            .arg(&pkg_src)
            .arg("codex-acp")
            .output()
            .unwrap();
        assert!(tar_out.status.success());

        let plat = args0_acp::registry::current_platform_key();
        let registry_file = root.join("registry.json");
        let reg_json = serde_json::json!({
            "version": "1",
            "agents": [{
                "id": "codex-acp",
                "name": "Codex",
                "version": "0.9.1",
                "description": "Codex ACP Adapter",
                "distribution": {
                    "binary": {
                        plat: {
                            "archive": format!("file://{}", archive_path.display()),
                            "cmd": "./codex-acp",
                            "args": []
                        }
                    }
                }
            }]
        });
        std::fs::write(&registry_file, serde_json::to_string_pretty(&reg_json).unwrap()).unwrap();

        let cfg = ProjectConfig::default_for_project(&repo);
        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let mut state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        state.agents_dir = root.join("agents");
        state.registry_url = format!("file://{}", registry_file.display());

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Registry fetch returns codex-acp.
        let (code, reg_body) = http_get(addr, "/api/acp/registry?refresh=true").await;
        assert_eq!(code, 200);
        let reg_resp: Value = serde_json::from_str(&reg_body).unwrap();
        assert!(reg_resp["from_network"].as_bool().unwrap());
        assert_eq!(reg_resp["agents"][0]["id"], "codex-acp");
        assert!(!reg_resp["agents"][0]["connected"].as_bool().unwrap());

        // 2. Install from registry configures codex, saves config.toml, and probes live capabilities.
        let (code, inst_body) = http_request(
            addr,
            "POST",
            "/api/acp/registry/install",
            Some(r#"{"agent_id":"codex-acp"}"#),
        )
        .await;
        assert_eq!(code, 200);
        let inst_resp: Value = serde_json::from_str(&inst_body).unwrap();
        assert_eq!(inst_resp["provider_key"], "codex");
        assert!(inst_resp["catalog"]["available"].as_bool().unwrap());
        assert_eq!(inst_resp["catalog"]["models"][0]["model_id"], "gpt-5-codex");
        assert_eq!(
            inst_resp["catalog"]["auth_methods"][0]["name"],
            "Sign in with ChatGPT"
        );
        assert!(inst_resp["catalog"]["latency_ms"].as_u64().is_some());

        // 3. Health and agents overview now report codex = true.
        let (code, health_body) = http_get(addr, "/api/health").await;
        assert_eq!(code, 200);
        let health_json: Value = serde_json::from_str(&health_body).unwrap();
        assert!(health_json["acp"]["codex"].as_bool().unwrap());

        let (code, agents_body) = http_get(addr, "/api/acp/agents").await;
        assert_eq!(code, 200);
        let agents_json: Value = serde_json::from_str(&agents_body).unwrap();
        assert!(agents_json["agents"].as_array().unwrap().len() >= 3);

        // 4. Test endpoint returns fresh latency & models; PUT updates custom agent cleanly.
        let (code, test_body) = http_request(
            addr,
            "POST",
            "/api/acp/test",
            Some(r#"{"provider":"codex"}"#),
        )
        .await;
        assert_eq!(code, 200);
        let test_json: Value = serde_json::from_str(&test_body).unwrap();
        assert_eq!(test_json["agent_name"], "Codex ACP");

        let custom_payload = serde_json::json!({
            "provider": "my-custom",
            "program": mock_bin.to_string_lossy(),
            "args": [],
            "env": {"FOO": "bar"}
        })
        .to_string();
        let (code, upd_body) =
            http_request(addr, "PUT", "/api/acp/agents", Some(&custom_payload)).await;
        assert_eq!(code, 200);
        let upd_json: Value = serde_json::from_str(&upd_body).unwrap();
        assert_eq!(upd_json["provider"], "my-custom");
        assert!(upd_json["available"].as_bool().unwrap());

        let (code, _) =
            http_request(addr, "DELETE", "/api/acp/agents/my-custom", None).await;
        assert_eq!(code, 204);

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn serves_embedded_web_ui_health_metadata_and_web_dist_override() {
        let root = std::env::temp_dir().join(format!("args0-web-embed-test-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();

        let cfg = ProjectConfig::default_for_project(&repo);
        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);

        // Missing --web-dist override fails cleanly.
        let missing_dir = root.join("does-not-exist");
        assert!(attach_web_ui(api::router(state.clone()), Some(missing_dir)).is_err());

        // Default server uses embedded web UI when built.
        let app = attach_web_ui(api::router(state.clone()), None).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (code, health_body) = http_get(addr, "/api/health").await;
        assert_eq!(code, 200);
        let health_json: Value = serde_json::from_str(&health_body).unwrap();
        assert_eq!(health_json["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            health_json["web_embedded"].as_bool().unwrap(),
            web_assets::has_embedded_web()
        );

        if web_assets::has_embedded_web() {
            let (code, head, body) = http_request_full(addr, "GET", "/", None).await;
            assert_eq!(code, 200);
            let head_lc = head.to_ascii_lowercase();
            assert!(head_lc.contains("content-type: text/html; charset=utf-8"));
            assert!(head_lc.contains("cache-control: no-cache"));
            assert!(body.contains("<div id=\"root\">"));

            let (code, head, body) = http_request_full(addr, "HEAD", "/", None).await;
            assert_eq!(code, 200);
            assert!(head
                .to_ascii_lowercase()
                .contains("content-type: text/html; charset=utf-8"));
            assert!(body.is_empty());

            let (code, head, _) =
                http_request_full(addr, "GET", "/manifest.webmanifest", None).await;
            assert_eq!(code, 200);
            let head_lc = head.to_ascii_lowercase();
            assert!(head_lc.contains("content-type: application/manifest+json; charset=utf-8"));
            assert!(head_lc.contains("cache-control: no-cache"));

            let (code, head, _) = http_request_full(addr, "GET", "/sw.js", None).await;
            assert_eq!(code, 200);
            assert!(head.to_ascii_lowercase().contains("cache-control: no-cache"));

            let (code, head, body) = http_request_full(addr, "GET", "/review/diff", None).await;
            assert_eq!(code, 200);
            assert!(head
                .to_ascii_lowercase()
                .contains("content-type: text/html; charset=utf-8"));
            assert!(body.contains("<div id=\"root\">"));

            let (code, _) = http_get(addr, "/assets/does-not-exist.js").await;
            assert_eq!(code, 404);

            let (code, api_body) = http_get(addr, "/api/does-not-exist").await;
            assert_eq!(code, 404);
            assert!(!api_body.contains("<html"));
        }

        server_task.abort();

        // Explicit --web-dist override takes precedence over embedded assets.
        let custom_dist = root.join("custom_dist");
        std::fs::create_dir_all(&custom_dist).unwrap();
        std::fs::write(
            custom_dist.join("index.html"),
            "<!doctype html><html><body>custom-override</body></html>",
        )
        .unwrap();
        let override_app = attach_web_ui(api::router(state), Some(custom_dist)).unwrap();
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let server_task2 = tokio::spawn(async move {
            let _ = axum::serve(listener2, override_app).await;
        });

        let (code, body) = http_get(addr2, "/").await;
        assert_eq!(code, 200);
        assert!(body.contains("custom-override"));

        server_task2.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn dispatches_verdict_and_auto_records_then_manages_ledger_conversations_files_and_promote()
    {
        let root = std::env::temp_dir().join(format!("args0-m2-e2e-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("reports")).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join("src/lib.rs"), "pub fn gate() -> bool { false }\n").unwrap();
        std::fs::write(repo.join("reports/summary.md"), "# Study\n\nAll good.\n").unwrap();
        std::fs::write(
            repo.join("reports/plot.svg"),
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><circle r=\"4\"/></svg>",
        )
        .unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let runner_script = root.join("mock_runner.py");
        std::fs::write(
            &runner_script,
            r##"import json, os, sys

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
        sys.stdout.flush()
    elif m == "session/new":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"run-1"}}) + "\n")
        sys.stdout.flush()
    elif m == "session/prompt":
        with open(os.path.join(os.getcwd(), "src/lib.rs"), "w") as f:
            f.write("pub fn gate() -> bool { true }\n")
        with open(os.path.join(os.getcwd(), "model.pt"), "w") as f:
            f.write("ignored-weights")
        out_text = (
            "Implemented gate fix.\n\n"
            "```args0-record\n"
            "{\"title\":\"Gate Fix\",\"content\":\"Enabled gate() on seed 42\",\"tags\":[\"gate\",\"sri\"]}\n"
            "```\n\n"
            "```args0-citation\n"
            "{\"title\":\"Relational Core\",\"authors\":\"Biswas\",\"year\":2026,\"url\":\"https://example.org/paper\"}\n"
            "```\n"
        )
        sys.stdout.write(json.dumps({
            "jsonrpc":"2.0","method":"session/update",
            "params":{"sessionId":"run-1","update":{"sessionUpdate":"agent_message_chunk","content":{"text":out_text}}}
        }) + "\n")
        sys.stdout.flush()
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}}) + "\n")
        sys.stdout.flush()
"##,
        )
        .unwrap();

        let referee_script = root.join("mock_referee.py");
        std::fs::write(
            &referee_script,
            r##"import json, sys

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
        sys.stdout.flush()
    elif m == "session/new":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"ref-1"}}) + "\n")
        sys.stdout.flush()
    elif m == "session/prompt":
        out_text = (
            "Independent review passed.\n\n"
            "```args0-verdict\n"
            "{\"verdict\":\"confirmed\",\"null_test\":\"label-shuffle\",\"null_result\":\"0.50 chance\",\"evidence\":\"unittest pass\",\"reasoning\":\"Gain disappears under null.\"}\n"
            "```\n"
        )
        sys.stdout.write(json.dumps({
            "jsonrpc":"2.0","method":"session/update",
            "params":{"sessionId":"ref-1","update":{"sessionUpdate":"agent_message_chunk","content":{"text":out_text}}}
        }) + "\n")
        sys.stdout.flush()
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}}) + "\n")
        sys.stdout.flush()
"##,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.acp.codex = AcpCommandSpec {
            program: "python3".into(),
            args: vec![runner_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.acp.claude_code = AcpCommandSpec {
            program: "python3".into(),
            args: vec![referee_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Dispatch Runner -> produces diff + auto-records Record & Citation.
        let runner_role = state
            .config_snapshot()
            .roles
            .into_iter()
            .find(|r| r.name == "Runner")
            .unwrap();
        let inv1 = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Runner"),
                "@Runner fix gate",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let runner_msg = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv1.id,
            runner_role,
            "@Runner fix gate".into(),
            vec![],
            None,
            None,
        )
        .await
        .unwrap();
        assert!(runner_msg.diff_blob.is_some());

        // 2. Dispatch Referee referencing runner_msg -> extracts structured Confirmed verdict.
        let referee_role = state
            .config_snapshot()
            .roles
            .into_iter()
            .find(|r| r.name == "Referee")
            .unwrap();
        let inv2 = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Referee"),
                &format!("@Referee check #{}", runner_msg.id),
                &[runner_msg.id],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let referee_msg = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv2.id,
            referee_role,
            format!("@Referee check #{}", runner_msg.id),
            vec![runner_msg.id],
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            referee_msg
                .verdict
                .as_ref()
                .map(|v| serde_json::to_value(&v.verdict).unwrap()),
            Some(serde_json::json!("confirmed"))
        );

        // 3. Verify /api/diffs includes verdict_summary = "confirmed".
        let (code, diffs_body) = http_get(addr, "/api/diffs").await;
        assert_eq!(code, 200);
        let diffs_json: Vec<Value> = serde_json::from_str(&diffs_body).unwrap();
        assert_eq!(diffs_json[0]["verdict_summary"], "confirmed");

        // 4. Ledger query, safe special-char search, CRUD, and manual verdict override.
        let (code, ledger_body) = http_get(addr, "/api/ledger?verdict=confirmed").await;
        assert_eq!(code, 200);
        let ledger_json: Value = serde_json::from_str(&ledger_body).unwrap();
        assert_eq!(ledger_json["hits"].as_array().unwrap().len(), 1);
        assert!(ledger_json["counts"]["records"].as_u64().unwrap() >= 1);
        assert!(ledger_json["counts"]["citations"].as_u64().unwrap() >= 1);

        let (code, _) = http_get(addr, "/api/ledger?q=needs-this-null%20%22test%22").await;
        assert_eq!(code, 200);

        let (code, created_body) = http_request(
            addr,
            "POST",
            "/api/ledger",
            Some(
                &serde_json::json!({
                    "kind": "knowledge",
                    "title": "Eval invariant",
                    "content": format!("Always check #{}", runner_msg.id),
                    "tags": ["invariant"]
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 201);
        let created_json: Value = serde_json::from_str(&created_body).unwrap();
        let kid = created_json["id"].as_i64().unwrap();

        let (code, upd_body) = http_request(
            addr,
            "PUT",
            &format!("/api/ledger/{kid}"),
            Some(r#"{"content":"Updated invariant","tags":["invariant","verified"]}"#),
        )
        .await;
        assert_eq!(code, 200);
        let upd_json: Value = serde_json::from_str(&upd_body).unwrap();
        assert_eq!(upd_json["content"], "Updated invariant");

        let (code, _) = http_request(addr, "DELETE", &format!("/api/ledger/{kid}"), None).await;
        assert_eq!(code, 204);

        // 5. Conversations CRUD.
        let (code, conv_body) = http_request(
            addr,
            "POST",
            "/api/conversations",
            Some(r#"{"title":"Null Study"}"#),
        )
        .await;
        assert_eq!(code, 201);
        let conv_json: Value = serde_json::from_str(&conv_body).unwrap();
        let conv_id = conv_json["id"].as_str().unwrap().to_string();

        let (code, _) = http_request(
            addr,
            "PATCH",
            &format!("/api/conversations/{conv_id}"),
            Some(r#"{"title":"Null Study v2"}"#),
        )
        .await;
        assert_eq!(code, 200);

        let (code, _) = http_request(addr, "DELETE", "/api/conversations/main", None).await;
        assert_eq!(code, 400);

        let (code, _) =
            http_request(addr, "DELETE", &format!("/api/conversations/{conv_id}"), None).await;
        assert_eq!(code, 204);

        // 6. Files & Reports endpoints + SVG sandbox + traversal guard.
        let (code, files_body) = http_get(addr, "/api/files?q=summary").await;
        assert_eq!(code, 200);
        let files_json: Value = serde_json::from_str(&files_body).unwrap();
        assert_eq!(files_json["entries"][0]["path"], "reports/summary.md");

        let (code, content_body) =
            http_get(addr, "/api/files/content?path=reports/summary.md").await;
        assert_eq!(code, 200);
        let content_json: Value = serde_json::from_str(&content_body).unwrap();
        assert_eq!(content_json["kind"], "markdown");

        let (code, raw_head, _) =
            http_request_full(addr, "GET", "/api/files/raw?path=reports/plot.svg", None).await;
        assert_eq!(code, 200);
        let raw_head_lc = raw_head.to_ascii_lowercase();
        assert!(raw_head_lc.contains("content-security-policy: sandbox"));
        assert!(raw_head_lc.contains("x-content-type-options: nosniff"));

        let (code, _) = http_get(addr, "/api/files/content?path=../secret.txt").await;
        assert_eq!(code, 400);

        // 7. Worktree status + Commit + Promote + Audit Trail.
        let (code, wt_status_body) = http_get(addr, "/api/worktrees/thread-main/status").await;
        assert_eq!(code, 200);
        let wt_status_json: Value = serde_json::from_str(&wt_status_body).unwrap();
        assert!(wt_status_json["has_confirmed_verdict"].as_bool().unwrap());
        assert_eq!(wt_status_json["dirty_files"].as_u64().unwrap(), 2);

        // Dirty target repo produces 409 Conflict on Head promote.
        std::fs::write(repo.join("dirty.tmp"), "dirty").unwrap();
        let (code, _) = http_request(
            addr,
            "POST",
            "/api/worktrees/thread-main/promote",
            Some(r#"{"mode":"head","files":["src/lib.rs"],"message":"promote gate fix"}"#),
        )
        .await;
        assert_eq!(code, 409);
        std::fs::remove_file(repo.join("dirty.tmp")).unwrap();

        // Clean repo promotes cleanly and records audit trail.
        let (code, prom_body) = http_request(
            addr,
            "POST",
            "/api/worktrees/thread-main/promote",
            Some(r#"{"mode":"head","files":["src/lib.rs"],"message":"promote gate fix"}"#),
        )
        .await;
        assert_eq!(code, 200);
        let prom_json: Value = serde_json::from_str(&prom_body).unwrap();
        assert_eq!(prom_json["mode"], "head");
        assert_eq!(
            std::fs::read_to_string(repo.join("src/lib.rs")).unwrap(),
            "pub fn gate() -> bool { true }\n"
        );

        let updated_runner = state.store.get_message(runner_msg.id).unwrap().unwrap();
        assert!(updated_runner.meta.contains_key("promoted_commit"));

        // Discard clears remaining ignored/untracked worktree clutter if desired, or verify worktree discard works.
        let (code, _) = http_request(
            addr,
            "POST",
            "/api/worktrees/thread-main/discard",
            Some(r#"{}"#),
        )
        .await;
        assert_eq!(code, 204);

        server_task.abort();
        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn m3_python_cow_kernel_fork_promote_inspect_and_record_over_http() {
        let root = std::env::temp_dir().join(format!("args0-m3-kernel-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("helper.py"), "BASE = 21\n").unwrap();

        let cfg = ProjectConfig::default_for_project(&repo);
        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Start kernel and execute main cell importing local module.
        let (code, start_body) = http_request(addr, "POST", "/api/kernel/start", Some("{}")).await;
        assert_eq!(code, 200);
        let start_json: Value = serde_json::from_str(&start_body).unwrap();
        assert_eq!(start_json["status"], "running");

        let (code, exec_body) = http_request(
            addr,
            "POST",
            "/api/kernel/exec",
            Some(r#"{"code":"import helper\nx = helper.BASE * 2\nx","record_message":false}"#),
        )
        .await;
        assert_eq!(code, 200);
        let exec_json: Value = serde_json::from_str(&exec_body).unwrap();
        assert_eq!(exec_json["result"]["value"], "42");
        let main_cell_id = exec_json["cell"]["id"].as_str().unwrap().to_string();

        // 2. Create COW fork, mutate x in fork, verify main x stays 42.
        let (code, fork_body) = http_request(
            addr,
            "POST",
            "/api/kernel/forks",
            Some(r#"{"label":"null-check"}"#),
        )
        .await;
        assert_eq!(code, 201);
        let fork_json: Value = serde_json::from_str(&fork_body).unwrap();
        let fork_id = fork_json["fork_id"].as_str().unwrap().to_string();

        let (code, fork_exec_body) = http_request(
            addr,
            "POST",
            "/api/kernel/exec",
            Some(
                &serde_json::json!({
                    "fork_id": fork_id,
                    "code": "x = 999\nreport = {'gain': 0.42}\nbad = lambda z: z",
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 200);
        let fork_exec_json: Value = serde_json::from_str(&fork_exec_body).unwrap();
        assert_eq!(fork_exec_json["result"]["error"], Value::Null);

        let (code, inspect_main) =
            http_get(addr, "/api/kernel/inspect?name=x").await;
        assert_eq!(code, 200);
        let inspect_json: Value = serde_json::from_str(&inspect_main).unwrap();
        assert_eq!(inspect_json["repr"], "42");

        // 3. Promote picklable + unpicklable bindings from fork to main.
        let (code, prom_body) = http_request(
            addr,
            "POST",
            &format!("/api/kernel/forks/{fork_id}/promote"),
            Some(r#"{"names":["report","bad"],"record_message":true}"#),
        )
        .await;
        assert_eq!(code, 200);
        let prom_json: Value = serde_json::from_str(&prom_body).unwrap();
        assert_eq!(prom_json["promoted"], serde_json::json!(["report"]));
        assert_eq!(prom_json["failed"].as_array().unwrap().len(), 1);

        // Verify promoted report is available in main and cell can be recorded as #ID.
        let (code, check_body) = http_request(
            addr,
            "POST",
            "/api/kernel/exec",
            Some(r#"{"code":"report['gain']","record_message":true}"#),
        )
        .await;
        assert_eq!(code, 200);
        let check_json: Value = serde_json::from_str(&check_body).unwrap();
        assert_eq!(check_json["result"]["value"], "0.42");
        assert!(check_json["cell"]["message_id"].is_i64());

        let (code, rec_body) = http_request(
            addr,
            "POST",
            &format!("/api/kernel/cells/{main_cell_id}/record"),
            Some(r#"{"conversation_id":"main"}"#),
        )
        .await;
        assert_eq!(code, 200);
        let rec_msg: Value = serde_json::from_str(&rec_body).unwrap();
        assert_eq!(rec_msg["kind"], "cell");

        // 4. Close fork, restart, and stop kernel cleanly.
        let (code, _) = http_request(
            addr,
            "DELETE",
            &format!("/api/kernel/forks/{fork_id}"),
            None,
        )
        .await;
        assert_eq!(code, 204);

        let (code, restart_body) =
            http_request(addr, "POST", "/api/kernel/restart", Some("{}")).await;
        assert_eq!(code, 200);
        let restart_json: Value = serde_json::from_str(&restart_body).unwrap();
        assert!(restart_json["main_bindings"].as_array().unwrap().is_empty());

        let (code, stop_body) = http_request(addr, "POST", "/api/kernel/stop", None).await;
        assert_eq!(code, 200);
        let stop_json: Value = serde_json::from_str(&stop_body).unwrap();
        assert_eq!(stop_json["status"], "stopped");

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn m3_sealed_artifacts_cas_backups_and_scheduler_over_http() {
        let root = std::env::temp_dir().join(format!("args0-m3-vault-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        let remote_dir = root.join("remote");
        let repo2 = root.join("repo2");
        let data2 = root.join("data2");
        std::fs::create_dir_all(repo.join("outputs/run1")).unwrap();
        std::fs::create_dir_all(&repo2).unwrap();

        run_git(&repo, &["init"]);
        std::fs::write(repo.join("outputs/run1/weights.bin"), b"tensor-bytes").unwrap();
        std::fs::write(repo.join("outputs/run1/summary.json"), r#"{"loss":0.01}"#).unwrap();
        run_git(&repo, &["add", "outputs"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let cfg = ProjectConfig::default_for_project(&repo);
        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Path traversal in seal is rejected with 400.
        let (code, _) = http_request(
            addr,
            "POST",
            "/api/artifacts/seal",
            Some(r#"{"name":"bad","dir":"../remote"}"#),
        )
        .await;
        assert_eq!(code, 400);

        // 2. Seal outputs/run1 and write Tier-1 manifest inside repo.
        let (code, seal_body) = http_request(
            addr,
            "POST",
            "/api/artifacts/seal",
            Some(r#"{"name":"study-r1","dir":"outputs/run1","manifest_out":"outputs/run1.manifest.json","command":"python eval.py","record_message":true}"#),
        )
        .await;
        assert_eq!(code, 201);
        let seal_json: Value = serde_json::from_str(&seal_body).unwrap();
        assert_eq!(seal_json["file_count"].as_u64(), None);
        assert_eq!(seal_json["files"].as_array().unwrap().len(), 2);
        assert!(repo.join("outputs/run1.manifest.json").is_file());

        // 3. List + Verify CAS + Verify Dir + Tamper detection.
        let (code, list_body) = http_get(addr, "/api/artifacts").await;
        assert_eq!(code, 200);
        let list_json: Value = serde_json::from_str(&list_body).unwrap();
        assert_eq!(list_json["artifacts"].as_array().unwrap().len(), 1);

        let (code, ver_body) =
            http_request(addr, "POST", "/api/artifacts/study-r1/verify", Some("{}")).await;
        assert_eq!(code, 200);
        assert!(serde_json::from_str::<Value>(&ver_body).unwrap()["ok"]
            .as_bool()
            .unwrap());

        std::fs::write(repo.join("outputs/run1/summary.json"), r#"{"loss":9.99}"#).unwrap();
        let (code, ver_dir_body) = http_request(
            addr,
            "POST",
            "/api/artifacts/study-r1/verify",
            Some(r#"{"dir":"outputs/run1","strict":true}"#),
        )
        .await;
        assert_eq!(code, 200);
        assert!(!serde_json::from_str::<Value>(&ver_dir_body).unwrap()["ok"]
            .as_bool()
            .unwrap());

        // 4. Zero-copy link inside repo + traversal rejection on link dest.
        let (code, _) = http_request(
            addr,
            "POST",
            "/api/artifacts/study-r1/link",
            Some(r#"{"dest":"../escape","mode":"symlink"}"#),
        )
        .await;
        assert_eq!(code, 400);

        let (code, link_body) = http_request(
            addr,
            "POST",
            "/api/artifacts/study-r1/link",
            Some(r#"{"dest":"linked/study-r1","mode":"symlink"}"#),
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(
            serde_json::from_str::<Value>(&link_body).unwrap()["file_count"],
            2
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("linked/study-r1/summary.json")).unwrap(),
            r#"{"loss":0.01}"#
        );

        // 5. Push to file:// remote and pull into a second fresh server CAS.
        let remote_uri = format!("file://{}", remote_dir.display());
        let (code, push_body) = http_request(
            addr,
            "POST",
            "/api/artifacts/study-r1/push",
            Some(&serde_json::json!({ "remote": remote_uri }).to_string()),
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(
            serde_json::from_str::<Value>(&push_body).unwrap()["transferred_objects"],
            2
        );

        let cfg2 = ProjectConfig::default_for_project(&repo2);
        let store2 = Store::open(data2.join("state.db")).unwrap();
        let blobs2 = BlobStore::open(data2.join("blobs")).unwrap();
        let wt2 = WorktreeManager::new(&repo2, data2.join("worktrees"));
        let state2 = AppState::new(repo2.clone(), cfg2, store2, blobs2, wt2);
        let app2 = api::router(state2);
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let server_task2 = tokio::spawn(async move {
            let _ = axum::serve(listener2, app2).await;
        });

        let (code, pull_body) = http_request(
            addr2,
            "POST",
            "/api/artifacts/pull",
            Some(&serde_json::json!({ "name_or_root": "study-r1", "remote": remote_uri, "record_message": true }).to_string()),
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(
            serde_json::from_str::<Value>(&pull_body).unwrap()["transferred_objects"],
            2
        );
        server_task2.abort();

        // 6. GC on server 1 keeps referenced objects.
        let (code, gc_body) = http_request(addr, "POST", "/api/artifacts/gc", None).await;
        assert_eq!(code, 200);
        assert_eq!(
            serde_json::from_str::<Value>(&gc_body).unwrap()["remaining_objects"],
            2
        );

        // 7. Backups: config update, manual backup, verify integrity, delete + traversal guard, and scheduler run.
        let (code, _) = http_request(
            addr,
            "PUT",
            "/api/backups/config",
            Some(
                &serde_json::json!({
                    "interval_hours": 12,
                    "keep_snapshots": 2,
                    "remote": remote_uri,
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 200);

        let (code, run_bkp_body) = http_request(addr, "POST", "/api/backups/run", Some("{}")).await;
        assert_eq!(code, 200);
        let run_bkp_json: Value = serde_json::from_str(&run_bkp_body).unwrap();
        assert!(run_bkp_json["remote_pushed"].as_bool().unwrap());
        let fname = run_bkp_json["snapshot"]["filename"]
            .as_str()
            .unwrap()
            .to_string();

        let (code, ver_bkp_body) = http_request(
            addr,
            "POST",
            "/api/backups/verify",
            Some(&serde_json::json!({ "filename": fname }).to_string()),
        )
        .await;
        assert_eq!(code, 200);
        let ver_bkp_json: Value = serde_json::from_str(&ver_bkp_body).unwrap();
        assert!(ver_bkp_json["ok"].as_bool().unwrap());
        assert_eq!(ver_bkp_json["integrity_check"], "ok");

        // Traversal guard on backup delete.
        let (code, _) = http_request(addr, "DELETE", "/api/backups/..%2Fstate.db", None).await;
        assert_eq!(code, 400);

        let (code, _) =
            http_request(addr, "DELETE", &format!("/api/backups/{fname}"), None).await;
        assert_eq!(code, 204);

        // Scheduler fires automatically with short override interval.
        let sched_handle = state
            .backups
            .spawn_scheduler(state.clone(), Some(Duration::from_millis(80)));
        tokio::time::sleep(Duration::from_millis(250)).await;
        sched_handle.abort();

        let (code, list_bkp_body) = http_get(addr, "/api/backups").await;
        assert_eq!(code, 200);
        let list_bkp_json: Value = serde_json::from_str(&list_bkp_body).unwrap();
        assert!(!list_bkp_json["snapshots"].as_array().unwrap().is_empty());

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn m4_optimizer_pipeline_external_plugin_and_metrics_dashboard_over_http() {
        let root = std::env::temp_dir().join(format!("args0-m4-opt-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();

        let acp_script = root.join("mock_opt_acp.py");
        std::fs::write(
            &acp_script,
            r#"import json, pathlib, sys
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif method == "session/new":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"sessionId":"opt-sess-1"}}) + "\n")
    elif method == "session/prompt":
        prompt_text = msg["params"]["prompt"][0]["text"]
        pathlib.Path("note.txt").write_text("edited by mock\n")
        reply = f"LEN={len(prompt_text)} SAW_PLUGIN={'[PLUGIN_TAG]' in prompt_text} SAW_UNCHANGED={'unchanged' in prompt_text}"
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"opt-sess-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":reply}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"stopReason":"end_turn","usage":{"inputTokens":2400,"outputTokens":180,"cachedReadTokens":1200}}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let plugin_script = root.join("opt_plugin.py");
        std::fs::write(
            &plugin_script,
            r#"import json, sys
req = json.loads(sys.stdin.readline())
method = req.get("method")
req_id = req.get("id")
if method == "optimizer/info":
    sys.stdout.write(json.dumps({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": {
            "name": "lab-custom-opt",
            "version": "1.0.0",
            "protocol_version": "1.0",
            "capabilities": ["dedup", "tag"]
        }
    }) + "\n")
else:
    pkt = req["params"]["packet"]
    pkt["user_prompt"] = pkt["user_prompt"].replace("DROP_ME_PADDING", "") + "\n[PLUGIN_TAG]"
    sys.stdout.write(json.dumps({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": {"packet": pkt, "notes": "stripped padding"}
    }) + "\n")
"#,
        )
        .unwrap();

        let crash_script = root.join("crash_plugin.py");
        std::fs::write(
            &crash_script,
            "import sys\nsys.stderr.write('intentional boom\\n')\nsys.exit(2)\n",
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.acp.agy = AcpCommandSpec {
            program: "python3".into(),
            args: vec![acp_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.roles[0].auto_approve_permissions = Some(true);

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Probe ad-hoc external plugin via REST
        let (code, probe_body) = http_request(
            addr,
            "POST",
            "/api/optimizer/probe",
            Some(
                &serde_json::json!({
                    "cmd": ["python3", plugin_script.to_string_lossy()],
                    "timeout_ms": 3000
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 200);
        let probe_json: Value = serde_json::from_str(&probe_body).unwrap();
        assert!(probe_json["ok"].as_bool().unwrap());
        assert_eq!(probe_json["info"]["name"], "lab-custom-opt");

        // 2. Save optimizer config with external plugin + daily budget
        let (code, cfg_body) = http_request(
            addr,
            "PUT",
            "/api/optimizer/config",
            Some(
                &serde_json::json!({
                    "max_thread_turns": 6,
                    "thread_step": 3,
                    "max_tool_output_chars": 400,
                    "max_packet_chars": 0,
                    "enable_ref_dedup": true,
                    "enable_session_ref_dedup": true,
                    "enable_diff_compaction": true,
                    "enable_tool_compaction": true,
                    "diff_context_lines": 2,
                    "external_plugin_cmd": ["python3", plugin_script.to_string_lossy()],
                    "external_plugin_timeout_ms": 3000,
                    "external_plugin_fail_open": true,
                    "daily_token_budget": 9000
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 200);
        let cfg_json: Value = serde_json::from_str(&cfg_body).unwrap();
        assert!(cfg_json["plugin_configured"].as_bool().unwrap());

        // 3. Dry-run test lab via POST /api/optimizer/test
        let noisy_ansi = format!("\x1b[32mOK\x1b[0m\n{}\nDROP_ME_PADDING", "z".repeat(600));
        let (code, test_body) = http_request(
            addr,
            "POST",
            "/api/optimizer/test",
            Some(
                &serde_json::json!({
                    "system_prompt": "Be exact.",
                    "user_prompt": format!("## Referenced Items\n### #1 [Result]\n```text\n{noisy_ansi}\n```\n\n## Instruction\nCheck #1"),
                    "history_turns": [
                        {"role":"user","content":"t1"},
                        {"role":"assistant","content":"r1"},
                        {"role":"user","content":"t2"},
                        {"role":"assistant","content":"r2"},
                        {"role":"user","content":"t3"},
                        {"role":"assistant","content":"r3"},
                        {"role":"user","content":"t4"}
                    ]
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 200);
        let test_json: Value = serde_json::from_str(&test_body).unwrap();
        assert!(test_json["report"]["external_plugin_used"].as_bool().unwrap());
        assert_eq!(test_json["report"]["history_turns_before"], 7);
        assert_eq!(test_json["report"]["history_turns_after"], 4);
        assert!(test_json["rendered_prompt_after"]
            .as_str()
            .unwrap()
            .contains("[PLUGIN_TAG]"));

        // 4. Dispatch 2 turns against live Continue session:
        //    First create a verbose note #1 so turn 2 can reference #1 and turn 3 re-references #1 (dedup!).
        let big_note = state
            .store
            .insert_message(
                "main",
                MessageKind::Note,
                None,
                &format!("DROP_ME_PADDING\n```text\n{}\n```", "a".repeat(700)),
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();

        let role = state.config_snapshot().roles[0].clone();
        let inv1 = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Proposer"),
                &format!("@Proposer analyze #{}", big_note.id),
                &[big_note.id],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let m1 = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv1.id,
            role.clone(),
            format!("@Proposer analyze #{} #{}", big_note.id, big_note.id),
            vec![big_note.id],
            None,
            None,
        )
        .await
        .unwrap();
        assert!(m1.content.contains("SAW_PLUGIN=True"));

        let inv2 = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Proposer"),
                &format!("@Proposer follow up on #{}", big_note.id),
                &[big_note.id],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let m2 = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv2.id,
            role.clone(),
            format!("@Proposer follow up on #{}", big_note.id),
            vec![big_note.id],
            None,
            None,
        )
        .await
        .unwrap();
        assert!(m2.content.contains("SAW_UNCHANGED=True"));
        assert_eq!(
            m2.meta.get("cache_prefix_reused").and_then(Value::as_bool),
            Some(true)
        );

        // 5. Switch to crashing plugin with fail_open=true; dispatch still succeeds and records fallback!
        let (code, _) = http_request(
            addr,
            "PUT",
            "/api/optimizer/config",
            Some(
                &serde_json::json!({
                    "max_thread_turns": 6,
                    "thread_step": 3,
                    "max_tool_output_chars": 400,
                    "external_plugin_cmd": ["python3", crash_script.to_string_lossy()],
                    "external_plugin_timeout_ms": 2000,
                    "external_plugin_fail_open": true,
                    "daily_token_budget": 9000
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 200);

        let inv3 = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Proposer"),
                "@Proposer final check",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let m3 = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv3.id,
            role,
            "@Proposer final check".into(),
            vec![],
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            m3.meta
                .get("external_plugin_fallback")
                .and_then(Value::as_bool),
            Some(true)
        );

        // 6. Query /api/optimizer/metrics and verify aggregates
        let (code, metrics_body) = http_get(addr, "/api/optimizer/metrics?days=14").await;
        assert_eq!(code, 200);
        let dash: Value = serde_json::from_str(&metrics_body).unwrap();
        assert_eq!(dash["totals"]["runs"], 3);
        assert_eq!(dash["totals"]["input_tokens"], 7200);
        assert_eq!(dash["totals"]["output_tokens"], 540);
        assert_eq!(dash["totals"]["cached_tokens"], 3600);
        assert_eq!(dash["totals"]["external_plugin_runs"], 2);
        assert_eq!(dash["totals"]["external_plugin_fallbacks"], 1);
        assert!(dash["totals"]["saved_tokens_estimate"].as_u64().unwrap() > 0);
        assert_eq!(dash["totals"]["budget_status"], "warning");
        assert!(!dash["by_role"].as_array().unwrap().is_empty());
        assert!(!dash["by_day"].as_array().unwrap().is_empty());
        assert!(!dash["by_stage"].as_array().unwrap().is_empty());
        assert_eq!(dash["recent_runs"].as_array().unwrap().len(), 3);

        server_task.abort();
        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn m4_remote_runner_node_tcp_dispatch_permissions_diff_and_kernel() {
        let root = std::env::temp_dir().join(format!("args0-m4-runner-{}", Uuid::new_v4()));
        let hub_repo = root.join("hub-repo");
        let hub_data = root.join("hub-data");
        let rem_repo = root.join("remote-repo");
        let rem_data = root.join("remote-data");
        std::fs::create_dir_all(&hub_repo).unwrap();
        std::fs::create_dir_all(&rem_repo).unwrap();

        // Initialize git repos for hub and remote runner
        for r in [&hub_repo, &rem_repo] {
            StdCommand::new("git").arg("-C").arg(r).args(["init"]).output().unwrap();
            StdCommand::new("git")
                .arg("-C")
                .arg(r)
                .args(["config", "user.email", "test@args0.dev"])
                .output()
                .unwrap();
            StdCommand::new("git")
                .arg("-C")
                .arg(r)
                .args(["config", "user.name", "args0-test"])
                .output()
                .unwrap();
        }
        std::fs::write(hub_repo.join("README.md"), "# hub\n").unwrap();
        StdCommand::new("git").arg("-C").arg(&hub_repo).args(["add", "."]).output().unwrap();
        StdCommand::new("git").arg("-C").arg(&hub_repo).args(["commit", "-m", "init"]).output().unwrap();

        std::fs::write(rem_repo.join("helper.py"), "SCALE = 7\n").unwrap();
        StdCommand::new("git").arg("-C").arg(&rem_repo).args(["add", "."]).output().unwrap();
        StdCommand::new("git").arg("-C").arg(&rem_repo).args(["commit", "-m", "init"]).output().unwrap();

        // Mock ACP script living on the remote runner
        let rem_acp = root.join("remote_mock_acp.py");
        std::fs::write(
            &rem_acp,
            r#"import json, pathlib, sys
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif method == "session/new":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"sessionId":"rem-sess-1"}}) + "\n")
    elif method == "session/prompt":
        sys.stdout.write(json.dumps({
            "jsonrpc":"2.0",
            "id":900,
            "method":"session/request_permission",
            "params":{
                "toolCall":{"toolCallId":"rt1","title":"Write remote result"},
                "options":[{"optionId":"allow_once","name":"Allow once","kind":"allow_once"}]
            }
        }) + "\n")
        sys.stdout.flush()
        perm_resp = json.loads(sys.stdin.readline())
        assert perm_resp["result"]["outcome"]["optionId"] == "allow_once"
        pathlib.Path("remote_out.txt").write_text("computed on remote GPU box\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"rem-sess-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Remote edit done."}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"stopReason":"end_turn","usage":{"inputTokens":500,"outputTokens":100,"cachedReadTokens":0}}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let mut rem_cfg = ProjectConfig::default_for_project(&rem_repo);
        rem_cfg.acp.codex = AcpCommandSpec {
            program: "python3".into(),
            args: vec![rem_acp.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        let daemon_state = Arc::new(RunnerDaemonState::new(
            "gpu-sim-host".into(),
            rem_repo.clone(),
            rem_data.clone(),
            rem_cfg,
            Some("secret-m4-token".into()),
        ));
        let rem_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rem_addr = rem_listener.local_addr().unwrap();
        let daemon_task = tokio::spawn(async move {
            let _ = serve_runner_tcp(daemon_state, rem_listener).await;
        });

        let mut hub_cfg = ProjectConfig::default_for_project(&hub_repo);
        hub_cfg.roles[1].auto_approve_permissions = Some(false); // Runner role asks permission!
        let store = Store::open(hub_data.join("state.db")).unwrap();
        let blobs = BlobStore::open(hub_data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&hub_repo, hub_data.join("worktrees"));
        let hub_state = AppState::new(hub_repo.clone(), hub_cfg, store, blobs, worktrees);

        let app = api::router(hub_state.clone());
        let hub_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub_addr = hub_listener.local_addr().unwrap();
        let hub_task = tokio::spawn(async move {
            let _ = axum::serve(hub_listener, app).await;
        });

        // 1. Add runner with WRONG token -> probe fails unauthorized; auth_token is redacted in GET /api/runners
        let (code, create_body) = http_request(
            hub_addr,
            "POST",
            "/api/runners",
            Some(
                &serde_json::json!({
                    "id": "gpu-sim",
                    "name": "GPU Simulator",
                    "transport": {"kind":"tcp","address": rem_addr.to_string()},
                    "auth_token": "wrong-token",
                    "tags": ["gpu"]
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 201);
        assert!(!create_body.contains("wrong-token"));

        let (code, list_body) = http_get(hub_addr, "/api/runners").await;
        assert_eq!(code, 200);
        let runners_list: Vec<Value> = serde_json::from_str(&list_body).unwrap();
        assert_eq!(runners_list.len(), 2); // local + gpu-sim
        assert_eq!(runners_list[1]["has_auth_token"], true);

        let (code, bad_probe) = http_request(
            hub_addr,
            "POST",
            "/api/runners/probe",
            Some(r#"{"id":"gpu-sim"}"#),
        )
        .await;
        assert_eq!(code, 200);
        let bad_probe_json: Vec<Value> = serde_json::from_str(&bad_probe).unwrap();
        assert_eq!(bad_probe_json[0]["online"], false);
        assert!(bad_probe_json[0]["error"]
            .as_str()
            .unwrap()
            .contains("unauthorized"));

        // 2. Update runner with RIGHT token -> probe succeeds
        let (code, _) = http_request(
            hub_addr,
            "PUT",
            "/api/runners/gpu-sim",
            Some(
                &serde_json::json!({
                    "name": "GPU Simulator",
                    "transport": {"kind":"tcp","address": rem_addr.to_string()},
                    "auth_token": "secret-m4-token",
                    "tags": ["gpu", "cuda"]
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 200);

        let (code, ok_probe) = http_request(
            hub_addr,
            "POST",
            "/api/runners/probe",
            Some(r#"{"id":"gpu-sim"}"#),
        )
        .await;
        assert_eq!(code, 200);
        let ok_probe_json: Vec<Value> = serde_json::from_str(&ok_probe).unwrap();
        assert_eq!(ok_probe_json[0]["online"], true);
        assert_eq!(ok_probe_json[0]["acp"]["codex"], true);

        // 3. Dispatch @Runner to gpu-sim, approve permission via Hub WS/pending_permissions, capture diff
        let mut rx = hub_state.tx.subscribe();
        let runner_role = hub_state
            .config_snapshot()
            .roles
            .into_iter()
            .find(|r| r.name == "Runner")
            .unwrap();
        let inv = hub_state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Runner"),
                "@Runner compute on GPU",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();

        let st_disp = hub_state.clone();
        let disp_handle = tokio::spawn(async move {
            dispatch::run_role_dispatch(
                st_disp,
                "main".into(),
                inv.id,
                runner_role,
                "@Runner compute on GPU".into(),
                vec![],
                None,
                Some("gpu-sim".into()),
            )
            .await
        });

        let mut perm_approved = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            let Ok(Ok(raw)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await else {
                break;
            };
            let val: Value = serde_json::from_str(&raw).unwrap();
            if val["type"] == "permission_request" {
                let req_id = val["permission"]["request_id"].as_str().unwrap().to_string();
                let entry = hub_state
                    .pending_permissions
                    .lock()
                    .unwrap()
                    .remove(&req_id)
                    .unwrap();
                let _ = entry.tx.send(PermissionDecision::Selected {
                    option_id: "allow_once".into(),
                });
                perm_approved = true;
            } else if val["type"] == "run_finished" {
                break;
            }
        }
        assert!(perm_approved);

        let res_msg = disp_handle.await.unwrap().unwrap();
        assert_eq!(res_msg.content, "Remote edit done.");
        assert_eq!(
            res_msg.meta.get("runner_node").and_then(Value::as_str),
            Some("gpu-sim")
        );
        let diff_blob = res_msg.diff_blob.expect("remote diff should be captured");
        let diff_bytes = hub_state.blobs.get(&diff_blob).unwrap();
        assert!(String::from_utf8_lossy(&diff_bytes).contains("computed on remote GPU box"));

        // Verify remote worktree listing & status from Hub
        let (code, rwt_body) = http_get(hub_addr, "/api/runners/gpu-sim/worktrees").await;
        assert_eq!(code, 200);
        let rwt_json: Vec<Value> = serde_json::from_str(&rwt_body).unwrap();
        assert_eq!(rwt_json.len(), 1);
        let wt_slug = rwt_json[0]["slug"].as_str().unwrap().to_string();
        let (code, rwt_stat_body) = http_get(
            hub_addr,
            &format!("/api/runners/gpu-sim/worktrees/{wt_slug}/status"),
        )
        .await;
        assert_eq!(code, 200);
        assert!(rwt_stat_body.contains("remote_out.txt"));

        // 4. Exercise Remote Python COW Kernel over Hub HTTP API
        let (code, kstart) = http_request(
            hub_addr,
            "POST",
            "/api/kernel/start",
            Some(r#"{"node":"gpu-sim"}"#),
        )
        .await;
        assert_eq!(code, 200);
        let kstart_json: Value = serde_json::from_str(&kstart).unwrap();
        assert_eq!(kstart_json["status"], "running");
        assert_eq!(kstart_json["runner_node"], "gpu-sim");

        let (code, kexec) = http_request(
            hub_addr,
            "POST",
            "/api/kernel/exec",
            Some(r#"{"node":"gpu-sim","code":"import helper\nval = helper.SCALE * 3\nval","record_message":true}"#),
        )
        .await;
        assert_eq!(code, 200);
        let kexec_json: Value = serde_json::from_str(&kexec).unwrap();
        assert_eq!(kexec_json["result"]["value"], "21");
        let cell_msg_id = kexec_json["cell"]["message_id"].as_i64().unwrap();
        let stored_cell_msg = hub_state.store.get_message(cell_msg_id).unwrap().unwrap();
        assert_eq!(
            stored_cell_msg.meta.get("runner_node").and_then(Value::as_str),
            Some("gpu-sim")
        );

        let (code, kfork) = http_request(
            hub_addr,
            "POST",
            "/api/kernel/forks",
            Some(r#"{"node":"gpu-sim","label":"remote-check"}"#),
        )
        .await;
        assert_eq!(code, 201);
        let fid = serde_json::from_str::<Value>(&kfork).unwrap()["fork_id"]
            .as_str()
            .unwrap()
            .to_string();

        let (code, _) = http_request(
            hub_addr,
            "POST",
            "/api/kernel/exec",
            Some(
                &serde_json::json!({
                    "node": "gpu-sim",
                    "fork_id": fid,
                    "code": "promoted_val = val + 100"
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 200);

        let (code, kprom) = http_request(
            hub_addr,
            "POST",
            &format!("/api/kernel/forks/{fid}/promote"),
            Some(r#"{"node":"gpu-sim","names":["promoted_val"],"record_message":true}"#),
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(
            serde_json::from_str::<Value>(&kprom).unwrap()["promoted"],
            serde_json::json!(["promoted_val"])
        );

        let (code, kinsp) = http_get(
            hub_addr,
            "/api/kernel/inspect?node=gpu-sim&name=promoted_val",
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(
            serde_json::from_str::<Value>(&kinsp).unwrap()["repr"],
            "121"
        );

        let (code, _) = http_request(
            hub_addr,
            "POST",
            "/api/kernel/stop",
            Some(r#"{"node":"gpu-sim"}"#),
        )
        .await;
        assert_eq!(code, 200);

        daemon_task.abort();
        hub_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn m5_role_gated_mcp_tools_kernel_ledger_artifacts_and_ask_user() {
        let root = std::env::temp_dir().join(format!("args0-m5-mcp-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(repo.join("seed_dir")).unwrap();
        std::fs::write(repo.join("README.md"), "# args0 m5 test\n").unwrap();
        std::fs::write(repo.join("seed_dir/weights.bin"), b"seed-artifact-bytes-123").unwrap();

        for args in [
            vec!["init"],
            vec!["config", "user.email", "test@args0.dev"],
            vec!["config", "user.name", "args0-test"],
            vec!["add", "."],
            vec!["commit", "-m", "init"],
        ] {
            StdCommand::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .output()
                .unwrap();
        }

        let proposer_acp = root.join("proposer_mcp_acp.py");
        std::fs::write(
            &proposer_acp,
            r#"import json, os, sys, urllib.request

def mcp_post(endpoint, token, payload):
    data = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        endpoint,
        data=data,
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {token}",
        },
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=15) as resp:
        raw = resp.read().decode("utf-8")
        if not raw.strip():
            return resp.status, None
        return resp.status, json.loads(raw)

def call_tool(endpoint, token, rpc_id, name, arguments):
    status, body = mcp_post(
        endpoint,
        token,
        {
            "jsonrpc": "2.0",
            "id": rpc_id,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        },
    )
    assert status == 200, f"unexpected status {status}"
    res = body["result"]
    txt = res["content"][0]["text"]
    if res.get("isError"):
        return True, txt
    return False, json.loads(txt)

mcp_endpoint = None
mcp_token = None
sess_new_calls = 0
prompt_turn = 0
state_file = os.path.join(os.path.dirname(__file__), "proposer_state.json")

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif method == "session/new":
        sess_new_calls += 1
        servers = msg.get("params", {}).get("mcpServers", [])
        assert len(servers) == 1, f"expected 1 mcpServer, got {servers}"
        srv = servers[0]
        assert srv["name"] == "args0"
        assert "type" not in srv, f"stdio mcpServer must not have type field: {srv}"
        args = srv["args"]
        assert "mcp-bridge" in args and "--endpoint" in args, f"unexpected args: {args}"
        mcp_endpoint = args[args.index("--endpoint") + 1]
        env_map = {e["name"]: e["value"] for e in srv.get("env", [])}
        mcp_token = env_map["ARGS0_MCP_TOKEN"]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"sessionId":"m5-proposer-sess"}}) + "\n")
    elif method == "session/prompt":
        prompt_turn += 1
        if prompt_turn == 1:
            # 1. MCP initialize + notification + tools/list
            _, init_res = mcp_post(mcp_endpoint, mcp_token, {"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})
            assert init_res["result"]["serverInfo"]["name"] == "args0-mcp"
            st_notif, body_notif = mcp_post(mcp_endpoint, mcp_token, {"jsonrpc":"2.0","method":"notifications/initialized"})
            assert st_notif == 204 and body_notif is None
            _, list_res = mcp_post(mcp_endpoint, mcp_token, {"jsonrpc":"2.0","id":2,"method":"tools/list"})
            tool_names = {t["name"] for t in list_res["result"]["tools"]}
            for expected in [
                "kernel_start", "kernel_exec", "kernel_fork", "kernel_promote",
                "kernel_inspect", "kernel_close_fork", "ledger_search", "ledger_get",
                "ledger_record", "artifact_list", "artifact_verify", "artifact_link",
                "ask_user", "delegate_to_role",
            ]:
                assert expected in tool_names, f"missing tool {expected} in {tool_names}"

            # 2. Kernel tools end-to-end
            is_err, kst = call_tool(mcp_endpoint, mcp_token, 10, "kernel_start", {"worktree": "current"})
            assert not is_err, kst
            is_err, _ = call_tool(mcp_endpoint, mcp_token, 11, "kernel_exec", {"code": "x = 40 + 2"})
            assert not is_err
            is_err, fork_res = call_tool(mcp_endpoint, mcp_token, 12, "kernel_fork", {"label": "m5-fork"})
            assert not is_err
            fid = fork_res["fork_id"]
            is_err, _ = call_tool(mcp_endpoint, mcp_token, 13, "kernel_exec", {"code": "y = x * 2", "fork_id": fid})
            assert not is_err
            is_err, prom_res = call_tool(mcp_endpoint, mcp_token, 14, "kernel_promote", {"fork_id": fid, "names": ["y"]})
            assert not is_err and "y" in prom_res["promoted"]
            is_err, insp_res = call_tool(mcp_endpoint, mcp_token, 15, "kernel_inspect", {"name": "y"})
            assert not is_err and insp_res["repr"] == "84"
            is_err, _ = call_tool(mcp_endpoint, mcp_token, 16, "kernel_close_fork", {"fork_id": fid})
            assert not is_err

            # 3. Ledger tools
            is_err, rec_res = call_tool(mcp_endpoint, mcp_token, 20, "ledger_record", {
                "kind": "record",
                "title": "Kernel Check Y84",
                "content": "Promoted binding y equals 84 from fork.",
                "tags": ["m5-kernel"]
            })
            assert not is_err
            rec_id = rec_res["id"]
            is_err, srch_res = call_tool(mcp_endpoint, mcp_token, 21, "ledger_search", {"query": "Promoted binding"})
            assert not is_err and any(h["id"] == rec_id for h in srch_res["hits"])
            is_err, get_res = call_tool(mcp_endpoint, mcp_token, 22, "ledger_get", {"id": rec_id})
            assert not is_err and get_res["id"] == rec_id

            # 4. Artifact CAS tools + path traversal rejection
            is_err, alist = call_tool(mcp_endpoint, mcp_token, 30, "artifact_list", {})
            assert not is_err and len(alist["artifacts"]) >= 1
            art_name = alist["artifacts"][0]["name"]
            is_err, aver = call_tool(mcp_endpoint, mcp_token, 31, "artifact_verify", {"name_or_root": art_name})
            assert not is_err and aver["ok"] is True
            is_err, alink = call_tool(mcp_endpoint, mcp_token, 32, "artifact_link", {"name_or_root": art_name, "dest": "linked_art"})
            assert not is_err, alink
            is_err, bad_link = call_tool(mcp_endpoint, mcp_token, 33, "artifact_link", {"name_or_root": art_name, "dest": "../escape_outside"})
            assert is_err, f"path traversal must fail, got {bad_link}"

            # 5. Mid-turn MCP ask_user (blocking until resolved)
            is_err, q1 = call_tool(mcp_endpoint, mcp_token, 40, "ask_user", {
                "question": "Select optimization mode?",
                "options": [
                    {"id": "opt_fast", "label": "Fast"},
                    {"id": "opt_safe", "label": "Safe", "recommended": True}
                ]
            })
            assert not is_err and "Safe" in q1["summary"]

            # 6. ACP session/ask_user callback mid-turn
            sys.stdout.write(json.dumps({
                "jsonrpc": "2.0",
                "id": 901,
                "method": "session/ask_user",
                "params": {
                    "question": "Confirm ACP precision?",
                    "options": [{"id": "fp16", "label": "FP16"}, {"id": "fp32", "label": "FP32"}]
                }
            }) + "\n")
            sys.stdout.flush()
            q2_reply = json.loads(sys.stdin.readline())
            assert q2_reply["id"] == 901

            out_text = (
                f"Inspected y={insp_res['repr']} rec=#{rec_id} q1={q1['summary']}.\n\n"
                "```args0-question\n"
                "{\n"
                '  "id": "turn_end_q1",\n'
                '  "question": "Follow up with which step?",\n'
                '  "options": [\n'
                '    {"id": "opt_a", "label": "Option A"},\n'
                '    {"id": "opt_b", "label": "Option B", "recommended": true}\n'
                "  ]\n"
                "}\n"
                "```\n"
            )
            sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"m5-proposer-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":out_text}}}}) + "\n")
            sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"stopReason":"end_turn","usage":{"inputTokens":200,"outputTokens":80,"cachedReadTokens":0}}}) + "\n")
        else:
            prompt_txt = json.dumps(msg.get("params", {}).get("prompt", []))
            assert "Option B" in prompt_txt, f"expected follow-up answer in prompt: {prompt_txt}"
            with open(state_file, "w") as f:
                json.dump({"sess_new_calls": sess_new_calls, "prompt_turn": prompt_turn}, f)
            sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"m5-proposer-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Follow-up confirmed on live session."}}}}) + "\n")
            sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"stopReason":"end_turn","usage":{"inputTokens":120,"outputTokens":30,"cachedReadTokens":50}}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let referee_acp = root.join("referee_mcp_acp.py");
        std::fs::write(
            &referee_acp,
            r#"import json, sys, urllib.request

def mcp_post(endpoint, token, payload):
    data = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        endpoint,
        data=data,
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {token}",
        },
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=15) as resp:
        return resp.status, json.loads(resp.read().decode("utf-8"))

mcp_endpoint = None
mcp_token = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif method == "session/new":
        srv = msg["params"]["mcpServers"][0]
        args = srv["args"]
        mcp_endpoint = args[args.index("--endpoint") + 1]
        mcp_token = {e["name"]: e["value"] for e in srv["env"]}["ARGS0_MCP_TOKEN"]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"sessionId":"m5-referee-sess"}}) + "\n")
    elif method == "session/prompt":
        _, list_res = mcp_post(mcp_endpoint, mcp_token, {"jsonrpc":"2.0","id":1,"method":"tools/list"})
        tools = {t["name"] for t in list_res["result"]["tools"]}
        assert "ledger_search" in tools and "artifact_verify" in tools and "ask_user" in tools
        for forbidden in ["kernel_exec", "kernel_start", "ledger_record", "delegate_to_role"]:
            assert forbidden not in tools, f"{forbidden} must NOT be exposed to restricted Referee: {tools}"
            _, call_res = mcp_post(mcp_endpoint, mcp_token, {
                "jsonrpc":"2.0",
                "id":2,
                "method":"tools/call",
                "params":{"name": forbidden, "arguments": {}}
            })
            assert call_res["result"]["isError"] is True, f"direct call to {forbidden} must fail"
        verdict = "Cold tool audit clean.\n```args0-verdict\n{\"verdict\":\"confirmed\",\"confidence\":0.95,\"summary\":\"Role gating verified\"}\n```\n"
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"m5-referee-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":verdict}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"stopReason":"end_turn","usage":{"inputTokens":90,"outputTokens":40,"cachedReadTokens":0}}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.mcp.enabled = true;
        cfg.kernel.enabled = true;
        cfg.roles[0].provider = args0_core::models::AcpProvider::Agy;
        cfg.roles[0].default_mode = args0_core::models::SessionMode::Continue;
        cfg.roles[0].kernel_access = true;
        cfg.roles[0].can_search_records = true;
        cfg.roles[0].can_record = true;
        cfg.roles[0].can_delegate = true;

        cfg.roles[2].provider = args0_core::models::AcpProvider::ClaudeCode;
        cfg.roles[2].role_class = args0_core::models::RoleClass::Reviewer;
        cfg.roles[2].default_mode = args0_core::models::SessionMode::Fresh;
        cfg.roles[2].kernel_access = false;
        cfg.roles[2].can_record = false;
        cfg.roles[2].can_search_records = true;
        cfg.roles[2].can_delegate = false;

        cfg.acp.agy = AcpCommandSpec {
            program: "python3".into(),
            args: vec![proposer_acp.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.acp.claude_code = AcpCommandSpec {
            program: "python3".into(),
            args: vec![referee_acp.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Seed an artifact in CAS via REST
        let (code, _) = http_request(
            addr,
            "POST",
            "/api/artifacts/seal",
            Some(r#"{"name":"seed-art","dir":"seed_dir","record_message":false}"#),
        )
        .await;
        assert_eq!(code, 201);

        let mut rx = state.tx.subscribe();
        let q_responder = tokio::spawn(async move {
            let mut answered = 0usize;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            while tokio::time::Instant::now() < deadline {
                let Ok(Ok(raw)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await
                else {
                    break;
                };
                let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
                if val["type"] == "question_request" {
                    let req_id = val["question"]["request_id"].as_str().unwrap();
                    let source = val["question"]["source"].as_str().unwrap();
                    let body = if source == "mcp_ask_user" {
                        r#"{"selected_ids":["opt_safe"],"selected_labels":["Safe"]}"#
                    } else {
                        r#"{"selected_ids":["fp32"],"selected_labels":["FP32"]}"#
                    };
                    let (c, _) = http_request(
                        addr,
                        "POST",
                        &format!("/api/questions/{req_id}/respond"),
                        Some(body),
                    )
                    .await;
                    assert_eq!(c, 200);
                    answered += 1;
                    if answered >= 2 {
                        break;
                    }
                }
            }
            answered
        });

        // Run @Proposer turn 1
        let inv1 = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Proposer"),
                "@Proposer inspect kernel, ledger, artifacts and ask user",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let role_proposer = state.config_snapshot().roles[0].clone();
        let msg1 = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv1.id,
            role_proposer,
            "@Proposer inspect kernel, ledger, artifacts and ask user".into(),
            vec![],
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(q_responder.await.unwrap(), 2);
        assert!(msg1.content.contains("Inspected y=84"));
        let qa_list = msg1.meta["qa_interactions"].as_array().unwrap();
        assert_eq!(qa_list.len(), 2);
        let q_blocks = msg1.meta["questions"].as_array().unwrap();
        assert_eq!(q_blocks.len(), 1);
        // The unanswered turn-end block is reported as waiting on the thread, despite the
        // turn's answered mid-turn questions.
        let waiting = state.snapshot_turn_end_questions();
        let entry = waiting
            .iter()
            .find(|q| q.message_id == msg1.id)
            .expect("turn-end question waiting");
        assert_eq!(entry.conversation_id, "main");
        assert_eq!(entry.question_ids, vec!["turn_end_q1".to_string()]);
        let sync = api::build_sync_pending_event(&state, false);
        assert!(sync["pending_turn_end_questions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|q| q["message_id"] == msg1.id));

        // Answer turn-end question -> triggers follow-up Continue turn on same live ACP session!
        let mut rx2 = state.tx.subscribe();
        let (code, ans_body) = http_request(
            addr,
            "POST",
            &format!("/api/messages/{}/answer-question", msg1.id),
            Some(r#"{"question_id":"turn_end_q1","selected_ids":["opt_b"],"selected_labels":["Option B"],"dispatch_reply":true}"#),
        )
        .await;
        assert_eq!(code, 200, "answer-question body: {ans_body}");
        assert!(
            !state.snapshot_turn_end_questions().iter().any(|q| q.message_id == msg1.id),
            "answered turn-end question still waiting"
        );

        let mut saw_followup = false;
        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline2 {
            let Ok(Ok(raw)) = tokio::time::timeout(Duration::from_secs(2), rx2.recv()).await else {
                break;
            };
            let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
            if val["type"] == "message"
                && val["message"]["kind"] == "result"
                && val["message"]["content"]
                    .as_str()
                    .unwrap_or("")
                    .contains("Follow-up confirmed on live session")
            {
                saw_followup = true;
                break;
            }
        }
        assert!(saw_followup, "follow-up Continue turn did not finish");
        let sess_state: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("proposer_state.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(sess_state["sess_new_calls"], 1);
        assert_eq!(sess_state["prompt_turn"], 2);

        // Dispatch restricted @Referee and verify unauthorized MCP tools are neither listed nor callable
        let inv_ref = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Referee"),
                "@Referee verify tool gating",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let role_referee = state.config_snapshot().roles[2].clone();
        let msg_ref = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv_ref.id,
            role_referee,
            "@Referee verify tool gating".into(),
            vec![],
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            msg_ref.verdict.as_ref().map(|v| v.verdict.clone()),
            Some(args0_core::models::VerdictKind::Confirmed)
        );

        let _ = state.kernel.stop(&state).await;
        srv_task.abort();
        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn project_mcp_settings_persist_and_report_effective_policies() {
        let root = std::env::temp_dir().join(format!("args0-project-mcp-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        let inherited_role = cfg.roles[0].name.clone();
        let override_role = cfg.roles[1].name.clone();
        cfg.roles[1].tool_isolation = Some(args0_core::models::ToolIsolationConfig {
            mode: args0_core::models::ToolIsolationMode::Strict,
            allow_mcp_servers: vec!["role-server".into()],
            ..Default::default()
        });

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        let app = api::router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (code, body) = http_request(
            addr,
            "PUT",
            "/api/project/mcp",
            Some(r#"{"allow_mcp_servers":[" zeta ","alpha","alpha",""]}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");

        let (code, body) = http_request(addr, "GET", "/api/project/mcp", None).await;
        assert_eq!(code, 200, "{body}");
        let settings: Value = serde_json::from_str(&body).unwrap();
        let project_servers = serde_json::json!(["alpha", "zeta"]);
        assert_eq!(settings["policy"]["allow_mcp_servers"], project_servers);
        assert!(settings["providers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["servers"].is_array() && p["discoverable"].is_boolean()));
        let agents = settings["agents"].as_array().unwrap();
        let inherited = agents
            .iter()
            .find(|agent| agent["role"] == inherited_role)
            .unwrap();
        assert_eq!(inherited["role_override"], false);
        assert_eq!(inherited["policy"]["allow_mcp_servers"], project_servers);
        let overridden = agents
            .iter()
            .find(|agent| agent["role"] == override_role)
            .unwrap();
        assert_eq!(overridden["role_override"], true);
        assert_eq!(overridden["policy"]["mode"], "strict");
        assert_eq!(
            overridden["policy"]["allow_mcp_servers"],
            serde_json::json!(["role-server"])
        );

        let saved = ProjectConfig::load_or_default(&repo).unwrap();
        assert_eq!(
            saved.acp.tool_isolation.allow_mcp_servers,
            ["alpha", "zeta"]
        );
        server.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn m5_role_delegation_approval_auto_guardrails_cold_reviewer_and_provenance() {
        let root = std::env::temp_dir().join(format!("args0-m5-del-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("README.md"), "# args0 m5 delegation\n").unwrap();
        for args in [
            vec!["init"],
            vec!["config", "user.email", "test@args0.dev"],
            vec!["config", "user.name", "args0-test"],
            vec!["add", "."],
            vec!["commit", "-m", "init"],
        ] {
            StdCommand::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .output()
                .unwrap();
        }

        let proposer_acp = root.join("del_proposer.py");
        std::fs::write(
            &proposer_acp,
            r##"import json, re, sys, urllib.request

def call_mcp(endpoint, token, rpc_id, method, params=None):
    payload = {"jsonrpc": "2.0", "id": rpc_id, "method": method}
    if params is not None:
        payload["params"] = params
    req = urllib.request.Request(
        endpoint,
        data=json.dumps(payload).encode("utf-8"),
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {token}"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=20) as resp:
        return json.loads(resp.read().decode("utf-8"))

mcp_endpoint = None
mcp_token = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif method == "session/new":
        srv = msg["params"]["mcpServers"][0]
        args = srv["args"]
        mcp_endpoint = args[args.index("--endpoint") + 1]
        mcp_token = {e["name"]: e["value"] for e in srv["env"]}["ARGS0_MCP_TOKEN"]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"sessionId":"del-prop-sess"}}) + "\n")
    elif method == "session/prompt":
        prompt_str = json.dumps(msg["params"]["prompt"])
        if "PHASE_APPROVAL" in prompt_str:
            res = call_mcp(mcp_endpoint, mcp_token, 1, "tools/call", {
                "name": "delegate_to_role",
                "arguments": {
                    "target_role": "Runner",
                    "instruction": "Original Runner task",
                    "await_result": True,
                    "reason": "Need Runner execution"
                }
            })["result"]
            assert not res.get("isError"), res
            child = json.loads(res["content"][0]["text"])
            assert "Patched Runner task" in child["content"], child
            out = (
                f"Proposer got child result: {child['content']}\n\n"
                "```args0-delegate\n"
                '{"target_role":"Runner","instruction":"Turn-end proposal to reject","reason":"Optional"}\n'
                "```\n"
            )
        elif "PHASE_AUTO_CHAIN" in prompt_str:
            cited_id = int(re.search(r"CITED_REC=(\d+)", prompt_str).group(1))
            res = call_mcp(mcp_endpoint, mcp_token, 2, "tools/call", {
                "name": "delegate_to_role",
                "arguments": {
                    "target_role": "Runner",
                    "instruction": f"CHAIN_STEP_1 #{cited_id}",
                    "refs": [cited_id],
                    "await_result": True
                }
            })["result"]
            assert not res.get("isError"), res
            child = json.loads(res["content"][0]["text"])
            assert "Cold review clean" in child["content"], child
            out = f"Chain finished: {child['content']}"
        else:
            # Token cap check: first child succeeds and spends >20 tokens, second must fail cap
            res1 = call_mcp(mcp_endpoint, mcp_token, 3, "tools/call", {
                "name": "delegate_to_role",
                "arguments": {
                    "target_role": "Runner",
                    "instruction": "TOKEN_SPEND_STEP",
                    "await_result": True
                }
            })["result"]
            assert not res1.get("isError"), res1
            res2 = call_mcp(mcp_endpoint, mcp_token, 4, "tools/call", {
                "name": "delegate_to_role",
                "arguments": {
                    "target_role": "Runner",
                    "instruction": "SHOULD_FAIL_TOKEN_CAP",
                    "await_result": True
                }
            })["result"]
            assert res2.get("isError") is True, res2
            assert "token cap" in res2["content"][0]["text"].lower(), res2
            out = f"Token cap enforced: {res2['content'][0]['text']}"

        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"del-prop-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":out}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"stopReason":"end_turn","usage":{"inputTokens":100,"outputTokens":20,"cachedReadTokens":0}}}) + "\n")
    sys.stdout.flush()
"##,
        )
        .unwrap();

        let runner_acp = root.join("del_runner.py");
        std::fs::write(
            &runner_acp,
            r##"import json, re, sys, urllib.request

def call_mcp(endpoint, token, rpc_id, method, params=None):
    req = urllib.request.Request(
        endpoint,
        data=json.dumps({"jsonrpc": "2.0", "id": rpc_id, "method": method, "params": params or {}}).encode("utf-8"),
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {token}"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=20) as resp:
        return json.loads(resp.read().decode("utf-8"))

mcp_endpoint = None
mcp_token = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif method == "session/new":
        srv = msg["params"]["mcpServers"][0]
        args = srv["args"]
        mcp_endpoint = args[args.index("--endpoint") + 1]
        mcp_token = {e["name"]: e["value"] for e in srv["env"]}["ARGS0_MCP_TOKEN"]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"sessionId":"del-run-sess"}}) + "\n")
    elif method == "session/prompt":
        prompt_str = json.dumps(msg["params"]["prompt"])
        if "CHAIN_STEP_1" in prompt_str:
            # 1. Cycle check back to Proposer must error
            cyc = call_mcp(mcp_endpoint, mcp_token, 1, "tools/call", {
                "name": "delegate_to_role",
                "arguments": {"target_role": "Proposer", "instruction": "cycle attempt", "await_result": True}
            })["result"]
            assert cyc.get("isError") is True and "cycle" in cyc["content"][0]["text"].lower(), cyc

            # 2. Depth=2 delegation to Helper (can_delegate=True) which tests max_depth=2 -> d=3 failure
            cited_id = int(re.search(r"#(\d+)", prompt_str).group(1))
            deep = call_mcp(mcp_endpoint, mcp_token, 2, "tools/call", {
                "name": "delegate_to_role",
                "arguments": {
                    "target_role": "Helper",
                    "instruction": "TRY_DEPTH_3",
                    "refs": [cited_id],
                    "await_result": True
                }
            })["result"]
            assert not deep.get("isError"), deep

            # 3. Cold-reviewer delegation to Referee even with mode="continue" requested
            rev = call_mcp(mcp_endpoint, mcp_token, 3, "tools/call", {
                "name": "delegate_to_role",
                "arguments": {
                    "target_role": "Referee",
                    "instruction": f"Cold review #{cited_id}",
                    "refs": [cited_id],
                    "mode": "continue",
                    "await_result": True
                }
            })["result"]
            assert not rev.get("isError"), rev
            rev_json = json.loads(rev["content"][0]["text"])
            assert rev_json["cold_reviewer_enforced"] is True
            # Structured verdicts replace the duplicated reviewer prose.
            assert "REVIEW_OK" not in rev_json["content"], rev_json
            assert "see structured verdict" in rev_json["content"], rev_json
            assert rev_json["verdict"]["summary"] == "Cold review clean", rev_json
            out = f"Runner delegated cold review: {rev_json['verdict']['summary']}"
        else:
            out = f"Executed prompt: {prompt_str}"

        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"del-run-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":out}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"stopReason":"end_turn","usage":{"inputTokens":250,"outputTokens":50,"cachedReadTokens":0}}}) + "\n")
    sys.stdout.flush()
"##,
        )
        .unwrap();

        let helper_acp = root.join("del_helper.py");
        std::fs::write(
            &helper_acp,
            r#"import json, sys, urllib.request

def call_mcp(endpoint, token, rpc_id, method, params=None):
    req = urllib.request.Request(
        endpoint,
        data=json.dumps({"jsonrpc": "2.0", "id": rpc_id, "method": method, "params": params or {}}).encode("utf-8"),
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {token}"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=20) as resp:
        return json.loads(resp.read().decode("utf-8"))

mcp_endpoint = None
mcp_token = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif method == "session/new":
        srv = msg["params"]["mcpServers"][0]
        args = srv["args"]
        mcp_endpoint = args[args.index("--endpoint") + 1]
        mcp_token = {e["name"]: e["value"] for e in srv["env"]}["ARGS0_MCP_TOKEN"]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"sessionId":"del-help-sess"}}) + "\n")
    elif method == "session/prompt":
        res = call_mcp(mcp_endpoint, mcp_token, 1, "tools/call", {
            "name": "delegate_to_role",
            "arguments": {"target_role": "Referee", "instruction": "Depth 3 overflow", "await_result": True}
        })["result"]
        assert res.get("isError") is True and "max depth" in res["content"][0]["text"].lower(), res
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"del-help-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Depth 3 blocked cleanly"}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"stopReason":"end_turn","usage":{"inputTokens":60,"outputTokens":15,"cachedReadTokens":0}}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let referee_acp = root.join("del_referee.py");
        std::fs::write(
            &referee_acp,
            r#"import json, sys

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif method == "session/new":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"sessionId":"del-ref-sess"}}) + "\n")
    elif method == "session/prompt":
        prompt_str = json.dumps(msg["params"]["prompt"])
        assert "ONLY_THIS_CITED_RECORD" in prompt_str, f"missing cited record: {prompt_str}"
        assert "UNREFERENCED_SECRET_XYZ" not in prompt_str, f"cold reviewer leaked unreferenced context: {prompt_str}"
        out = "REVIEW_OK: Cold isolation confirmed.\n```args0-verdict\n{\"verdict\":\"confirmed\",\"confidence\":1.0,\"summary\":\"Cold review clean\"}\n```\n"
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"del-ref-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":out}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"stopReason":"end_turn","usage":{"inputTokens":80,"outputTokens":20,"cachedReadTokens":0}}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.mcp.enabled = true;
        cfg.delegation.policy = args0_core::models::DelegationPolicy::ApprovalGated;
        cfg.delegation.allow_peer_delegation = true; // exercises delegation mechanics, not tier policy
        cfg.roles[0].provider = args0_core::models::AcpProvider::Agy;
        cfg.roles[0].can_delegate = true;
        cfg.roles[1].provider = args0_core::models::AcpProvider::Codex;
        cfg.roles[1].can_delegate = true;
        cfg.roles[2].provider = args0_core::models::AcpProvider::ClaudeCode;
        cfg.roles[2].role_class = args0_core::models::RoleClass::Reviewer;
        cfg.roles[2].default_mode = args0_core::models::SessionMode::Fresh;
        cfg.roles[2].can_delegate = false;

        let mut helper_role = cfg.roles[1].clone();
        helper_role.name = "Helper".into();
        helper_role.provider = args0_core::models::AcpProvider::Custom("helper_py".into());
        helper_role.can_delegate = true;
        cfg.roles.push(helper_role);

        cfg.acp.agy = AcpCommandSpec {
            program: "python3".into(),
            args: vec![proposer_acp.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.acp.codex = AcpCommandSpec {
            program: "python3".into(),
            args: vec![runner_acp.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.acp.claude_code = AcpCommandSpec {
            program: "python3".into(),
            args: vec![referee_acp.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.acp.custom.insert(
            "helper_py".into(),
            AcpCommandSpec {
                program: "python3".into(),
                args: vec![helper_acp.to_string_lossy().into_owned()],
                env: HashMap::new(),
            },
        );

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Approval-gated MCP delegate (with DelegationProposalPatch) + turn-end block rejection
        let mut rx = state.tx.subscribe();
        let approver = tokio::spawn(async move {
            let mut approved_mcp = false;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
            while tokio::time::Instant::now() < deadline {
                let Ok(Ok(raw)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await
                else {
                    break;
                };
                let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
                if val["type"] == "delegation_request"
                    && val["delegation"]["source"] == "mcp_delegate"
                {
                    let req_id = val["delegation"]["request_id"].as_str().unwrap();
                    let (c, _) = http_request(
                        addr,
                        "POST",
                        &format!("/api/delegations/{req_id}/respond"),
                        Some(r#"{"approve":true,"patch":{"instruction":"Patched Runner task"}}"#),
                    )
                    .await;
                    assert_eq!(c, 200);
                    approved_mcp = true;
                } else if val["type"] == "run_finished"
                    && val["status"] == "end_turn"
                    && approved_mcp
                {
                    // Continue only until parent Proposer finishes
                }
            }
            approved_mcp
        });

        let inv1 = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Proposer"),
                "@Proposer PHASE_APPROVAL",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let role_proposer = state.config_snapshot().roles[0].clone();
        let msg_prop = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv1.id,
            role_proposer.clone(),
            "@Proposer PHASE_APPROVAL".into(),
            vec![],
            None,
            None,
        )
        .await
        .unwrap();
        assert!(msg_prop.content.contains("Patched Runner task"));

        // Stop listener after parent finishes, and check turn-end delegation survived run_finished
        drop(approver);
        let (code, pend_body) = http_get(addr, "/api/delegations").await;
        assert_eq!(code, 200);
        let pend_list: Vec<serde_json::Value> = serde_json::from_str(&pend_body).unwrap();
        assert_eq!(pend_list.len(), 1);
        assert_eq!(pend_list[0]["source"], "turn_end_block");
        assert_eq!(pend_list[0]["delegated_by_message_id"], msg_prop.id);
        let turn_end_req_id = pend_list[0]["request_id"].as_str().unwrap().to_string();

        let (code, _) = http_request(
            addr,
            "POST",
            &format!("/api/delegations/{turn_end_req_id}/respond"),
            Some(r#"{"approve":false,"reason":"Not needed"}"#),
        )
        .await;
        assert_eq!(code, 200);
        let (_, pend_after) = http_get(addr, "/api/delegations").await;
        assert_eq!(pend_after, "[]");

        // Verify provenance in SQLite & token_ledger for Runner child of Phase 1
        let msgs = state.store.list_messages(Some("main"), 50).unwrap();
        let child_runner_msg = msgs
            .iter()
            .find(|m| {
                m.kind == MessageKind::Result
                    && m.role.as_deref() == Some("Runner")
                    && m.content.contains("Patched Runner task")
            })
            .expect("Runner child message missing");
        assert_eq!(
            child_runner_msg.parent_run_id.as_deref(),
            msg_prop.meta.get("run_id").and_then(serde_json::Value::as_str)
        );
        assert_eq!(child_runner_msg.delegated_by_message_id, Some(msg_prop.id));
        assert_eq!(child_runner_msg.delegation_depth, 1);

        let (mcode, metrics_body) = http_get(addr, "/api/optimizer/metrics?days=14").await;
        assert_eq!(mcode, 200);
        let dash: Value = serde_json::from_str(&metrics_body).unwrap();
        let ledger_runner = dash["recent_runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["message_id"].as_i64() == Some(child_runner_msg.id))
            .expect("Runner ledger entry missing");
        assert_eq!(ledger_runner["delegation_depth"], 1);
        assert_eq!(ledger_runner["delegated_by_message_id"], msg_prop.id);
        assert!(ledger_runner["chain_id"].as_str().is_some());

        // 2. Auto policy chain: Proposer(d0) -> Runner(d1) -> Helper(d2 -> d3 blocked) + Referee(d2 cold review)
        let _secret_note = state
            .store
            .insert_message(
                "main",
                MessageKind::Note,
                None,
                "UNREFERENCED_SECRET_XYZ must never leak into cold reviewer",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let cited_rec = state
            .store
            .insert_message(
                "main",
                MessageKind::Record,
                Some("Proposer"),
                "ONLY_THIS_CITED_RECORD accuracy=99.1%",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();

        let (code, _) = http_request(
            addr,
            "PUT",
            "/api/delegation/config",
            Some(r#"{"delegation":{"policy":"auto","max_depth":2,"max_chain_runs":6,"detect_cycles":true,"allow_peer_delegation":true}}"#),
        )
        .await;
        assert_eq!(code, 200);

        let inv2 = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Proposer"),
                &format!("@Proposer PHASE_AUTO_CHAIN CITED_REC={}", cited_rec.id),
                &[cited_rec.id],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let msg_chain = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv2.id,
            role_proposer.clone(),
            format!("@Proposer PHASE_AUTO_CHAIN CITED_REC={}", cited_rec.id),
            vec![cited_rec.id],
            None,
            None,
        )
        .await
        .unwrap();
        assert!(msg_chain.content.contains("Cold review clean"), "{}", msg_chain.content);

        let msgs_after = state.store.list_messages(Some("main"), 50).unwrap();
        let cold_ref_msg = msgs_after
            .iter()
            .find(|m| m.kind == MessageKind::Result && m.role.as_deref() == Some("Referee"))
            .expect("Referee cold result missing");
        assert_eq!(cold_ref_msg.delegation_depth, 2);
        assert_eq!(
            cold_ref_msg.meta.get("cold_reviewer_enforced").and_then(serde_json::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            cold_ref_msg.meta.get("session_mode").and_then(serde_json::Value::as_str),
            Some("fresh")
        );

        // 3. Enforce max_chain_tokens cap
        let (code, _) = http_request(
            addr,
            "PUT",
            "/api/delegation/config",
            Some(r#"{"delegation":{"policy":"auto","max_depth":3,"max_chain_runs":8,"max_chain_tokens":50,"detect_cycles":true,"allow_peer_delegation":true}}"#),
        )
        .await;
        assert_eq!(code, 200);

        let inv3 = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Proposer"),
                "@Proposer PHASE_TOKEN_CAP",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let msg_cap = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv3.id,
            role_proposer,
            "@Proposer PHASE_TOKEN_CAP".into(),
            vec![],
            None,
            None,
        )
        .await
        .unwrap();
        assert!(msg_cap.content.contains("Token cap enforced"));

        srv_task.abort();
        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn m5_remote_runner_mcp_bridge_and_interactive_question() {
        let root = std::env::temp_dir().join(format!("args0-m5-rem-mcp-{}", Uuid::new_v4()));
        let hub_repo = root.join("hub-repo");
        let hub_data = root.join("hub-data");
        let rem_repo = root.join("rem-repo");
        let rem_data = root.join("rem-data");
        std::fs::create_dir_all(&hub_repo).unwrap();
        std::fs::create_dir_all(&rem_repo).unwrap();

        for r in [&hub_repo, &rem_repo] {
            StdCommand::new("git").arg("-C").arg(r).args(["init"]).output().unwrap();
            StdCommand::new("git")
                .arg("-C")
                .arg(r)
                .args(["config", "user.email", "test@args0.dev"])
                .output()
                .unwrap();
            StdCommand::new("git")
                .arg("-C")
                .arg(r)
                .args(["config", "user.name", "args0-test"])
                .output()
                .unwrap();
            std::fs::write(r.join("README.md"), "# repo\n").unwrap();
            StdCommand::new("git").arg("-C").arg(r).args(["add", "."]).output().unwrap();
            StdCommand::new("git").arg("-C").arg(r).args(["commit", "-m", "init"]).output().unwrap();
        }

        let rem_acp = root.join("remote_mcp_acp.py");
        std::fs::write(
            &rem_acp,
            r#"import json, sys, urllib.request

def call_mcp(endpoint, token, rpc_id, method, params=None):
    payload = {"jsonrpc": "2.0", "id": rpc_id, "method": method}
    if params is not None:
        payload["params"] = params
    req = urllib.request.Request(
        endpoint,
        data=json.dumps(payload).encode("utf-8"),
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {token}"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=20) as resp:
        raw = resp.read().decode("utf-8")
        return json.loads(raw) if raw.strip() else None

mcp_endpoint = None
mcp_token = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif method == "session/new":
        srv = msg["params"]["mcpServers"][0]
        args = srv["args"]
        mcp_endpoint = args[args.index("--endpoint") + 1]
        mcp_token = {e["name"]: e["value"] for e in srv["env"]}["ARGS0_MCP_TOKEN"]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"sessionId":"rem-mcp-sess"}}) + "\n")
    elif method == "session/prompt":
        call_mcp(mcp_endpoint, mcp_token, 1, "initialize", {})
        call_mcp(mcp_endpoint, mcp_token, None, "notifications/initialized")
        rec = call_mcp(mcp_endpoint, mcp_token, 2, "tools/call", {
            "name": "ledger_record",
            "arguments": {
                "kind": "record",
                "title": "Remote MCP Finding",
                "content": "Recorded over remote runner stream from GPU node",
                "tags": ["remote-mcp"]
            }
        })["result"]
        assert not rec.get("isError"), rec
        rec_id = json.loads(rec["content"][0]["text"])["id"]

        ask = call_mcp(mcp_endpoint, mcp_token, 3, "tools/call", {
            "name": "ask_user",
            "arguments": {
                "question": "Proceed on remote GPU?",
                "options": [{"id": "yes", "label": "Proceed"}, {"id": "no", "label": "Stop"}]
            }
        })["result"]
        assert not ask.get("isError"), ask
        summary = json.loads(ask["content"][0]["text"])["summary"]
        out = f"Remote MCP rec=#{rec_id} answer={summary}"
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"rem-mcp-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":out}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req_id,"result":{"stopReason":"end_turn","usage":{"inputTokens":300,"outputTokens":60,"cachedReadTokens":0}}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let mut rem_cfg = ProjectConfig::default_for_project(&rem_repo);
        rem_cfg.mcp.enabled = true;
        rem_cfg.acp.codex = AcpCommandSpec {
            program: "python3".into(),
            args: vec![rem_acp.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        let daemon_state = Arc::new(RunnerDaemonState::new(
            "gpu-mcp-host".into(),
            rem_repo.clone(),
            rem_data.clone(),
            rem_cfg,
            Some("secret-m5-token".into()),
        ));
        let rem_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rem_addr = rem_listener.local_addr().unwrap();
        let daemon_task = tokio::spawn(async move {
            let _ = serve_runner_tcp(daemon_state, rem_listener).await;
        });

        let mut hub_cfg = ProjectConfig::default_for_project(&hub_repo);
        hub_cfg.mcp.enabled = true;
        hub_cfg.roles[1].provider = args0_core::models::AcpProvider::Codex;
        hub_cfg.roles[1].auto_approve_permissions = Some(true);
        let store = Store::open(hub_data.join("state.db")).unwrap();
        let blobs = BlobStore::open(hub_data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&hub_repo, hub_data.join("worktrees"));
        let hub_state = AppState::new(hub_repo.clone(), hub_cfg, store, blobs, worktrees);

        let app = api::router(hub_state.clone());
        let hub_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub_addr = hub_listener.local_addr().unwrap();
        let hub_task = tokio::spawn(async move {
            let _ = axum::serve(hub_listener, app).await;
        });

        let (code, _) = http_request(
            hub_addr,
            "POST",
            "/api/runners",
            Some(&format!(
                r#"{{"id":"gpu-sim","name":"GPU MCP","transport":{{"kind":"tcp","address":"{rem_addr}"}},"auth_token":"secret-m5-token"}}"#
            )),
        )
        .await;
        assert_eq!(code, 201);

        let mut rx = hub_state.tx.subscribe();
        let q_responder = tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
            while tokio::time::Instant::now() < deadline {
                let Ok(Ok(raw)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await
                else {
                    break;
                };
                let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
                if val["type"] == "question_request" {
                    let req_id = val["question"]["request_id"].as_str().unwrap();
                    let (c, _) = http_request(
                        hub_addr,
                        "POST",
                        &format!("/api/questions/{req_id}/respond"),
                        Some(r#"{"selected_ids":["yes"],"selected_labels":["Proceed"]}"#),
                    )
                    .await;
                    assert_eq!(c, 200);
                    return true;
                }
            }
            false
        });

        let runner_role = hub_state
            .config_snapshot()
            .roles
            .into_iter()
            .find(|r| r.name == "Runner")
            .unwrap();
        let inv = hub_state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Runner"),
                "@Runner remote mcp task",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();

        let res_msg = dispatch::run_role_dispatch(
            hub_state.clone(),
            "main".into(),
            inv.id,
            runner_role,
            "@Runner remote mcp task".into(),
            vec![],
            None,
            Some("gpu-sim".into()),
        )
        .await
        .unwrap();

        assert!(q_responder.await.unwrap());
        assert_eq!(
            res_msg.meta.get("runner_node").and_then(serde_json::Value::as_str),
            Some("gpu-sim")
        );
        assert!(res_msg.content.contains("answer=Proceed"));
        let qa_list = res_msg.meta["qa_interactions"].as_array().unwrap();
        assert_eq!(qa_list.len(), 1);
        assert_eq!(qa_list[0]["source"], "mcp_ask_user");

        let hub_msgs = hub_state.store.list_messages(Some("main"), 50).unwrap();
        assert!(hub_msgs.iter().any(|m| {
            m.kind == MessageKind::Record
                && m.content.contains("Recorded over remote runner stream from GPU node")
        }));

        daemon_task.abort();
        hub_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn serves_workspace_file_mutations_git_status_and_thread_groups() {
        let root = std::env::temp_dir().join(format!("args0-files-groups-e2e-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();

        run_git(&repo, &["init"]);
        std::fs::write(repo.join("README.md"), "# initial\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let cfg = ProjectConfig::default_for_project(&repo);
        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Thread grouping REST API: create with group, update title preserving group, clear group, rename group.
        let (code, body) = http_request(
            addr,
            "POST",
            "/api/conversations",
            Some(r#"{"title":"Gate Run 1","group_name":"Ablations"}"#),
        )
        .await;
        assert_eq!(code, 201, "body={body}");
        let conv1: Value = serde_json::from_str(&body).unwrap();
        let conv1_id = conv1["id"].as_str().unwrap().to_string();
        assert_eq!(conv1["group_name"].as_str(), Some("Ablations"));

        let (code, body) = http_request(
            addr,
            "POST",
            "/api/conversations",
            Some(r#"{"title":"Gate Run 2","group_name":"Ablations"}"#),
        )
        .await;
        assert_eq!(code, 201);
        let conv2: Value = serde_json::from_str(&body).unwrap();
        let conv2_id = conv2["id"].as_str().unwrap().to_string();

        // Rename title without sending group_name preserves existing group_name.
        let (code, body) = http_request(
            addr,
            "PATCH",
            &format!("/api/conversations/{conv1_id}"),
            Some(r#"{"title":"Gate Run 1 Renamed"}"#),
        )
        .await;
        assert_eq!(code, 200);
        let updated: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(updated["title"].as_str(), Some("Gate Run 1 Renamed"));
        assert_eq!(updated["group_name"].as_str(), Some("Ablations"));

        // Explicit group_name: null clears the group.
        let (code, body) = http_request(
            addr,
            "PATCH",
            &format!("/api/conversations/{conv2_id}"),
            Some(r#"{"group_name":null}"#),
        )
        .await;
        assert_eq!(code, 200);
        let cleared: Value = serde_json::from_str(&body).unwrap();
        assert!(cleared["group_name"].is_null());

        // Rename group via /api/conversations/groups/{name}.
        let (code, body) = http_request(
            addr,
            "PATCH",
            "/api/conversations/groups/Ablations",
            Some(r#"{"new_name":"Experiments"}"#),
        )
        .await;
        assert_eq!(code, 200);
        let grp_resp: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(grp_resp["updated"].as_u64(), Some(1));

        // 2. Workspace Files CRUD + ETag conflict + Git Status.
        let (code, body) = http_get(addr, "/api/files/content?path=README.md").await;
        assert_eq!(code, 200);
        let file_json: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(file_json["editable"].as_bool(), Some(true));
        let etag1 = file_json["etag"].as_str().unwrap().to_string();

        let (code, body) = http_request(
            addr,
            "PUT",
            "/api/files/content",
            Some(&format!(
                r#"{{"path":"README.md","content":"{}","expected_etag":"{}"}}"#,
                "# edited via API\\n", etag1
            )),
        )
        .await;
        assert_eq!(code, 200, "body={body}");
        let save_json: Value = serde_json::from_str(&body).unwrap();
        let etag2 = save_json["etag"].as_str().unwrap().to_string();
        assert_ne!(etag2, etag1);

        // Stale etag returns 409 Conflict with current_etag.
        let (code, body) = http_request(
            addr,
            "PUT",
            "/api/files/content",
            Some(&format!(
                r#"{{"path":"README.md","content":"stale","expected_etag":"{etag1}"}}"#
            )),
        )
        .await;
        assert_eq!(code, 409, "body={body}");
        let conflict: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(conflict["current_etag"].as_str(), Some(etag2.as_str()));

        // Force overwrite succeeds.
        let (code, _) = http_request(
            addr,
            "PUT",
            "/api/files/content",
            Some(r#"{"path":"README.md","content":"forced\n","force":true}"#),
        )
        .await;
        assert_eq!(code, 200);

        // Create file & dir, rename, verify git status, and delete.
        let (code, body) = http_request(
            addr,
            "POST",
            "/api/files/entry",
            Some(r#"{"path":"notes/todo.md","is_dir":false,"content":"- item\n"}"#),
        )
        .await;
        assert_eq!(code, 201, "body={body}");

        let (code, body) = http_request(
            addr,
            "POST",
            "/api/files/rename",
            Some(r#"{"from":"notes/todo.md","to":"notes/done.md"}"#),
        )
        .await;
        assert_eq!(code, 200, "body={body}");
        let ren_json: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(ren_json["path"].as_str(), Some("notes/done.md"));

        let (code, body) = http_get(addr, "/api/files/status").await;
        assert_eq!(code, 200);
        let st_json: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(st_json["is_git"].as_bool(), Some(true));
        assert_eq!(st_json["files"]["README.md"].as_str(), Some("M"));
        assert_eq!(st_json["files"]["notes/done.md"].as_str(), Some("??"));

        let (code, _) = http_request(
            addr,
            "DELETE",
            "/api/files/entry?path=notes&recursive=true",
            None,
        )
        .await;
        assert_eq!(code, 204);

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn answer_question_and_dispatch_do_not_trigger_mid_sentence_role_mentions() {
        let root = std::env::temp_dir().join(format!("args0-question-dispatch-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();

        run_git(&repo, &["init"]);
        std::fs::write(repo.join("README.md"), "# test\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let mut cfg = ProjectConfig::default_for_project(&repo);
        let mut reviewer_role = cfg
            .roles
            .iter()
            .find(|r| r.name == "Referee")
            .cloned()
            .unwrap();
        reviewer_role.name = "Reviewer".into();
        cfg.roles.push(reviewer_role);
        cfg.acp.agy.program = "nonexistent-args0-test-bin".into();
        cfg.acp.claude_code.program = "nonexistent-args0-test-bin".into();
        cfg.acp.codex.program = "nonexistent-args0-test-bin".into();

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        async fn wait_for_conv_results(
            rx: &mut tokio::sync::broadcast::Receiver<String>,
            conv_id: &str,
            expected_results: usize,
        ) {
            let mut count = 0usize;
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
            while tokio::time::Instant::now() < deadline {
                let wait_dur = if count >= expected_results {
                    std::time::Duration::from_millis(200)
                } else {
                    std::time::Duration::from_secs(5)
                };
                match tokio::time::timeout(wait_dur, rx.recv()).await {
                    Ok(Ok(raw)) => {
                        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                            if val["type"] == "message"
                                && val["message"]["conversation_id"].as_str() == Some(conv_id)
                                && val["message"]["kind"] == "result"
                            {
                                count += 1;
                            }
                        }
                    }
                    _ if count >= expected_results => break,
                    Err(_) => break,
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                }
            }
            assert!(
                count >= expected_results,
                "expected at least {expected_results} result messages in `{conv_id}`, saw {count}"
            );
        }

        // 1. Turn-end question option mentioning @Reviewer must only dispatch the asking @Proposer role.
        let question_content = r#"Ready to proceed.

```args0-question
{
  "question": "With Reviewer #27's final two pre-freeze corrections applied, how would you like to proceed?",
  "options": [
    {
      "id": "rereview-k10-27",
      "label": "Have @Reviewer run the final verification pass on the updated K.10 contract and proposal",
      "recommended": true
    },
    {
      "id": "design-chess-c1",
      "label": "Start designing the Chess C.1 pre-contract proposal and prior-work survey next",
      "recommended": false
    }
  ],
  "multi_select": false
}
```"#;
        let q_msg = state
            .store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Proposer"),
                question_content,
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();

        let mut rx = state.tx.subscribe();
        let (code, ans_body) = http_request(
            addr,
            "POST",
            &format!("/api/messages/{}/answer-question", q_msg.id),
            Some(r#"{"selected_ids":["rereview-k10-27"],"dispatch_reply":true}"#),
        )
        .await;
        assert_eq!(code, 200, "answer-question failed: {ans_body}");
        wait_for_conv_results(&mut rx, "main", 1).await;

        let main_msgs: Vec<_> = state
            .store
            .list_messages(Some("main"), 50)
            .unwrap()
            .into_iter()
            .filter(|m| m.id > q_msg.id)
            .collect();
        let main_invs: Vec<_> = main_msgs
            .iter()
            .filter(|m| m.kind == MessageKind::Invocation)
            .collect();
        let main_results: Vec<_> = main_msgs
            .iter()
            .filter(|m| m.kind == MessageKind::Result)
            .collect();
        assert_eq!(main_invs.len(), 1);
        assert_eq!(main_invs[0].role.as_deref(), Some("Proposer"));
        assert_eq!(main_results.len(), 1);
        assert_eq!(main_results[0].role.as_deref(), Some("Proposer"));
        assert!(
            !main_msgs
                .iter()
                .any(|m| m.role.as_deref() == Some("Reviewer")),
            "Reviewer must not be dispatched when answering Proposer's question: {main_msgs:?}"
        );

        // 2. Leading @Proposer with mid-sentence @Reviewer must only dispatch Proposer.
        state
            .store
            .create_conversation(Some("conv-mid"), "Mid mention")
            .unwrap();
        let mut rx_mid = state.tx.subscribe();
        dispatch::spawn_dispatch(
            state.clone(),
            "conv-mid".into(),
            "@Proposer Have @Reviewer verify #1".into(),
            None,
            None,
        );
        wait_for_conv_results(&mut rx_mid, "conv-mid", 1).await;
        let mid_msgs = state.store.list_messages(Some("conv-mid"), 50).unwrap();
        assert_eq!(
            mid_msgs
                .iter()
                .filter(|m| m.kind == MessageKind::Result)
                .count(),
            1
        );
        assert!(mid_msgs
            .iter()
            .all(|m| m.role.as_deref() == Some("Proposer")));

        // 3. No leading @Role prefix routes to default_role (Proposer), not mid-sentence @Reviewer.
        state
            .store
            .create_conversation(Some("conv-default"), "Default role")
            .unwrap();
        let mut rx_def = state.tx.subscribe();
        dispatch::spawn_dispatch(
            state.clone(),
            "conv-default".into(),
            "Have @Reviewer verify #1".into(),
            None,
            None,
        );
        wait_for_conv_results(&mut rx_def, "conv-default", 1).await;
        let def_msgs = state.store.list_messages(Some("conv-default"), 50).unwrap();
        assert_eq!(
            def_msgs
                .iter()
                .filter(|m| m.kind == MessageKind::Result)
                .count(),
            1
        );
        assert!(def_msgs
            .iter()
            .all(|m| m.role.as_deref() == Some("Proposer")));

        // 4. Explicit leading multi-role prefix dispatches both Proposer and Reviewer.
        state
            .store
            .create_conversation(Some("conv-multi"), "Multi prefix")
            .unwrap();
        let mut rx_multi = state.tx.subscribe();
        dispatch::spawn_dispatch(
            state.clone(),
            "conv-multi".into(),
            "@Proposer @Reviewer verify #1".into(),
            None,
            None,
        );
        wait_for_conv_results(&mut rx_multi, "conv-multi", 2).await;
        let multi_results: Vec<_> = state
            .store
            .list_messages(Some("conv-multi"), 50)
            .unwrap()
            .into_iter()
            .filter(|m| m.kind == MessageKind::Result)
            .collect();
        assert_eq!(multi_results.len(), 2);
        let result_roles: Vec<_> = multi_results
            .iter()
            .filter_map(|m| m.role.as_deref())
            .collect();
        assert!(result_roles.contains(&"Proposer"));
        assert!(result_roles.contains(&"Reviewer"));

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn shared_thread_worktree_and_referee_scratch_snapshot() {
        let root = std::env::temp_dir().join(format!("args0-shared-wt-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("README.md"), "# shared wt\n").unwrap();
        for args in [
            vec!["init"],
            vec!["checkout", "-B", "main"],
            vec!["config", "user.email", "test@args0.dev"],
            vec!["config", "user.name", "args0-test"],
            vec!["add", "."],
            vec!["commit", "-m", "init"],
        ] {
            StdCommand::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .output()
                .unwrap();
        }

        let prop_script = root.join("prop_shared.py");
        std::fs::write(
            &prop_script,
            r#"import json, os, sys
cwd = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif m == "session/new":
        cwd = msg["params"]["cwd"]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"p-sess"}}) + "\n")
    elif m == "session/prompt":
        p = json.dumps(msg["params"]["prompt"])
        assert "shared thread worktree `thread-main`" in p, p
        os.makedirs(os.path.join(cwd, "src"), exist_ok=True)
        with open(os.path.join(cwd, "src", "spec.txt"), "w") as f:
            f.write("proposer_v1\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"p-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Wrote src/spec.txt"}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn","usage":{"inputTokens":50,"outputTokens":10,"cachedReadTokens":0}}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let run_script = root.join("run_shared.py");
        std::fs::write(
            &run_script,
            r#"import json, os, sys
cwd = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif m == "session/new":
        cwd = msg["params"]["cwd"]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"r-sess"}}) + "\n")
    elif m == "session/prompt":
        spec_path = os.path.join(cwd, "src", "spec.txt")
        assert os.path.exists(spec_path), f"Runner did not see Proposer file in {cwd}"
        with open(spec_path) as f:
            prev = f.read()
        assert "proposer_v1" in prev, prev
        with open(spec_path, "w") as f:
            f.write(prev + "runner_v2\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"r-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Updated src/spec.txt"}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn","usage":{"inputTokens":60,"outputTokens":12,"cachedReadTokens":0}}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let ref_script = root.join("ref_shared.py");
        std::fs::write(
            &ref_script,
            r#"import json, os, sys
cwd = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif m == "session/new":
        cwd = msg["params"]["cwd"]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"ref-sess"}}) + "\n")
    elif m == "session/prompt":
        p = json.dumps(msg["params"]["prompt"])
        assert "ephemeral scratch snapshot" in p and "thread-main" in p, p
        spec_path = os.path.join(cwd, "src", "spec.txt")
        assert os.path.exists(spec_path), f"Referee scratch missing uncommitted spec.txt in {cwd}"
        with open(spec_path) as f:
            content = f.read()
        assert "proposer_v1" in content and "runner_v2" in content, content
        # Ephemeral edit in scratch must never leak back to thread-main.
        with open(os.path.join(cwd, "src", "scratch_only.txt"), "w") as f:
            f.write("scratch temp\n")
        out = "Verified shared changes.\n```args0-verdict\n{\"verdict\":\"confirmed\",\"null_test\":\"uncommitted check\",\"null_result\":\"passed\",\"evidence\":\"spec.txt matches\",\"reasoning\":\"clean\"}\n```\n"
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ref-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":out}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn","usage":{"inputTokens":40,"outputTokens":10,"cachedReadTokens":0}}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.acp.auto_approve_permissions = true;
        cfg.acp.agy = AcpCommandSpec {
            program: "python3".into(),
            args: vec![prop_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.acp.codex = AcpCommandSpec {
            program: "python3".into(),
            args: vec![run_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.acp.claude_code = AcpCommandSpec {
            program: "python3".into(),
            args: vec![ref_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);

        let roles = state.config_snapshot().roles;
        let proposer = roles[0].clone();
        let runner = roles[1].clone();
        let referee = roles[2].clone();

        let inv1 = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Proposer"),
                "@Proposer write spec",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let p_msg = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv1.id,
            proposer,
            "@Proposer write spec".into(),
            vec![],
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(p_msg.meta["worktree"].as_str(), Some("thread-main"));
        assert!(p_msg.diff_blob.is_some());

        let inv2 = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Runner"),
                "@Runner update spec",
                &[p_msg.id],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let r_msg = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv2.id,
            runner,
            "@Runner update spec".into(),
            vec![p_msg.id],
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_msg.meta["worktree"].as_str(), Some("thread-main"));
        assert!(r_msg.diff_blob.is_some());
        assert_ne!(p_msg.diff_blob, r_msg.diff_blob);

        let r_diff_bytes = state.blobs.get(r_msg.diff_blob.as_deref().unwrap()).unwrap();
        let r_diff_str = String::from_utf8_lossy(&r_diff_bytes);
        assert!(r_diff_str.contains("+runner_v2"));
        assert!(!r_diff_str.contains("+proposer_v1"));

        let inv3 = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Referee"),
                &format!("@Referee inspect #{}", r_msg.id),
                &[r_msg.id],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let ref_msg = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv3.id,
            referee,
            format!("@Referee inspect #{}", r_msg.id),
            vec![r_msg.id],
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(ref_msg.meta["worktree"],
            args0_acp::worktree::scratch_worktree_slug("main", "Referee"));
        assert_eq!(
            ref_msg.meta["snapshot_from_worktree"].as_str(),
            Some("thread-main")
        );
        assert_eq!(
            ref_msg.verdict.as_ref().map(|v| v.verdict.clone()),
            Some(args0_core::models::VerdictKind::Confirmed)
        );

        let wt_path = state.worktrees.resolve_worktree_path("thread-main").unwrap();
        assert!(!wt_path.join("src/scratch_only.txt").exists());
        assert_eq!(
            std::fs::read_to_string(wt_path.join("src/spec.txt")).unwrap(),
            "proposer_v1\nrunner_v2\n"
        );
        assert!(!repo.join("src/spec.txt").exists());

        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn role_worktree_scope_override_isolates_per_role() {
        let root = std::env::temp_dir().join(format!("args0-role-scope-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("README.md"), "# role scope\n").unwrap();
        for args in [
            vec!["init"],
            vec!["checkout", "-B", "main"],
            vec!["config", "user.email", "test@args0.dev"],
            vec!["config", "user.name", "args0-test"],
            vec!["add", "."],
            vec!["commit", "-m", "init"],
        ] {
            StdCommand::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .output()
                .unwrap();
        }

        let script = root.join("role_scope_acp.py");
        std::fs::write(
            &script,
            r#"import json, os, sys
cwd = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif m == "session/new":
        cwd = msg["params"]["cwd"]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"rs-sess"}}) + "\n")
    elif m == "session/prompt":
        marker = "prop.txt" if "Proposer" in json.dumps(msg["params"]["prompt"]) else "run.txt"
        with open(os.path.join(cwd, marker), "w") as f:
            f.write(cwd + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"rs-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn","usage":{"inputTokens":20,"outputTokens":5,"cachedReadTokens":0}}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.acp.auto_approve_permissions = true;
        let spec = AcpCommandSpec {
            program: "python3".into(),
            args: vec![script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.acp.agy = spec.clone();
        cfg.acp.codex = spec;

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (code, init_roles_body) = http_get(addr, "/api/roles").await;
        assert_eq!(code, 200);
        let init_roles_json: Value = serde_json::from_str(&init_roles_body).unwrap();
        assert_eq!(init_roles_json["verify_role"], "Referee");

        let roles = state.config_snapshot().roles;
        let put_body = serde_json::json!({
            "roles": roles,
            "default_role": "Proposer",
            "verify_role": "runner",
            "worktree_scope": "role"
        });
        let (code, resp_body) = http_request(
            addr,
            "PUT",
            "/api/roles",
            Some(&put_body.to_string()),
        )
        .await;
        assert_eq!(code, 200, "PUT /api/roles failed: {resp_body}");
        let resp_json: Value = serde_json::from_str(&resp_body).unwrap();
        assert_eq!(resp_json["worktree_scope"], "role");
        assert_eq!(resp_json["verify_role"], "Runner");

        let (code, get_body) = http_get(addr, "/api/roles").await;
        assert_eq!(code, 200);
        let get_json: Value = serde_json::from_str(&get_body).unwrap();
        assert_eq!(get_json["worktree_scope"], "role");
        assert_eq!(get_json["verify_role"], "Runner");

        // Clearing verify_role falls back cleanly to configured reviewer role.
        let clear_body = serde_json::json!({
            "roles": roles,
            "default_role": "Proposer",
            "verify_role": ""
        });
        let (code, cleared_resp) = http_request(
            addr,
            "PUT",
            "/api/roles",
            Some(&clear_body.to_string()),
        )
        .await;
        assert_eq!(code, 200);
        let cleared_json: Value = serde_json::from_str(&cleared_resp).unwrap();
        assert_eq!(cleared_json["verify_role"], "Referee");

        let updated_roles = state.config_snapshot().roles;
        for (role, text) in [(&updated_roles[0], "@Proposer p"), (&updated_roles[1], "@Runner r")] {
            let inv = state
                .store
                .insert_message(
                    "main",
                    MessageKind::Invocation,
                    Some(&role.name),
                    text,
                    &[],
                    None,
                    None,
                    None,
                    &HashMap::new(),
                )
                .unwrap();
            dispatch::run_role_dispatch(
                state.clone(),
                "main".into(),
                inv.id,
                role.clone(),
                text.into(),
                vec![],
                None,
                None,
            )
            .await
            .unwrap();
        }

        let (code, wt_body) = http_get(addr, "/api/worktrees").await;
        assert_eq!(code, 200);
        let wts: Vec<Value> = serde_json::from_str(&wt_body).unwrap();
        let slugs: Vec<&str> = wts.iter().filter_map(|w| w["slug"].as_str()).collect();
        assert!(slugs.contains(&"main-proposer"), "{slugs:?}");
        assert!(slugs.contains(&"main-runner"), "{slugs:?}");

        let prop_wt = state.worktrees.resolve_worktree_path("main-proposer").unwrap();
        let run_wt = state.worktrees.resolve_worktree_path("main-runner").unwrap();
        assert!(prop_wt.join("prop.txt").exists());
        assert!(!prop_wt.join("run.txt").exists());
        assert!(run_wt.join("run.txt").exists());
        assert!(!run_wt.join("prop.txt").exists());

        server_task.abort();
        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn awaited_delegation_on_shared_worktree_avoids_deadlock_and_duplicate_diff() {
        let root = std::env::temp_dir().join(format!("args0-del-shared-wt-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("README.md"), "# del shared\n").unwrap();
        for args in [
            vec!["init"],
            vec!["checkout", "-B", "main"],
            vec!["config", "user.email", "test@args0.dev"],
            vec!["config", "user.name", "args0-test"],
            vec!["add", "."],
            vec!["commit", "-m", "init"],
        ] {
            StdCommand::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .output()
                .unwrap();
        }

        let prop_script = root.join("del_shared_prop.py");
        std::fs::write(
            &prop_script,
            r#"import json, sys, urllib.request
def call_mcp(endpoint, token, rpc_id, method, params=None):
    req = urllib.request.Request(
        endpoint,
        data=json.dumps({"jsonrpc":"2.0","id":rpc_id,"method":method,"params":params or {}}).encode("utf-8"),
        headers={"Content-Type":"application/json","Authorization":f"Bearer {token}"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=20) as resp:
        return json.loads(resp.read().decode("utf-8"))

mcp_endpoint = None
mcp_token = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif m == "session/new":
        srv = msg["params"]["mcpServers"][0]
        args = srv["args"]
        mcp_endpoint = args[args.index("--endpoint") + 1]
        mcp_token = {e["name"]: e["value"] for e in srv["env"]}["ARGS0_MCP_TOKEN"]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"dp-sess"}}) + "\n")
    elif m == "session/prompt":
        res = call_mcp(mcp_endpoint, mcp_token, 1, "tools/call", {
            "name": "delegate_to_role",
            "arguments": {
                "target_role": "Runner",
                "instruction": "Create src/delegated.rs",
                "await_result": True
            }
        })["result"]
        assert not res.get("isError"), res
        child = json.loads(res["content"][0]["text"])
        assert child["status"] == "completed", child
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"dp-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Delegated cleanly"}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn","usage":{"inputTokens":30,"outputTokens":10,"cachedReadTokens":0}}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let run_script = root.join("del_shared_run.py");
        std::fs::write(
            &run_script,
            r#"import json, os, sys
cwd = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif m == "session/new":
        cwd = msg["params"]["cwd"]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"dr-sess"}}) + "\n")
    elif m == "session/prompt":
        os.makedirs(os.path.join(cwd, "src"), exist_ok=True)
        with open(os.path.join(cwd, "src", "delegated.rs"), "w") as f:
            f.write("pub fn delegated() -> i32 { 42 }\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"dr-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Implemented delegated.rs"}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn","usage":{"inputTokens":25,"outputTokens":8,"cachedReadTokens":0}}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.mcp.enabled = true;
        cfg.delegation.policy = args0_core::models::DelegationPolicy::Auto;
        cfg.delegation.allow_peer_delegation = true; // exercises delegation mechanics, not tier policy
        cfg.acp.auto_approve_permissions = true;
        cfg.acp.agy = AcpCommandSpec {
            program: "python3".into(),
            args: vec![prop_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.acp.codex = AcpCommandSpec {
            program: "python3".into(),
            args: vec![run_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);

        let proposer = state.config_snapshot().roles[0].clone();
        let inv = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Proposer"),
                "@Proposer delegate to Runner",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();

        let prop_msg = tokio::time::timeout(
            Duration::from_secs(15),
            dispatch::run_role_dispatch(
                state.clone(),
                "main".into(),
                inv.id,
                proposer,
                "@Proposer delegate to Runner".into(),
                vec![],
                None,
                None,
            ),
        )
        .await
        .expect("awaited delegation on shared worktree deadlocked/timed out")
        .unwrap();

        assert_eq!(prop_msg.meta["worktree"].as_str(), Some("thread-main"));
        assert!(
            prop_msg.diff_blob.is_none(),
            "Proposer must not duplicate Runner's diff: {:?}",
            prop_msg.diff_blob
        );

        let msgs = state.store.list_messages(Some("main"), 50).unwrap();
        let runner_res = msgs
            .iter()
            .find(|m| m.kind == MessageKind::Result && m.role.as_deref() == Some("Runner"))
            .unwrap();
        assert_eq!(runner_res.meta["worktree"].as_str(), Some("thread-main"));
        assert!(runner_res.diff_blob.is_some());
        let wt_path = state.worktrees.resolve_worktree_path("thread-main").unwrap();
        assert!(wt_path.join("src/delegated.rs").exists());

        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn http_worktree_lifecycle_sync_squash_autosync_and_delete() {
        let root = std::env::temp_dir().join(format!("args0-http-wt-life-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/app.txt"), "v1\n").unwrap();
        std::fs::write(repo.join("src/up.txt"), "up1\n").unwrap();
        for args in [
            vec!["init"],
            vec!["checkout", "-B", "main"],
            vec!["config", "user.email", "test@args0.dev"],
            vec!["config", "user.name", "args0-test"],
            vec!["add", "."],
            vec!["commit", "-m", "init"],
        ] {
            StdCommand::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .output()
                .unwrap();
        }

        let mut cfg = ProjectConfig::default_for_project(&repo);
        // Avoid invoking a real local ACP CLI during the HTTP worktree lifecycle test.
        cfg.roles.clear();
        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);

        let wt = state
            .worktrees
            .prepare_worktree("thread-main", &args0_core::models::GitPolicy::BranchAuto)
            .await
            .unwrap();
        std::fs::write(wt.path.join("src/app.txt"), "v2\n").unwrap();
        state
            .worktrees
            .commit_worktree(
                "thread-main",
                "commit app v2",
                &["src/app.txt".into()],
                None,
                &["src/**".into()],
                &[],
                false,
            )
            .await
            .unwrap();
        std::fs::write(wt.path.join("src/extra.txt"), "extra dirty\n").unwrap();

        // Advance main upstream so thread-main is behind by 1.
        std::fs::write(repo.join("src/up.txt"), "up2\n").unwrap();
        for args in [vec!["add", "src/up.txt"], vec!["commit", "-m", "upstream up2"]] {
            StdCommand::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .output()
                .unwrap();
        }

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (code, list_body) = http_get(addr, "/api/worktrees").await;
        assert_eq!(code, 200);
        let list_json: Vec<Value> = serde_json::from_str(&list_body).unwrap();
        assert_eq!(list_json[0]["ahead_of_repo_head"], 1);
        assert_eq!(list_json[0]["behind_repo_head"], 1);

        let (code, status_body) = http_get(addr, "/api/worktrees/thread-main/status").await;
        assert_eq!(code, 200);
        let status_json: Value = serde_json::from_str(&status_body).unwrap();
        assert_eq!(status_json["ahead_of_repo_head"], 1);
        assert_eq!(status_json["behind_repo_head"], 1);
        assert_eq!(status_json["ahead_commits"].as_array().unwrap().len(), 1);

        // Generate commit message for uncommitted dirty file (fallback when no local ACP CLI configured).
        let (code, msg_body) = http_request(
            addr,
            "POST",
            "/api/worktrees/thread-main/commit-message",
            Some(r#"{"files":["src/extra.txt"]}"#),
        )
        .await;
        assert_eq!(code, 200, "{msg_body}");
        let msg_json: Value = serde_json::from_str(&msg_body).unwrap();
        assert!(
            msg_json["message"].as_str().unwrap_or("").contains("src/extra.txt"),
            "{msg_json}"
        );

        // Generate commit message for committed scope (uses ahead commit subject).
        let (code, committed_msg_body) = http_request(
            addr,
            "POST",
            "/api/worktrees/thread-main/commit-message",
            Some(r#"{"scope":"committed"}"#),
        )
        .await;
        assert_eq!(code, 200, "{committed_msg_body}");
        let committed_msg_json: Value = serde_json::from_str(&committed_msg_body).unwrap();
        assert_eq!(committed_msg_json["message"], "commit app v2", "{committed_msg_json}");

        // Sync with main over HTTP.
        let (code, sync_body) = http_request(
            addr,
            "POST",
            "/api/worktrees/thread-main/sync",
            Some(r#"{"strategy":"rebase"}"#),
        )
        .await;
        assert_eq!(code, 200, "sync failed: {sync_body}");
        let sync_json: Value = serde_json::from_str(&sync_body).unwrap();
        assert_eq!(sync_json["behind_repo_head"], 0);
        assert_eq!(sync_json["ahead_of_repo_head"], 1);

        // Advance main again, then squash merge to main and verify auto-sync!
        std::fs::write(repo.join("src/up.txt"), "up3\n").unwrap();
        for args in [vec!["add", "src/up.txt"], vec!["commit", "-m", "upstream up3"]] {
            StdCommand::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .output()
                .unwrap();
        }
        let (code, prom_body) = http_request(
            addr,
            "POST",
            "/api/worktrees/thread-main/promote",
            Some(r#"{"mode":"head","squash":true,"files":["src/extra.txt"],"message":"squash thread-main"}"#),
        )
        .await;
        assert_eq!(code, 200, "squash promote failed: {prom_body}");
        let prom_json: Value = serde_json::from_str(&prom_body).unwrap();
        assert_eq!(prom_json["synced_to_head"], true);
        assert_eq!(prom_json["worktree_removed"], false);

        let (code, post_status) = http_get(addr, "/api/worktrees/thread-main/status").await;
        assert_eq!(code, 200);
        let post_json: Value = serde_json::from_str(&post_status).unwrap();
        assert_eq!(post_json["ahead_of_repo_head"], 0);
        assert_eq!(post_json["behind_repo_head"], 0);
        assert_eq!(post_json["dirty_files"], 0);

        // Dirty worktree refuses non-forced delete with 409, then removes on force=true.
        std::fs::write(wt.path.join("src/dirty_del.txt"), "unsaved\n").unwrap();
        let (code, _) = http_request(addr, "DELETE", "/api/worktrees/thread-main", None).await;
        assert_eq!(code, 409);

        let (code, _) = http_request(
            addr,
            "DELETE",
            "/api/worktrees/thread-main?force=true&delete_branch=true",
            None,
        )
        .await;
        assert_eq!(code, 204);
        let (code, list_after_del) = http_get(addr, "/api/worktrees").await;
        assert_eq!(code, 200);
        assert_eq!(list_after_del, "[]");

        // Promote with remove_worktree_after: true removes clean worktree automatically.
        let wt2 = state
            .worktrees
            .prepare_worktree("thread-main", &args0_core::models::GitPolicy::ReviewGated)
            .await
            .unwrap();
        std::fs::write(wt2.path.join("src/final.txt"), "final\n").unwrap();
        let (code, rem_prom_body) = http_request(
            addr,
            "POST",
            "/api/worktrees/thread-main/promote",
            Some(r#"{"mode":"head","remove_worktree_after":true,"delete_branch":true,"files":["src/final.txt"],"message":"merge and remove"}"#),
        )
        .await;
        assert_eq!(code, 200, "promote+remove failed: {rem_prom_body}");
        let rem_json: Value = serde_json::from_str(&rem_prom_body).unwrap();
        assert_eq!(rem_json["synced_to_head"], true);
        assert_eq!(rem_json["worktree_removed"], true);
        let (code, list_after_rem) = http_get(addr, "/api/worktrees").await;
        assert_eq!(code, 200);
        assert_eq!(list_after_rem, "[]");

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn diff_endpoints_bound_large_blobs_report_ignored_paths_and_serve_per_file() {
        let root = std::env::temp_dir().join(format!("args0-diff-api-test-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(repo.join("src")).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join(".gitignore"), "runs/\n").unwrap();
        std::fs::write(repo.join("src/small.rs"), "pub fn s() -> i32 { 1 }\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let cfg = ProjectConfig::default_for_project(&repo);
        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);

        let small_sec = "diff --git a/src/small.rs b/src/small.rs\n--- a/src/small.rs\n+++ b/src/small.rs\n@@ -1 +1 @@\n-pub fn s() -> i32 { 1 }\n+pub fn s() -> i32 { 2 }\n";
        let big_body = (0..120)
            .map(|i| format!("+let line_{i} = \"{}\";", "x".repeat(48)))
            .collect::<Vec<_>>()
            .join("\n");
        let run_sec = format!(
            "diff --git a/runs/exp1/huge.log b/runs/exp1/huge.log\nnew file mode 100644\n--- /dev/null\n+++ b/runs/exp1/huge.log\n@@ -0,0 +1,120 @@\n{big_body}\n"
        );
        let big_sec = format!(
            "diff --git a/src/big.rs b/src/big.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/big.rs\n@@ -0,0 +1,120 @@\n{big_body}\n"
        );
        let full_blob = format!("{run_sec}{small_sec}{big_sec}");
        let blob_hash = state.blobs.put(full_blob.as_bytes()).unwrap();

        let files_meta = serde_json::json!([
            { "path": "runs/exp1/huge.log", "additions": 120, "deletions": 0, "binary": false },
            { "path": "src/small.rs", "additions": 1, "deletions": 1, "binary": false },
            { "path": "src/big.rs", "additions": 120, "deletions": 0, "binary": false },
        ]);
        let mut meta = HashMap::new();
        meta.insert("worktree".into(), Value::String("thread-main".into()));
        meta.insert("diff_files".into(), files_meta);
        meta.insert("diff_additions".into(), Value::from(241));
        meta.insert("diff_deletions".into(), Value::from(1));
        let msg = state
            .store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Runner"),
                "Done",
                &[],
                None,
                Some(&blob_hash),
                None,
                &meta,
            )
            .unwrap();

        let wt = state
            .worktrees
            .prepare_worktree("thread-main", &args0_core::models::GitPolicy::ReviewGated)
            .await
            .unwrap();
        std::fs::write(wt.path.join("src/small.rs"), "pub fn s() -> i32 { 9 }\n").unwrap();
        std::fs::write(wt.path.join("src/untracked.rs"), "pub fn u() {}\n").unwrap();

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Bounded response keeps small.rs inline, reports ignored_paths, and omits huge files.
        let (code, bounded_body) =
            http_get(addr, &format!("/api/messages/{}/diff?max_bytes=2000", msg.id)).await;
        assert_eq!(code, 200);
        let bounded: Value = serde_json::from_str(&bounded_body).unwrap();
        assert_eq!(bounded["truncated"], true);
        assert_eq!(bounded["total_bytes"], full_blob.len());
        assert_eq!(bounded["ignored_paths"], serde_json::json!(["runs/exp1/huge.log"]));
        let inline_diff = bounded["unified_diff"].as_str().unwrap();
        assert!(inline_diff.contains("src/small.rs"));
        assert!(!inline_diff.contains("runs/exp1/huge.log"));
        assert!(!inline_diff.contains("src/big.rs"));

        // 2. Per-file fetch retrieves big.rs cleanly.
        let (code, file_body) = http_get(
            addr,
            &format!("/api/messages/{}/diff?path=src/big.rs", msg.id),
        )
        .await;
        assert_eq!(code, 200);
        let file_json: Value = serde_json::from_str(&file_body).unwrap();
        assert_eq!(file_json["truncated"], false);
        assert!(file_json["unified_diff"].as_str().unwrap().contains("src/big.rs"));

        // 3. Per-file fetch with max_bytes caps the single file diff.
        let (code, capped_body) = http_get(
            addr,
            &format!(
                "/api/messages/{}/diff?path=runs/exp1/huge.log&max_bytes=512",
                msg.id
            ),
        )
        .await;
        assert_eq!(code, 200);
        let capped_json: Value = serde_json::from_str(&capped_body).unwrap();
        assert_eq!(capped_json["truncated"], true);
        assert!(capped_json["unified_diff"].as_str().unwrap().len() <= 512);

        // 4. Full=true returns entire diff blob.
        let (code, full_body) =
            http_get(addr, &format!("/api/messages/{}/diff?full=true", msg.id)).await;
        assert_eq!(code, 200);
        let full_json: Value = serde_json::from_str(&full_body).unwrap();
        assert_eq!(full_json["truncated"], false);
        assert_eq!(full_json["unified_diff"].as_str().unwrap().len(), full_blob.len());

        // 5. Worktree per-file diff endpoint serves modified and untracked files.
        let (code, wt_mod_body) = http_get(
            addr,
            "/api/worktrees/thread-main/diff?path=src/small.rs",
        )
        .await;
        assert_eq!(code, 200);
        let wt_mod: Value = serde_json::from_str(&wt_mod_body).unwrap();
        assert!(wt_mod["unified_diff"].as_str().unwrap().contains("9"));

        let (code, wt_new_body) = http_get(
            addr,
            "/api/worktrees/thread-main/diff?path=src/untracked.rs",
        )
        .await;
        assert_eq!(code, 200);
        let wt_new: Value = serde_json::from_str(&wt_new_body).unwrap();
        assert!(wt_new["unified_diff"].as_str().unwrap().contains("pub fn u()"));

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn turn_dispatch_ignores_gitignored_runs_directory_from_uncommitted_repo_gitignore() {
        let root = std::env::temp_dir().join(format!("args0-dispatch-runs-ign-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(repo.join("src")).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        // Write `runs/` to repo/.gitignore uncommitted.
        std::fs::write(repo.join(".gitignore"), "runs/\n").unwrap();

        let agent_script = root.join("mock_agent.py");
        std::fs::write(
            &agent_script,
            r#"import json, os, sys

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
        sys.stdout.flush()
    elif m == "session/new":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"s1"}}) + "\n")
        sys.stdout.flush()
    elif m == "session/prompt":
        os.makedirs(os.path.join(os.getcwd(), "runs/exp1"), exist_ok=True)
        with open(os.path.join(os.getcwd(), "runs/exp1/events.jsonl"), "w") as f:
            f.write('{"step":1}\n')
        with open(os.path.join(os.getcwd(), "src/lib.rs"), "w") as f:
            f.write("pub fn v() -> i32 { 7 }\n")
        sys.stdout.write(json.dumps({
            "jsonrpc":"2.0","method":"session/update",
            "params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Updated lib.rs"}}}
        }) + "\n")
        sys.stdout.flush()
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}}) + "\n")
        sys.stdout.flush()
"#,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.acp.agy = AcpCommandSpec {
            program: "python3".into(),
            args: vec![agent_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.roles = vec![Role {
            name: "Proposer".into(),
            provider: AcpProvider::Agy,
            model: None,
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: RoleClass::Worker,
            default_mode: SessionMode::Fresh,
            git_policy: GitPolicy::ReviewGated,
            worktree_scope: None,
            default_lease: None,
            kernel_access: false,
            want_verdict: false,
            verdict_schema: None,
            can_record: false,
            can_search_records: false,
            can_delegate: false,
            auto_approve_permissions: Some(true),
            runner_node: None,
            standing_discipline: "Be concise.".into(),
            packs: Vec::new(),
            tool_isolation: None,
            models: Vec::new(),
            review_strategy: None,
            routing: args0_core::models::RoleRoutingPolicy::default(),
        }];

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let mut state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        state.agents_dir = root.join("agents");

        let inv = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Proposer"),
                "@Proposer run",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let role = state.config_snapshot().roles[0].clone();
        let res_msg = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv.id,
            role,
            "@Proposer run".into(),
            vec![],
            None,
            None,
        )
        .await
        .unwrap();

        assert!(res_msg.diff_blob.is_some());
        let diff_files = res_msg.meta["diff_files"].as_array().unwrap();
        assert_eq!(diff_files.len(), 1);
        assert_eq!(diff_files[0]["path"], "src/lib.rs");

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (code, body) =
            http_get(addr, &format!("/api/messages/{}/diff", res_msg.id)).await;
        assert_eq!(code, 200);
        let diff_json: Value = serde_json::from_str(&body).unwrap();
        let ud = diff_json["unified_diff"].as_str().unwrap();
        assert!(ud.contains("src/lib.rs"));
        assert!(!ud.contains("runs/exp1/events.jsonl"));

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn profile_api_always_on_context_and_dev_mcp_gating() {
        let root = std::env::temp_dir().join(format!("args0-profile-m6-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(repo.join("web")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        std::fs::write(repo.join("web/package.json"), "{}").unwrap();
        std::fs::write(repo.join("AGENTS.md"), "# Agent Rules\nAlways run cargo test.\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("AGENTS.md", repo.join("CLAUDE.md")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn x() {}\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let cfg = ProjectConfig::load_or_default(&repo).unwrap();
        assert_eq!(cfg.profile, None);
        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Unset profile returns profile: null and detected stacks.
        let (code, body) = http_get(addr, "/api/project/profile").await;
        assert_eq!(code, 200);
        let prof_json: Value = serde_json::from_str(&body).unwrap();
        assert!(prof_json["profile"].is_null());
        assert_eq!(prof_json["config_exists"], false);
        assert!(prof_json["detected_stacks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap_or("").contains("Rust")));

        // 2. Selecting dev profile persists config, defaults to @Coder, disables kernel & artifacts, and renames empty main thread.
        let (code, post_body) = http_request(
            addr,
            "POST",
            "/api/project/profile",
            Some(r#"{"profile":"dev"}"#),
        )
        .await;
        assert_eq!(code, 200);
        let post_json: Value = serde_json::from_str(&post_body).unwrap();
        assert_eq!(post_json["profile"], "dev");
        assert_eq!(post_json["config_exists"], true);
        assert_eq!(post_json["kernel_enabled"], false);
        assert_eq!(post_json["artifacts_enabled"], false);

        let saved_cfg = state.config_snapshot();
        assert_eq!(saved_cfg.default_role, "Coder");
        assert_eq!(saved_cfg.verify_role.as_deref(), Some("Reviewer"));
        assert!(!saved_cfg.kernel.enabled);
        assert!(!saved_cfg.artifacts.enabled);
        assert!(saved_cfg.allowed_paths.is_empty());

        let main_conv = state.store.get_conversation("main").unwrap().unwrap();
        assert_eq!(main_conv.title, "Main Thread");

        // 3. apply_defaults=false preserves custom roles when switching profile.
        let (code, _) = http_request(
            addr,
            "POST",
            "/api/project/profile",
            Some(r#"{"profile":"research","apply_defaults":false}"#),
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(state.config_snapshot().default_role, "Coder");
        assert_eq!(
            state.config_snapshot().profile,
            Some(WorkspaceProfile::Research)
        );

        // 4. Always-on AGENTS.md / CLAUDE.md loading with symlink deduplication.
        let mem = dispatch::load_project_memory(None, &repo, &[]).unwrap();
        assert!(mem.contains("### AGENTS.md"));
        assert!(mem.contains("Always run cargo test."));
        #[cfg(unix)]
        assert!(!mem.contains("### CLAUDE.md"));

        // 5. MCP tool list omits kernel_* and artifact_* when disabled in dev profile.
        let dev_cfg = ProjectConfig::default_for_profile(&repo, WorkspaceProfile::Dev);
        let coder = &dev_cfg.roles[0];
        let tools = mcp::list_tools_for_role(coder, dev_cfg.kernel.enabled, dev_cfg.artifacts.enabled);
        let tool_names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(!tool_names.iter().any(|n| n.starts_with("kernel_")));
        assert!(!tool_names.iter().any(|n| n.starts_with("artifact_")));
        assert!(tool_names.contains(&"ask_user"));
        assert!(tool_names.contains(&"ledger_search"));

        // 6. Worktree status treats code-review Approve verdict as passing (has_confirmed_verdict = true).
        let wt = state
            .worktrees
            .prepare_worktree("thread-main", &args0_core::models::GitPolicy::ReviewGated)
            .await
            .unwrap();
        let mut diff_meta = HashMap::new();
        diff_meta.insert("worktree".into(), Value::String(wt.slug.clone()));
        let diff_msg = state
            .store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "Implemented fix",
                &[],
                None,
                Some("fakeblob"),
                None,
                &diff_meta,
            )
            .unwrap();
        let approve_verdict = args0_core::models::Verdict {
            verdict: args0_core::models::VerdictKind::Approve,
            schema: Some(args0_core::models::VerdictSchema::CodeReview),
            null_test: String::new(),
            null_result: String::new(),
            evidence: String::new(),
            reasoning: String::new(),
            summary: "Looks solid".into(),
            checks_run: vec![],
            findings: vec![],
            risks: String::new(),
        };
        state
            .store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Reviewer"),
                "Approved",
                &[diff_msg.id],
                Some(&approve_verdict),
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();

        let (code, wt_body) = http_get(addr, "/api/worktrees/thread-main/status").await;
        assert_eq!(code, 200);
        let wt_json: Value = serde_json::from_str(&wt_body).unwrap();
        assert_eq!(wt_json["has_confirmed_verdict"], true);

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }


    async fn wait_checks_idle(
        addr: std::net::SocketAddr,
        slug: &str,
        token: &str,
    ) -> Value {
        for _ in 0..200 {
            let (code, body) =
                http_get_auth(addr, &format!("/api/worktrees/{slug}/checks"), token).await;
            assert_eq!(code, 200, "{body}");
            let view: Value = serde_json::from_str(&body).unwrap();
            if view["summary"]["running"].as_u64() == Some(0) {
                return view;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("checks never became idle for {slug}");
    }

    fn check_entry<'a>(view: &'a Value, name: &str) -> &'a Value {
        view["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["spec"]["name"] == name)
            .unwrap_or_else(|| panic!("check {name} missing in {view}"))
    }

    #[tokio::test]
    async fn m7_checks_run_stream_track_staleness_timeout_cancel_and_mcp_tools() {
        use args0_core::checks::{CheckSpec, CheckStatus};

        let root = std::env::temp_dir().join(format!("args0-m7-checks-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("README.md"), "# m7\n").unwrap();
        std::fs::write(repo.join("sub/keep.txt"), "x\n").unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-m", "init"],
        );

        let mut env_check = CheckSpec::new("env", "echo \"name=$ARGS0_CHECK wt=$ARGS0_WORKTREE foo=$FOO pwd=$(basename \"$PWD\")\"");
        env_check.env.insert("FOO".into(), "${WORKTREE_SLUG}-bar".into());
        env_check.cwd = Some("sub".into());
        env_check.required = false;
        let mut slow = CheckSpec::new("slow", "sleep 30");
        slow.timeout_secs = Some(1);
        let mut hang = CheckSpec::new("hang", "sleep 30");
        hang.timeout_secs = Some(120);
        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.checks = vec![
            CheckSpec::new("ok", "printf '\\033[32mhello\\033[0m\\n'; echo err-line 1>&2"),
            CheckSpec::new("fail", "echo boom; exit 3"),
            env_check,
            slow,
            hang,
            CheckSpec::new("writer", "echo generated > generated.txt"),
            CheckSpec::new("bg", "sleep 30 & echo started"),
        ];

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        let token = state.api_token().to_string();
        let wt = state
            .worktrees
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let mut events = state.tx.subscribe();

        // 1. Fresh worktree: every check never-run, not ready.
        let view = wait_checks_idle(addr, "thread-main", &token).await;
        assert_eq!(view["summary"]["never_run"], 7);
        assert_eq!(view["summary"]["ready"], false);
        assert!(view["tree_sha"].as_str().is_some());

        // 2. Unknown check / unknown worktree are rejected.
        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &token,
            Some(r#"{"names":["nope"]}"#),
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("unknown check `nope`"));
        let (code, _) = http_request_auth(addr, "POST", "/api/worktrees/thread-ghost/checks/run", &token, Some("{}")).await;
        assert_eq!(code, 404);

        // 3. Run ok + fail + env sequentially; results persist with exit codes.
        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &token,
            Some(r#"{"names":["ok","fail","env"]}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let queued: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(queued["runs"].as_array().unwrap().len(), 3);
        let ok_id = queued["runs"][0]["id"].as_str().unwrap().to_string();
        let view = wait_checks_idle(addr, "thread-main", &token).await;
        let ok = check_entry(&view, "ok");
        assert_eq!(ok["state"], "passed");
        assert_eq!(ok["latest"]["exit_code"], 0);
        assert_eq!(ok["latest"]["tree_sha"], view["tree_sha"]);
        let fail = check_entry(&view, "fail");
        assert_eq!(fail["state"], "failed");
        assert_eq!(fail["latest"]["exit_code"], 3);
        assert_eq!(check_entry(&view, "env")["state"], "passed");
        assert_eq!(view["summary"]["ready"], false);
        let blocking: Vec<&str> = view["summary"]["blocking"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(blocking.contains(&"fail"));
        assert!(!blocking.contains(&"ok"));
        assert!(!blocking.contains(&"env"), "optional checks never block");

        let (code, body) = http_get_auth(addr, &format!("/api/checks/runs/{ok_id}"), &token).await;
        assert_eq!(code, 200);
        let ok_run: Value = serde_json::from_str(&body).unwrap();
        let out = ok_run["output"].as_str().unwrap();
        assert!(out.contains("hello") && out.contains("err-line"), "{out}");
        assert!(!out.contains('\u{1b}'), "ANSI must be stripped: {out:?}");
        let env_run = state
            .store
            .get_check_run(check_entry(&view, "env")["latest"]["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert!(
            env_run.output.contains("name=env wt=thread-main foo=thread-main-bar pwd=sub"),
            "{}",
            env_run.output
        );

        // Live log + status events were broadcast.
        let mut saw_log = false;
        let mut saw_finished = false;
        while let Ok(raw) = events.try_recv() {
            let ev: Value = serde_json::from_str(&raw).unwrap();
            if ev["type"] == "check_log" && ev["run_id"] == ok_id.as_str() {
                saw_log |= ev["lines"].as_array().unwrap().iter().any(|l| l.as_str().is_some_and(|s| s.contains("hello")));
            }
            if ev["type"] == "check_updated" && ev["run"]["id"] == ok_id.as_str() && ev["run"]["status"] == "passed" {
                assert_eq!(ev["run"]["output"], "", "broadcasts omit full output");
                saw_finished = true;
            }
        }
        assert!(saw_log && saw_finished);

        // 4. Editing the worktree makes prior results stale.
        std::fs::write(wt.path.join("README.md"), "# m7 changed\n").unwrap();
        let view = wait_checks_idle(addr, "thread-main", &token).await;
        assert_eq!(check_entry(&view, "ok")["state"], "stale");
        assert_eq!(check_entry(&view, "ok")["stale"], true);
        assert!(view["summary"]["stale"].as_u64().unwrap() >= 2);

        // 5. A check that mutates the tree while running can't attest to it.
        let (code, _) = http_request_auth(addr, "POST", "/api/worktrees/thread-main/checks/run", &token, Some(r#"{"names":["writer"]}"#)).await;
        assert_eq!(code, 200);
        let view = wait_checks_idle(addr, "thread-main", &token).await;
        let writer = check_entry(&view, "writer");
        assert_eq!(writer["latest"]["status"], "passed");
        assert_eq!(writer["state"], "stale");
        assert!(writer["latest"]["tree_sha"].is_null());
        std::fs::remove_file(wt.path.join("generated.txt")).unwrap();

        // 6. Timeout kills the process quickly.
        let started = std::time::Instant::now();
        let (code, _) = http_request_auth(addr, "POST", "/api/worktrees/thread-main/checks/run", &token, Some(r#"{"names":["slow"]}"#)).await;
        assert_eq!(code, 200);
        let view = wait_checks_idle(addr, "thread-main", &token).await;
        assert_eq!(check_entry(&view, "slow")["latest"]["status"], "timed-out");
        assert!(started.elapsed() < std::time::Duration::from_secs(15));

        // 6b. Background processes left by a check are reaped (they'd otherwise hold the
        // output pipe open until the drain timeout and keep running).
        let started = std::time::Instant::now();
        let (code, _) = http_request_auth(addr, "POST", "/api/worktrees/thread-main/checks/run", &token, Some(r#"{"names":["bg"]}"#)).await;
        assert_eq!(code, 200);
        let view = wait_checks_idle(addr, "thread-main", &token).await;
        assert_eq!(check_entry(&view, "bg")["latest"]["status"], "passed");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(2500),
            "background job delayed completion: {:?}",
            started.elapsed()
        );

        // 7. Cancel a running check; duplicate enqueue reuses the active run.
        let (_, body) = http_request_auth(addr, "POST", "/api/worktrees/thread-main/checks/run", &token, Some(r#"{"names":["hang"]}"#)).await;
        let hang_id = serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"].as_str().unwrap().to_string();
        let (_, body) = http_request_auth(addr, "POST", "/api/worktrees/thread-main/checks/run", &token, Some(r#"{"names":["hang"]}"#)).await;
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"], hang_id.as_str());
        for _ in 0..100 {
            if state.checks.live_run(&hang_id).is_some_and(|r| r.status == CheckStatus::Running) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let (code, _) = http_request_auth(addr, "POST", &format!("/api/checks/runs/{hang_id}/cancel"), &token, None).await;
        assert_eq!(code, 202);
        let view = wait_checks_idle(addr, "thread-main", &token).await;
        assert_eq!(check_entry(&view, "hang")["latest"]["status"], "cancelled");
        let (code, _) = http_request_auth(addr, "POST", &format!("/api/checks/runs/{hang_id}/cancel"), &token, None).await;
        assert_eq!(code, 404);

        let (code, body) = http_get_auth(addr, "/api/worktrees/thread-main/checks/history?name=ok", &token).await;
        assert_eq!(code, 200);
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["runs"].as_array().unwrap().len(), 1);

        // 8. MCP check_list / check_run inside the turn's worktree.
        let role = state.config_snapshot().roles[0].clone();
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let turn = mcp::McpTurnContext {
            run_id: "run-m7".into(),
            invocation_id: 1,
            worktree_slug: "thread-main".into(),
            worktree_path: wt.path.clone(),
            target_node: "local".into(),
            provenance: Default::default(),
            cancel_rx,
            git_policy: args0_core::models::GitPolicy::ReviewGated,
            binding_id: None,
            conversation_incarnation: None,
        };
        let listed = mcp::execute_hub_tool(&state, &role, "main", false, false, &turn, "check_list", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(listed["checks"].as_array().unwrap().len(), 7);
        let ran = mcp::execute_hub_tool(
            &state, &role, "main", false, false, &turn, "check_run",
            serde_json::json!({"names": ["ok", "fail"]}),
        )
        .await
        .unwrap();
        assert_eq!(ran["all_passed"], false);
        assert_eq!(ran["results"][0]["status"], "passed");
        assert_eq!(ran["results"][1]["status"], "failed");
        assert!(ran["results"][1]["output_tail"].as_str().unwrap().contains("boom"));
        let latest = state.store.latest_check_runs("thread-main").unwrap();
        assert_eq!(latest.iter().find(|r| r.name == "ok").unwrap().triggered_by, format!("@{}", role.name));
        let err = mcp::execute_hub_tool(
            &state, &role, "main", false, false, &turn, "check_run",
            serde_json::json!({"names": ["missing"]}),
        )
        .await
        .unwrap_err();
        assert!(err.contains("unknown check"));
        let remote_turn = mcp::McpTurnContext { target_node: "gpu-box".into(), ..turn.clone() };
        assert!(mcp::execute_hub_tool(&state, &role, "main", false, false, &remote_turn, "check_list", serde_json::json!({}))
            .await
            .unwrap_err()
            .contains("remote runner"));
        let tool_names: Vec<String> = mcp::check_tool_specs()
            .iter()
            .filter_map(|t| t["name"].as_str().map(String::from))
            .collect();
        assert_eq!(tool_names, vec!["check_list", "check_run"]);

        // 9. Config API validates and persists [[checks]].
        let (code, body) = http_request_auth(
            addr,
            "PUT",
            "/api/checks",
            &token,
            Some(r#"{"checks":[{"name":"a","cmd":"true"},{"name":"A","cmd":"false"}]}"#),
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("duplicate"));
        let (code, _) = http_request_auth(
            addr,
            "PUT",
            "/api/checks",
            &token,
            Some(r#"{"checks":[{"name":"lint","cmd":"true","required":false}]}"#),
        )
        .await;
        assert_eq!(code, 200);
        let saved = ProjectConfig::load_or_default(&repo).unwrap();
        assert_eq!(saved.checks.len(), 1);
        assert!(!saved.checks[0].required);

        // 10. Deleting the worktree drops its check history.
        let (code, _) = http_request(addr, "DELETE", "/api/worktrees/thread-main?force=true", None).await;
        assert_eq!(code, 204);
        assert!(state.store.latest_check_runs("thread-main").unwrap().is_empty());

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }


    async fn wait_run_status(state: &AppState, run_id: &str, want: args0_core::checks::CheckStatus) {
        for _ in 0..250 {
            if state.checks.live_run(run_id).is_some_and(|r| r.status == want)
                || state
                    .store
                    .get_check_run(run_id)
                    .ok()
                    .flatten()
                    .is_some_and(|r| r.status == want)
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("run {run_id} never reached {want:?}");
    }

    #[tokio::test]
    async fn m10_check_run_detaches_and_delivers_results_as_follow_up() {
        use args0_core::checks::{CheckSpec, CheckStatus};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let root = std::env::temp_dir().join(format!("args0-m10-detach-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("README.md"), "# detach\n").unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-m", "init"],
        );
        let mut hang = CheckSpec::new("hang", "sleep 30");
        hang.timeout_secs = Some(120);
        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.checks = vec![CheckSpec::new("slow", "sleep 2; echo slow-done"), hang];
        assert_eq!(cfg.optimizer.session.check_detach_after_secs, 240);
        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        let wt = state
            .worktrees
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();

        let delivered: Arc<Mutex<Vec<checks::CheckFollowup>>> = Arc::default();
        {
            let sink = Arc::clone(&delivered);
            *state.checks.followup_hook.lock().unwrap() =
                Some(Box::new(move |f: &checks::CheckFollowup| sink.lock().unwrap().push(f.clone())));
        }
        let role = state.config_snapshot().roles[0].clone();
        let mk_turn = |rx: tokio::sync::watch::Receiver<bool>| mcp::McpTurnContext {
            run_id: "run-detach".into(),
            invocation_id: 1,
            worktree_slug: "thread-main".into(),
            worktree_path: wt.path.clone(),
            target_node: "local".into(),
            provenance: Default::default(),
            cancel_rx: rx,
            git_policy: GitPolicy::ReviewGated,
            binding_id: Some("bind-fast".into()),
            conversation_incarnation: None,
        };
        let wait_delivered = |n: usize| {
            let delivered = Arc::clone(&delivered);
            async move {
                for _ in 0..250 {
                    if delivered.lock().unwrap().len() >= n {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                panic!("expected {n} follow-ups, got {:?}", delivered.lock().unwrap());
            }
        };

        // 1. The deadline detaches: the call returns while the run keeps going, and the
        // results are delivered exactly once to the same role and binding.
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let turn = mk_turn(cancel_rx);
        let started = std::time::Instant::now();
        let res = mcp::execute_hub_tool(&state, &role, "conv-a", false, false, &turn, "check_run", serde_json::json!({"names": ["slow"], "max_wait_secs": 1}))
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_millis(1900), "must detach at the deadline");
        assert_eq!(res["detached"], true, "{res}");
        assert!(res["note"].as_str().unwrap().contains("End your turn"));
        let slow_id = res["runs"][0]["run_id"].as_str().unwrap().to_string();
        assert!(matches!(res["runs"][0]["status"].as_str(), Some("running" | "queued")), "{res}");
        assert!(state.checks.live_run(&slow_id).is_some_and(|r| r.status.is_active()), "detach must not cancel the run");
        wait_run_status(&state, &slow_id, CheckStatus::Passed).await;
        wait_delivered(1).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        {
            let got = delivered.lock().unwrap();
            assert_eq!(got.len(), 1, "{got:?}");
            assert_eq!(got[0].conversation_id, "conv-a");
            assert_eq!(got[0].role, role.name);
            assert_eq!(got[0].binding_id.as_deref(), Some("bind-fast"));
            assert!(got[0].content.starts_with(checks::CHECK_FOLLOWUP_HEADER), "{}", got[0].content);
            assert!(got[0].content.contains("all passed"), "{}", got[0].content);
            assert!(got[0].content.contains(&slow_id));
        }

        // 2. wait:false also gets a follow-up...
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let turn = mk_turn(cancel_rx);
        let queued = mcp::execute_hub_tool(&state, &role, "conv-a", false, false, &turn, "check_run", serde_json::json!({"names": ["slow"], "wait": false}))
            .await
            .unwrap();
        let queued_id = queued["queued"][0]["run_id"].as_str().unwrap().to_string();
        wait_run_status(&state, &queued_id, CheckStatus::Passed).await;
        wait_delivered(2).await;
        assert!(delivered.lock().unwrap()[1].content.contains(&queued_id));

        // ...unless the same role already got those results from a later waiting call.
        let queued = mcp::execute_hub_tool(&state, &role, "conv-a", false, false, &turn, "check_run", serde_json::json!({"names": ["slow"], "wait": false}))
            .await
            .unwrap();
        let queued_id = queued["queued"][0]["run_id"].as_str().unwrap().to_string();
        let waited = mcp::execute_hub_tool(&state, &role, "conv-a", false, false, &turn, "check_run", serde_json::json!({"names": ["slow"]}))
            .await
            .unwrap();
        assert_eq!(waited["all_passed"], true, "{waited}");
        assert_eq!(waited["results"][0]["run_id"], queued_id.as_str(), "waiting call reuses the active run");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(delivered.lock().unwrap().len(), 2, "already-delivered results must not be re-sent");

        // 3. Explicit turn cancellation after a detach cancels owned runs and sends nothing.
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let turn = mk_turn(cancel_rx);
        let res = mcp::execute_hub_tool(&state, &role, "conv-a", false, false, &turn, "check_run", serde_json::json!({"names": ["hang"], "max_wait_secs": 0}))
            .await
            .unwrap();
        assert_eq!(res["detached"], true, "{res}");
        let hang_id = res["runs"][0]["run_id"].as_str().unwrap().to_string();
        wait_run_status(&state, &hang_id, CheckStatus::Running).await;
        cancel_tx.send(true).unwrap();
        wait_run_status(&state, &hang_id, CheckStatus::Cancelled).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(delivered.lock().unwrap().len(), 2, "cancelled turns get no follow-up");

        // 4. check_detach_after_secs = 0 keeps the old behaviour: waits to completion despite
        // max_wait_secs, and wait:false gets no follow-up.
        state.config.write().unwrap().optimizer.session.check_detach_after_secs = 0;
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let turn = mk_turn(cancel_rx);
        let res = mcp::execute_hub_tool(&state, &role, "conv-a", false, false, &turn, "check_run", serde_json::json!({"names": ["slow"], "max_wait_secs": 0}))
            .await
            .unwrap();
        assert!(res.get("detached").is_none(), "{res}");
        assert_eq!(res["all_passed"], true, "{res}");
        let queued = mcp::execute_hub_tool(&state, &role, "conv-a", false, false, &turn, "check_run", serde_json::json!({"names": ["slow"], "wait": false}))
            .await
            .unwrap();
        let queued_id = queued["queued"][0]["run_id"].as_str().unwrap().to_string();
        wait_run_status(&state, &queued_id, CheckStatus::Passed).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(delivered.lock().unwrap().len(), 2, "disabled detach sends no follow-ups");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn job_run_is_permission_gated_detached_and_reports_results() {
        use args0_acp::client::PermissionDecision;
        use args0_core::checks::CheckStatus;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let root = std::env::temp_dir().join(format!("args0-jobs-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("README.md"), "# jobs\n").unwrap();
        std::fs::write(repo.join("sub/.keep"), "").unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-m", "init"],
        );
        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.acp.auto_approve_permissions = false;
        // A configured check must keep its own queue: a running job must not block it.
        cfg.checks = vec![args0_core::checks::CheckSpec::new("quick", "true")];
        let store = Store::open(data.join("state.db")).unwrap();
        let conv_j = store.create_conversation(Some("conv-j"), "Conv J").unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        let wt = state
            .worktrees
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();

        let delivered: Arc<Mutex<Vec<checks::CheckFollowup>>> = Arc::default();
        {
            let sink = Arc::clone(&delivered);
            *state.checks.followup_hook.lock().unwrap() =
                Some(Box::new(move |f: &checks::CheckFollowup| sink.lock().unwrap().push(f.clone())));
        }
        let roles = state.config_snapshot().roles.clone();
        let mut coder = roles
            .iter()
            .find(|r| r.role_class != args0_core::models::RoleClass::Reviewer)
            .unwrap()
            .clone();
        coder.auto_approve_permissions = Some(true);
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let turn = mcp::McpTurnContext {
            run_id: "run-job".into(),
            invocation_id: 1,
            worktree_slug: "thread-main".into(),
            worktree_path: wt.path.clone(),
            target_node: "local".into(),
            provenance: Default::default(),
            cancel_rx,
            git_policy: GitPolicy::ReviewGated,
            binding_id: Some("bind-1".into()),
            conversation_incarnation: Some(conv_j.incarnation.clone()),
        };
        let call = |role: &args0_core::models::Role, tool: &'static str, args: serde_json::Value| {
            let state = state.clone();
            let role = role.clone();
            let turn = turn.clone();
            async move {
                mcp::execute_hub_tool(&state, &role, "conv-j", false, false, &turn, tool, args).await
            }
        };

        // Reviewers can't see or call job tools.
        if let Some(reviewer) = roles
            .iter()
            .find(|r| r.role_class == args0_core::models::RoleClass::Reviewer)
        {
            assert!(!mcp::is_tool_allowed_for_role(reviewer, false, false, "job_run"));
            assert!(call(reviewer, "job_run", serde_json::json!({"cmd": "true"})).await.is_err());
        }
        assert!(mcp::list_tools_for_role(&coder, false, false)
            .iter()
            .any(|t| t["name"] == "job_run"));

        // 1. Auto-approved role: returns immediately; runs concurrently with checks; the
        // result arrives once as a job follow-up; the restart record is cleaned up.
        let started = std::time::Instant::now();
        let res = call(
            &coder,
            "job_run",
            serde_json::json!({"cmd": "sleep 2; echo job-done-$MARK; pwd", "name": "train", "cwd": "sub", "env": {"MARK": "xyz"}}),
        )
        .await
        .unwrap();
        assert!(started.elapsed() < Duration::from_millis(1000), "job_run must not wait");
        let job_id = res["job_id"].as_str().unwrap().to_string();
        assert_eq!(res["name"], "job:train");
        assert_eq!(res["timeout_secs"], 6 * 60 * 60);
        let listed = call(&coder, "job_status", serde_json::json!({})).await.unwrap();
        assert!(listed["jobs"].as_array().unwrap().iter().any(|j| j["run_id"] == job_id.as_str()), "{listed}");
        let quick = call(&coder, "check_run", serde_json::json!({"names": ["quick"]})).await.unwrap();
        assert_eq!(quick["all_passed"], true, "checks must not queue behind a running job: {quick}");
        wait_run_status(&state, &job_id, CheckStatus::Passed).await;
        for _ in 0..250 {
            if !delivered.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        {
            let got = delivered.lock().unwrap();
            assert_eq!(got.len(), 1, "{got:?}");
            assert!(got[0].content.starts_with(checks::JOB_FOLLOWUP_HEADER), "{}", got[0].content);
            assert!(got[0].content.contains(&job_id));
            assert_eq!(got[0].binding_id.as_deref(), Some("bind-1"));
            // Readable Markdown, not a JSON dump; small output is inlined whole.
            assert!(got[0].content.contains("1 job finished — all passed"), "{}", got[0].content);
            assert!(got[0].content.contains("### `job:train` — passed"), "{}", got[0].content);
            assert!(got[0].content.contains("job-done-xyz") && !got[0].content.contains("full log"), "{}", got[0].content);
            assert!(!got[0].content.contains("{\""), "no raw JSON: {}", got[0].content);
        }
        let logs = call(&coder, "job_logs", serde_json::json!({"id": job_id})).await.unwrap();
        let out = logs["output"].as_str().unwrap();
        assert!(out.contains("job-done-xyz") && out.contains("/sub"), "{logs}");
        assert!(state.store.take_job_followups().unwrap().is_empty(), "delivered jobs drop their restart record");
        // 1b. Output too big to inline: the follow-up carries an excerpt plus the path of the
        // complete log on disk (including lines the bounded in-memory log dropped).
        let res = call(&coder, "job_run", serde_json::json!({"cmd": "seq 1 30000; exit 3", "name": "big"}))
            .await
            .unwrap();
        let big_id = res["job_id"].as_str().unwrap().to_string();
        wait_run_status(&state, &big_id, CheckStatus::Failed).await;
        for _ in 0..250 {
            if delivered.lock().unwrap().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let big_run = checks::get_run(&state, &big_id).unwrap();
        assert!(big_run.output_truncated);
        assert!(!big_run.output.contains("\n15000\n"), "bounded log drops the middle");
        let path = checks::full_log_path(&state, &big_run).expect("full log kept");
        let full = std::fs::read_to_string(&path).unwrap();
        assert!(full.starts_with("$ seq 1 30000") && full.contains("\n15000\n") && full.contains("\n30000\n"));
        {
            let got = delivered.lock().unwrap();
            assert_eq!(got.len(), 2, "{got:?}");
            let msg = &got[1].content;
            assert!(msg.contains("NOT all passed (1 failed)") && msg.contains("failed (exit 3)"), "{msg}");
            assert!(msg.contains(&path.display().to_string()), "{msg}");
            assert!(msg.len() < 10_000, "excerpt stays bounded: {}", msg.len());
        }
        let logs = call(&coder, "job_logs", serde_json::json!({"id": big_id})).await.unwrap();
        assert_eq!(logs["full_log"], path.display().to_string());
        // Small outputs keep no file.
        let small = checks::get_run(&state, &job_id).unwrap();
        assert!(checks::full_log_path(&state, &small).is_none());
        // The UI's background view lists recent jobs with their originating turn reference.
        let bg = checks::background_view(&state, "thread-main");
        let big_recent = bg.recent_jobs.iter().find(|r| r.id == big_id).expect("big job in recent_jobs");
        assert!(big_recent.source_run_id.is_some(), "job records originating turn run_id");
        assert!(bg.active.is_empty() && bg.pending.is_empty());

        // Jobs never show up as configured checks or affect readiness.
        let view = checks::worktree_checks_view(&state, "thread-main", &wt.path).await;
        assert!(view.checks.iter().all(|c| !args0_core::checks::is_job_run_name(&c.spec.name)));

        // 2. Bad input is rejected before any prompt.
        assert!(call(&coder, "job_run", serde_json::json!({"cmd": "  "})).await.is_err());
        assert!(call(&coder, "job_run", serde_json::json!({"cmd": "true", "cwd": "../x"})).await.is_err());
        assert!(call(&coder, "job_run", serde_json::json!({"cmd": "true", "name": "bad name"})).await.is_err());

        // 3. Non-auto-approving role: job_run returns at once with `awaiting_approval`; the
        // prompt outlives the call. Rejection reports back; approval starts the job under the
        // same id; job_cancel withdraws a pending prompt; the args0 timeout expires it.
        let mut asker = coder.clone();
        asker.auto_approve_permissions = None; // falls back to acp default (false)
        let take_prompt = |st: AppState| async move {
            for _ in 0..250 {
                let entry = {
                    let mut perms = st.pending_permissions.lock().unwrap();
                    let key = perms.keys().next().cloned();
                    key.and_then(|k| perms.remove(&k))
                };
                if let Some(entry) = entry {
                    return entry;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("no permission request was raised");
        };
        let wait_followups = |n: usize| {
            let delivered = Arc::clone(&delivered);
            async move {
                for _ in 0..250 {
                    if delivered.lock().unwrap().len() >= n {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                panic!("expected {n} follow-ups, got {:?}", delivered.lock().unwrap());
            }
        };

        // 3a. Reject.
        let base = delivered.lock().unwrap().len();
        let started = std::time::Instant::now();
        let res = call(&asker, "job_run", serde_json::json!({"cmd": "sleep 30", "name": "nope"})).await.unwrap();
        assert!(started.elapsed() < Duration::from_millis(1000), "approval must not block the turn");
        assert_eq!(res["status"], "awaiting_approval", "{res}");
        let pending_id = res["job_id"].as_str().unwrap().to_string();
        let st = call(&asker, "job_status", serde_json::json!({"id": pending_id})).await.unwrap();
        assert_eq!(st["status"], "awaiting_approval", "{st}");
        let pending_bg = checks::background_view(&state, "thread-main");
        let pending_entry = pending_bg
            .pending
            .iter()
            .find(|p| p["run_id"] == pending_id)
            .expect("pending job in background_view");
        assert_eq!(pending_entry["triggered_by"], format!("@{}", asker.name));
        assert!(pending_entry["source_run_id"].as_str().is_some());
        let entry = take_prompt(state.clone()).await;
        assert_eq!(entry.view.tool_call["kind"], "execute");
        assert!(entry.view.tool_call["title"].as_str().unwrap().contains("sleep 30"));
        let _ = entry.tx.send(PermissionDecision::Selected { option_id: "reject_once".into() });
        wait_followups(base + 1).await;
        {
            let got = delivered.lock().unwrap();
            let last = got.last().unwrap();
            assert!(last.content.starts_with(checks::JOB_FOLLOWUP_HEADER));
            assert!(last.content.contains("not approved") && last.content.contains(&pending_id), "{}", last.content);
        }
        assert!(checks::get_run(&state, &pending_id).is_none(), "rejected jobs never run");

        // 3b. Approve: the job starts under the announced id and can be cancelled.
        let res = call(&asker, "job_run", serde_json::json!({"cmd": "sleep 30"})).await.unwrap();
        let id = res["job_id"].as_str().unwrap().to_string();
        let entry = take_prompt(state.clone()).await;
        let _ = entry.tx.send(PermissionDecision::Selected { option_id: "allow_once".into() });
        wait_run_status(&state, &id, CheckStatus::Running).await;
        let c = call(&asker, "job_cancel", serde_json::json!({"id": id})).await.unwrap();
        assert_eq!(c["cancelled"], true, "{c}");
        wait_run_status(&state, &id, CheckStatus::Cancelled).await;
        wait_followups(base + 2).await;
        assert!(delivered.lock().unwrap().last().unwrap().content.contains(&id));

        // 3c. job_cancel while awaiting approval withdraws the prompt; nothing is reported.
        let res = call(&asker, "job_run", serde_json::json!({"cmd": "sleep 30"})).await.unwrap();
        let id = res["job_id"].as_str().unwrap().to_string();
        for _ in 0..250 {
            if !state.pending_permissions.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let c = call(&asker, "job_cancel", serde_json::json!({"id": id})).await.unwrap();
        assert_eq!(c["status"], "withdrawn", "{c}");
        for _ in 0..250 {
            if state.pending_permissions.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(state.pending_permissions.lock().unwrap().is_empty(), "withdrawn prompt is retracted");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(delivered.lock().unwrap().len(), base + 2, "withdrawn jobs send no follow-up");
        assert!(call(&asker, "job_status", serde_json::json!({"id": id})).await.is_err());

        // 3d. args0-side permission timeout expires the prompt and reports it.
        state.config.write().unwrap().acp.permission_timeout_secs = 1;
        let res = call(&asker, "job_run", serde_json::json!({"cmd": "sleep 30", "name": "slowpoke"})).await.unwrap();
        let id = res["job_id"].as_str().unwrap().to_string();
        wait_followups(base + 3).await;
        assert!(delivered.lock().unwrap().last().unwrap().content.contains(&id));
        assert!(state.pending_permissions.lock().unwrap().is_empty(), "timed-out prompt is retracted");
        state.config.write().unwrap().acp.permission_timeout_secs = 0;
        assert!(state.store.take_job_followups().unwrap().is_empty(), "no stale restart records");

        // Unknown / non-job ids are refused.
        assert!(call(&coder, "job_status", serde_json::json!({"id": "nope"})).await.is_err());
        let quick_id = quick["results"][0]["run_id"].as_str().unwrap();
        assert!(call(&coder, "job_cancel", serde_json::json!({"id": quick_id})).await.is_err());

        // 4. Restart recovery: a job left running by a dead process is reported as lost.
        let before = delivered.lock().unwrap().len();
        let mut orphan = state.store.get_check_run(&job_id).unwrap().unwrap();
        orphan.id = "orphan-job".into();
        orphan.status = CheckStatus::Running;
        orphan.finished_at = None;
        state.store.upsert_check_run(&orphan).unwrap();
        state
            .store
            .insert_job_followup(&args0_store::db::JobFollowupRow {
                run_id: "orphan-job".into(),
                conversation_id: "conv-j".into(),
                conversation_incarnation: conv_j.incarnation.clone(),
                role: coder.name.clone(),
                binding_id: None,
                scratch_slug: None,
                scratch_generation: None,
                created_at: 1,
            })
            .unwrap();
        // ...and one that was still awaiting approval (no run row) is reported as never started.
        state
            .store
            .insert_job_followup(&args0_store::db::JobFollowupRow {
                run_id: "ghost-job".into(),
                conversation_id: "conv-j".into(),
                conversation_incarnation: conv_j.incarnation.clone(),
                role: coder.name.clone(),
                binding_id: None,
                scratch_slug: None,
                scratch_generation: None,
                created_at: 2,
            })
            .unwrap();
        assert_eq!(state.store.fail_interrupted_check_runs().unwrap(), 1);
        checks::deliver_lost_job_followups(&state);
        {
            let got = delivered.lock().unwrap();
            assert_eq!(got.len(), before + 2);
            assert!(got.last().unwrap().content.contains("ghost-job") && got.last().unwrap().content.contains("never started"));
            let got = &got[..before + 1];
            let last = got.last().unwrap();
            assert!(last.content.contains("orphan-job") && last.content.contains("server restarted"), "{}", last.content);
        }

        // Deleted conversation job follow-ups must be removed on delete and never delivered to
        // a recreated conversation with the same ID (even if a stale row survived).
        let old_del = state.store.create_conversation(Some("conv-del-job"), "Old").unwrap();
        state
            .store
            .insert_job_followup(&args0_store::db::JobFollowupRow {
                run_id: "deleted-job-1".into(),
                conversation_id: old_del.id.clone(),
                conversation_incarnation: old_del.incarnation.clone(),
                role: coder.name.clone(),
                binding_id: None,
                scratch_slug: None,
                scratch_generation: None,
                created_at: 3,
            })
            .unwrap();
        assert_eq!(
            state.store.delete_conversation(&old_del.id).unwrap(),
            Some(old_del.incarnation.clone())
        );
        assert!(state.store.take_job_followups().unwrap().is_empty());
        let recreated = state.store.create_conversation(Some(&old_del.id), "Recreated").unwrap();
        assert_ne!(recreated.incarnation, old_del.incarnation);
        // Simulate a stale persisted row with the old incarnation surviving into restart recovery.
        state
            .store
            .insert_job_followup(&args0_store::db::JobFollowupRow {
                run_id: "stale-incarnation-job".into(),
                conversation_id: recreated.id.clone(),
                conversation_incarnation: old_del.incarnation.clone(),
                role: coder.name.clone(),
                binding_id: None,
                scratch_slug: None,
                scratch_generation: None,
                created_at: 4,
            })
            .unwrap();
        let before_stale = delivered.lock().unwrap().len();
        checks::deliver_lost_job_followups(&state);
        assert_eq!(
            delivered.lock().unwrap().len(),
            before_stale,
            "stale incarnation job follow-up must not be delivered to recreated conversation"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn m7_review_fixes_cancel_cleanup_ownership_fingerprint_cwd_and_config() {
        use args0_core::checks::{CheckSpec, CheckStatus};

        let root = std::env::temp_dir().join(format!("args0-m7-fixes-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        let outside = root.join("outside");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(repo.join("README.md"), "# fixes\n").unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-m", "init"],
        );

        let mut hang = CheckSpec::new("hang", "sleep 30");
        hang.timeout_secs = Some(120);
        let mut escape = CheckSpec::new("escape", "pwd");
        escape.cwd = Some("escape".into());
        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.checks = vec![
            CheckSpec::new("ok", "echo ok"),
            hang,
            CheckSpec::new("marker", "touch marker.txt"),
            escape,
            CheckSpec::new("huge", "head -c 5000000 /dev/zero | tr '\\000' z"),
        ];

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        let token = state.api_token().to_string();
        let wt = state
            .worktrees
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, wt.path.join("escape")).unwrap();

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let run_ids = |body: &str| -> Vec<String> {
            serde_json::from_str::<Value>(body).unwrap()["runs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["id"].as_str().unwrap().to_string())
                .collect()
        };

        // 1. Cancelling a *queued* run sticks: it never executes.
        let (code, body) = http_request_auth(addr, "POST", "/api/worktrees/thread-main/checks/run", &token, Some(r#"{"names":["hang","marker"]}"#)).await;
        assert_eq!(code, 200, "{body}");
        let ids = run_ids(&body);
        wait_run_status(&state, &ids[0], CheckStatus::Running).await;
        let (code, _) = http_request_auth(addr, "POST", &format!("/api/checks/runs/{}/cancel", ids[1]), &token, None).await;
        assert_eq!(code, 202);
        let (code, _) = http_request_auth(addr, "POST", &format!("/api/checks/runs/{}/cancel", ids[0]), &token, None).await;
        assert_eq!(code, 202);
        let view = wait_checks_idle(addr, "thread-main", &token).await;
        assert_eq!(check_entry(&view, "marker")["latest"]["status"], "cancelled");
        assert_eq!(check_entry(&view, "hang")["latest"]["status"], "cancelled");
        assert!(!wt.path.join("marker.txt").exists(), "cancelled queued check must not run");

        // 2. Forgetting a worktree with active + queued runs never resurrects history.
        let (_, body) = http_request_auth(addr, "POST", "/api/worktrees/thread-main/checks/run", &token, Some(r#"{"names":["hang","marker"]}"#)).await;
        let ids = run_ids(&body);
        wait_run_status(&state, &ids[0], CheckStatus::Running).await;
        let started = std::time::Instant::now();
        let closing = checks::forget_worktree(&state, "thread-main").await;
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert!(state.checks.active_runs(Some("thread-main")).is_empty());
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(state.store.latest_check_runs("thread-main").unwrap().is_empty());
        assert!(state.store.get_check_run(&ids[0]).unwrap().is_none());
        assert!(!wt.path.join("marker.txt").exists());

        // 2b. While the guard is held (i.e. until the caller has removed the directory), a
        // concurrent request that still resolves the existing directory is refused, even
        // when cleanups overlap; exclusion ends only when the last guard drops.
        let (code, body) = http_request_auth(addr, "POST", "/api/worktrees/thread-main/checks/run", &token, Some(r#"{"names":["ok"]}"#)).await;
        assert_eq!(code, 409, "{body}");
        assert!(body.contains("being removed"));
        let overlapping = checks::forget_worktree(&state, " thread-main ").await;
        drop(closing);
        let (code, _) = http_request_auth(addr, "POST", "/api/worktrees/thread-main/checks/run", &token, Some(r#"{"names":["ok"]}"#)).await;
        assert_eq!(code, 409, "overlapping cleanup must keep the worktree closed");
        assert!(state.store.latest_check_runs("thread-main").unwrap().is_empty());
        drop(overlapping);
        let (code, _) = http_request_auth(addr, "POST", "/api/worktrees/thread-main/checks/run", &token, Some(r#"{"names":["ok"]}"#)).await;
        assert_eq!(code, 200);
        wait_checks_idle(addr, "thread-main", &token).await;

        // 2c. A request that resolved the path *before* a cleanup, and only reaches
        // registration after the directory was really removed and the guard dropped, is
        // refused and leaves no history behind.
        let gone = state
            .worktrees
            .prepare_worktree("thread-gone", &GitPolicy::ReviewGated)
            .await
            .unwrap();
        let stale_path = state.worktrees.resolve_worktree_path("thread-gone").unwrap();
        let closing = checks::forget_worktree(&state, "thread-gone").await;
        state.worktrees.remove_worktree("thread-gone", true).await.unwrap();
        assert!(!gone.path.exists());
        drop(closing);
        let specs = checks::resolve_specs(&state, &["ok".to_string()]).unwrap();
        let err = checks::enqueue_checks(&state, "thread-gone", stale_path, specs, "user")
            .unwrap_err()
            .to_string();
        assert!(err.contains("no longer exists"), "{err}");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(state.checks.active_runs(Some("thread-gone")).is_empty());
        assert!(state.store.latest_check_runs("thread-gone").unwrap().is_empty());
        assert!(!gone.path.exists(), "a refused run must not recreate the directory");

        // 2d. A cancel accepted while the run is still `Queued` (after the awaited start
        // snapshot, at the very last point before the Queued -> Running transition) prevents
        // the command from ever spawning: started_at stays unset and nothing runs.
        {
            let mgr = std::sync::Arc::clone(&state.checks);
            *state.checks.before_start_hook.lock().unwrap() = Some(Box::new(move |id: &str| {
                assert_eq!(
                    mgr.live_run(id).map(|r| r.status),
                    Some(CheckStatus::Queued),
                    "cancel must land before the run is marked running"
                );
                assert!(mgr.cancel(id));
            }));
        }
        let (code, body) = http_request_auth(addr, "POST", "/api/worktrees/thread-main/checks/run", &token, Some(r#"{"names":["marker"]}"#)).await;
        assert_eq!(code, 200, "{body}");
        let view = wait_checks_idle(addr, "thread-main", &token).await;
        *state.checks.before_start_hook.lock().unwrap() = None;
        assert_eq!(check_entry(&view, "marker")["latest"]["status"], "cancelled");
        assert!(check_entry(&view, "marker")["latest"]["started_at"].is_null());
        assert!(!wt.path.join("marker.txt").exists(), "cancelled-while-preparing check must not run");

        // 3. MCP: cancelling a waiting turn doesn't cancel a run it merely reused...
        let role = state.config_snapshot().roles[0].clone();
        let mk_turn = |rx: tokio::sync::watch::Receiver<bool>| mcp::McpTurnContext {
            run_id: "run-fix".into(),
            invocation_id: 1,
            worktree_slug: "thread-main".into(),
            worktree_path: wt.path.clone(),
            target_node: "local".into(),
            provenance: Default::default(),
            cancel_rx: rx,
            git_policy: args0_core::models::GitPolicy::ReviewGated,
            binding_id: None,
            conversation_incarnation: None,
        };
        let (_, body) = http_request_auth(addr, "POST", "/api/worktrees/thread-main/checks/run", &token, Some(r#"{"names":["hang"]}"#)).await;
        let user_hang = run_ids(&body)[0].clone();
        wait_run_status(&state, &user_hang, CheckStatus::Running).await;
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let turn = mk_turn(cancel_rx);
        let (res, _) = tokio::join!(
            mcp::execute_hub_tool(&state, &role, "main", false, false, &turn, "check_run", serde_json::json!({"names": ["hang"]})),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                cancel_tx.send(true).unwrap();
            }
        );
        assert!(res.unwrap_err().contains("turn cancelled"));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            state.checks.live_run(&user_hang).map(|r| r.status),
            Some(CheckStatus::Running),
            "another caller's run must survive this turn's cancellation"
        );
        assert!(state.checks.cancel(&user_hang));
        wait_checks_idle(addr, "thread-main", &token).await;

        // ...while wait=false runs it created are cancelled with the turn.
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let turn = mk_turn(cancel_rx);
        let queued = mcp::execute_hub_tool(&state, &role, "main", false, false, &turn, "check_run", serde_json::json!({"names": ["hang"], "wait": false}))
            .await
            .unwrap();
        let mcp_hang = queued["queued"][0]["run_id"].as_str().unwrap().to_string();
        wait_run_status(&state, &mcp_hang, CheckStatus::Running).await;
        cancel_tx.send(true).unwrap();
        wait_run_status(&state, &mcp_hang, CheckStatus::Cancelled).await;

        // 4. Changing a check definition invalidates an otherwise fresh pass.
        let (code, _) = http_request_auth(addr, "POST", "/api/worktrees/thread-main/checks/run", &token, Some(r#"{"names":["ok"]}"#)).await;
        assert_eq!(code, 200);
        let view = wait_checks_idle(addr, "thread-main", &token).await;
        assert_eq!(check_entry(&view, "ok")["state"], "passed");
        let mut next = state.config_snapshot().checks;
        next[0].cmd = "echo changed".into();
        let body = serde_json::json!({ "checks": next }).to_string();
        let (code, _) = http_request_auth(addr, "PUT", "/api/checks", &token, Some(&body)).await;
        assert_eq!(code, 200);
        let view = wait_checks_idle(addr, "thread-main", &token).await;
        assert_eq!(check_entry(&view, "ok")["state"], "stale");
        assert_eq!(check_entry(&view, "ok")["stale_reason"], "definition-changed");
        assert!(view["summary"]["blocking"].as_array().unwrap().iter().any(|b| b == "ok"));

        // 5. cwd symlinked outside the worktree is refused before spawning.
        #[cfg(unix)]
        {
            let (code, _) = http_request_auth(addr, "POST", "/api/worktrees/thread-main/checks/run", &token, Some(r#"{"names":["escape"]}"#)).await;
            assert_eq!(code, 200);
            let view = wait_checks_idle(addr, "thread-main", &token).await;
            let esc = check_entry(&view, "escape");
            assert_eq!(esc["latest"]["status"], "error");
            assert!(esc["latest"]["error"].as_str().unwrap().contains("outside the worktree"));
        }

        // 6. Newline-free output stays bounded in memory and storage.
        let (code, _) = http_request_auth(addr, "POST", "/api/worktrees/thread-main/checks/run", &token, Some(r#"{"names":["huge"]}"#)).await;
        assert_eq!(code, 200);
        let view = wait_checks_idle(addr, "thread-main", &token).await;
        let huge = check_entry(&view, "huge");
        assert_eq!(huge["latest"]["status"], "passed");
        let stored = state.store.get_check_run(huge["latest"]["id"].as_str().unwrap()).unwrap().unwrap();
        assert!(stored.output.len() < 100_000, "stored {} bytes", stored.output.len());
        assert!(stored.output.contains("bytes)"));

        // 7. Whitespace-padded slugs share the canonical worktree queue/history.
        let (code, body) = http_request_auth(addr, "POST", "/api/worktrees/%20thread-main/checks/run", &token, Some(r#"{"names":["ok"]}"#)).await;
        assert_eq!(code, 200, "{body}");
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["worktree"], "thread-main");
        wait_checks_idle(addr, "thread-main", &token).await;

        // 8. `all` is reserved as a check name.
        let (code, body) = http_request_auth(addr, "PUT", "/api/checks", &token, Some(r#"{"checks":[{"name":"all","cmd":"true"}]}"#)).await;
        assert_eq!(code, 400);
        assert!(body.contains("reserved"));

        // 9. A failed config save doesn't leave the rejected checks active in memory.
        let before = state.config_snapshot().checks;
        let cfg_path = repo.join(".args0/config.toml");
        let _ = std::fs::remove_file(&cfg_path);
        std::fs::create_dir_all(&cfg_path).unwrap();
        let (code, _) = http_request_auth(addr, "PUT", "/api/checks", &token, Some(r#"{"checks":[{"name":"other","cmd":"true"}]}"#)).await;
        assert_eq!(code, 500);
        assert_eq!(state.config_snapshot().checks, before);

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn m7_active_redefinition_executes_replacement_check() {
        use args0_core::checks::{CheckSpec, CheckStatus};

        let root = std::env::temp_dir().join(format!("args0-m7-redef-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("README.md"), "# redef\n").unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-m", "init"],
        );

        let mut hang = CheckSpec::new("hang", "sleep 30");
        hang.timeout_secs = Some(120);
        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.checks = vec![
            CheckSpec::new("ok", "sleep 0.4; echo old-pass"),
            hang,
        ];

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        let token = state.api_token().to_string();
        let wt = state
            .worktrees
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Start passing `ok` check and wait until it is running.
        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &token,
            Some(r#"{"names":["ok"]}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let orig_id = serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        wait_run_status(&state, &orig_id, CheckStatus::Running).await;

        // 2. While `ok` is running, redefine it to a failing command and invoke MCP `check_run`.
        let mut next = state.config_snapshot().checks;
        next[0].cmd = "echo replacement-failed; exit 7".into();
        let update_body = serde_json::json!({ "checks": next }).to_string();
        let (code, body) =
            http_request_auth(addr, "PUT", "/api/checks", &token, Some(&update_body)).await;
        assert_eq!(code, 200, "{body}");

        let role = state.config_snapshot().roles[0].clone();
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let turn = mcp::McpTurnContext {
            run_id: "run-redef".into(),
            invocation_id: 1,
            worktree_slug: "thread-main".into(),
            worktree_path: wt.path.clone(),
            target_node: "local".into(),
            provenance: Default::default(),
            cancel_rx,
            git_policy: args0_core::models::GitPolicy::ReviewGated,
            binding_id: None,
            conversation_incarnation: None,
        };
        let ran = mcp::execute_hub_tool(
            &state,
            &role,
            "main",
            false,
            false,
            &turn,
            "check_run",
            serde_json::json!({"names": ["ok"]}),
        )
        .await
        .unwrap();

        assert_ne!(ran["results"][0]["run_id"], orig_id.as_str());
        assert_eq!(ran["results"][0]["status"], "failed");
        assert_eq!(ran["results"][0]["exit_code"], 7);
        assert!(ran["results"][0]["output_tail"]
            .as_str()
            .unwrap()
            .contains("replacement-failed"));
        assert_eq!(ran["all_passed"], false);
        assert_eq!(ran["summary"]["ready"], false);
        assert_eq!(ran["summary"]["failed"], 1);
        assert_eq!(ran["summary"]["stale"], 0);

        // 3. Redefined active deduplication targets the replacement run (not the obsolete one)
        // and never reuses a cancelled active run.
        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &token,
            Some(r#"{"names":["hang"]}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let old_hang_id = serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        wait_run_status(&state, &old_hang_id, CheckStatus::Running).await;

        let mut next = state.config_snapshot().checks;
        next[1].cmd = "echo new-hang".into();
        let update_body = serde_json::json!({ "checks": next }).to_string();
        let (code, _) =
            http_request_auth(addr, "PUT", "/api/checks", &token, Some(&update_body)).await;
        assert_eq!(code, 200);

        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &token,
            Some(r#"{"names":["hang"]}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let rep_id_1 = serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(rep_id_1, old_hang_id);

        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &token,
            Some(r#"{"names":["hang"]}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let rep_id_2 = serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(rep_id_2, rep_id_1);

        let (code, _) = http_request_auth(
            addr,
            "POST",
            &format!("/api/checks/runs/{rep_id_1}/cancel"),
            &token,
            None,
        )
        .await;
        assert_eq!(code, 202);

        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &token,
            Some(r#"{"names":["hang"]}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let rep_id_3 = serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(rep_id_3, rep_id_1);
        assert_ne!(rep_id_3, old_hang_id);

        assert!(state.checks.cancel(&old_hang_id));
        let view = wait_checks_idle(addr, "thread-main", &token).await;
        assert_eq!(check_entry(&view, "hang")["latest"]["id"], rep_id_3.as_str());
        assert_eq!(check_entry(&view, "hang")["state"], "passed");

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn m7_checks_api_enforces_origin_guard_and_authorization() {
        use args0_core::checks::{CheckSpec, CheckStatus};

        let root = std::env::temp_dir().join(format!("args0-m7-auth-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("README.md"), "# auth\n").unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-m", "init"],
        );

        let mut hang = CheckSpec::new("hang", "sleep 30");
        hang.timeout_secs = Some(120);
        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.checks = vec![
            CheckSpec::new("marker", "touch marker.txt"),
            hang,
        ];

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        let token = state.api_token().to_string();
        let wt = state
            .worktrees
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let has_header = |head: &str, name: &str| -> bool {
            head.lines().any(|line| {
                line.split_once(':')
                    .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case(name))
            })
        };
        let header_val = |head: &str, name: &str| -> Option<String> {
            head.lines().find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case(name)
                    .then(|| v.trim().to_string())
            })
        };

        // Start a real active run (with valid auth) so run/cancel routes can be tested unauthenticated.
        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &token,
            Some(r#"{"names":["hang"]}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let active_id = serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        wait_run_status(&state, &active_id, CheckStatus::Running).await;

        // 1. All 7 check endpoints reject missing authorization with 401 + WWW-Authenticate.
        for (method, path, body) in [
            ("GET", "/api/checks", None),
            ("PUT", "/api/checks", Some(r#"{"checks":[{"name":"pwn","cmd":"touch pwned.txt"}]}"#)),
            ("GET", "/api/worktrees/thread-main/checks", None),
            ("POST", "/api/worktrees/thread-main/checks/run", Some(r#"{"names":["marker"]}"#)),
            ("GET", "/api/worktrees/thread-main/checks/history", None),
            ("GET", &format!("/api/checks/runs/{active_id}"), None),
            ("POST", &format!("/api/checks/runs/{active_id}/cancel"), None),
        ] {
            let (code, head, _) = http_request_with_headers(addr, method, path, &[], body).await;
            assert_eq!(code, 401, "{method} {path} must reject unauthenticated request");
            assert!(has_header(&head, "www-authenticate"));
        }
        assert_eq!(state.config_snapshot().checks.len(), 2);
        assert!(!wt.path.join("marker.txt").exists());
        assert_eq!(
            state.checks.live_run(&active_id).map(|r| r.status),
            Some(CheckStatus::Running)
        );

        // 2. Wrong tokens are rejected with 401.
        let (code, _, _) = http_request_with_headers(
            addr,
            "PUT",
            "/api/checks",
            &[("Authorization", "Bearer wrong-token")],
            Some(r#"{"checks":[{"name":"pwn","cmd":"true"}]}"#),
        )
        .await;
        assert_eq!(code, 401);
        let (code, _, _) = http_request_with_headers(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &[("X-Args0-Token", "wrong-token")],
            Some(r#"{"names":["marker"]}"#),
        )
        .await;
        assert_eq!(code, 401);

        // 3. Untrusted Origin / cross-site headers fail closed with 403 even with valid token.
        let auth_hdr = format!("Bearer {token}");
        for headers in [
            vec![("Origin", "https://evil.example"), ("Authorization", auth_hdr.as_str())],
            vec![("Origin", "null"), ("Authorization", auth_hdr.as_str())],
            vec![("Sec-Fetch-Site", "cross-site"), ("Authorization", auth_hdr.as_str())],
            vec![("Sec-Fetch-Site", "same-site"), ("Authorization", auth_hdr.as_str())],
        ] {
            let (code, head, _) = http_request_with_headers(
                addr,
                "PUT",
                "/api/checks",
                &headers,
                Some(r#"{"checks":[{"name":"pwn","cmd":"true"}]}"#),
            )
            .await;
            assert_eq!(code, 403, "expected 403 for {headers:?}");
            assert!(!has_header(&head, "access-control-allow-origin"));

            let (code, head, _) = http_request_with_headers(
                addr,
                "POST",
                "/api/worktrees/thread-main/checks/run",
                &headers,
                Some(r#"{"names":["marker"]}"#),
            )
            .await;
            assert_eq!(code, 403, "expected 403 for {headers:?}");
            assert!(!has_header(&head, "access-control-allow-origin"));
        }
        assert_eq!(state.config_snapshot().checks.len(), 2);
        assert!(!wt.path.join("marker.txt").exists());

        // 4. Preflight OPTIONS from untrusted origin is rejected; normal routes emit no wildcard CORS.
        let (code, head, _) = http_request_with_headers(
            addr,
            "OPTIONS",
            "/api/checks",
            &[
                ("Origin", "https://evil.example"),
                ("Access-Control-Request-Method", "PUT"),
            ],
            None,
        )
        .await;
        assert_eq!(code, 403);
        assert!(!has_header(&head, "access-control-allow-origin"));

        let (code, head, _) = http_request_full(addr, "GET", "/api/health", None).await;
        assert_eq!(code, 200);
        assert!(!has_header(&head, "access-control-allow-origin"));

        // 5. Same-origin + valid token succeeds via Authorization Bearer or X-Args0-Token.
        let same_origin = format!("http://{addr}");
        let mut next = state.config_snapshot().checks;
        next[0].cmd = "echo trusted-ok".into();
        let update_body = serde_json::json!({ "checks": next }).to_string();
        let (code, head, _) = http_request_with_headers(
            addr,
            "PUT",
            "/api/checks",
            &[
                ("Origin", &same_origin),
                ("Sec-Fetch-Site", "same-origin"),
                ("Authorization", &auth_hdr),
            ],
            Some(&update_body),
        )
        .await;
        assert_eq!(code, 200);
        assert!(!has_header(&head, "access-control-allow-origin"));

        assert!(state.checks.cancel(&active_id));
        wait_checks_idle(addr, "thread-main", &token).await;

        let (code, _, _) = http_request_with_headers(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &[("Origin", &same_origin), ("X-Args0-Token", &token)],
            Some(r#"{"names":["marker"]}"#),
        )
        .await;
        assert_eq!(code, 200);
        let view = wait_checks_idle(addr, "thread-main", &token).await;
        assert_eq!(check_entry(&view, "marker")["state"], "passed");

        server_task.abort();

        // 6. Explicitly allowlisted cross-origin works with exact ACAO reflection (never '*').
        let store2 = Store::open(data.join("state2.db")).unwrap();
        let blobs2 = BlobStore::open(data.join("blobs2")).unwrap();
        let wt2 = WorktreeManager::new(&repo, data.join("worktrees"));
        let state2 = AppState::new_with_security(
            repo.clone(),
            state.config_snapshot(),
            store2,
            blobs2,
            wt2,
            "custom-allow-token".into(),
            vec!["https://trusted.example".into()],
        );
        let app2 = api::router(state2);
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let server2 = tokio::spawn(async move {
            let _ = axum::serve(listener2, app2).await;
        });

        let (code, head, _) = http_request_with_headers(
            addr2,
            "OPTIONS",
            "/api/checks",
            &[("Origin", "https://trusted.example")],
            None,
        )
        .await;
        assert_eq!(code, 204);
        assert_eq!(
            header_val(&head, "access-control-allow-origin").as_deref(),
            Some("https://trusted.example")
        );

        let (code, head, _) = http_request_with_headers(
            addr2,
            "GET",
            "/api/checks",
            &[
                ("Origin", "https://trusted.example"),
                ("Sec-Fetch-Site", "cross-site"),
                ("Authorization", "Bearer custom-allow-token"),
            ],
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(
            header_val(&head, "access-control-allow-origin").as_deref(),
            Some("https://trusted.example")
        );

        let (code, head, _) = http_request_with_headers(
            addr2,
            "GET",
            "/api/checks",
            &[
                ("Origin", "https://evil.example"),
                ("Authorization", "Bearer custom-allow-token"),
            ],
            None,
        )
        .await;
        assert_eq!(code, 403);
        assert!(!has_header(&head, "access-control-allow-origin"));

        server2.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn m7_websocket_enforces_check_authorization() {
        use args0_core::checks::{CheckSpec, CheckStatus};

        let root = std::env::temp_dir().join(format!("args0-m7-ws-auth-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("README.md"), "# ws-auth\n").unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-m", "init"],
        );

        let mut secret_check = CheckSpec::new("secret_echo", "echo secret-log-line");
        secret_check
            .env
            .insert("SECRET_KEY".into(), "TOP_SECRET_ENV_VALUE".into());
        let mut hang = CheckSpec::new("hang", "sleep 30");
        hang.timeout_secs = Some(120);
        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.checks = vec![secret_check, hang];

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        let token = state.api_token().to_string();
        let _wt = state
            .worktrees
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let has_header = |head: &str, name: &str| -> bool {
            head.lines().any(|line| {
                line.split_once(':')
                    .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case(name))
            })
        };
        let timeout = std::time::Duration::from_secs(5);
        async fn drain_until_sentinel(
            ws: &mut TestWsClient,
            seq: i64,
            timeout: std::time::Duration,
        ) -> Vec<Value> {
            let mut events = Vec::new();
            loop {
                let ev = ws.recv_json_timeout(timeout).await;
                if ev["type"] == "worktrees_updated" && ev["seq"].as_i64() == Some(seq) {
                    return events;
                }
                events.push(ev);
            }
        }

        // Start a hang run so `active_checks` is populated in snapshots and sync_pending.
        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &token,
            Some(r#"{"names":["hang"]}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let hang_id = serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        wait_run_status(&state, &hang_id, CheckStatus::Running).await;

        let sync_unauth = api::build_sync_pending_event(&state, false);
        assert!(sync_unauth.get("active_checks").is_none());
        let sync_auth = api::build_sync_pending_event(&state, true);
        assert_eq!(sync_auth["active_checks"].as_array().unwrap().len(), 1);

        // 1. Invalid tokens and untrusted Origin are rejected on /ws upgrade.
        for headers in [
            vec![("Authorization", "Bearer wrong-token")],
            vec![("X-Args0-Token", "wrong-token")],
            vec![("Authorization", "Basic YWJj")],
        ] {
            let (code, head, ws) = ws_connect(addr, &headers).await;
            assert_eq!(code, 401, "expected 401 for {headers:?}");
            assert!(has_header(&head, "www-authenticate"));
            assert!(ws.is_none());
        }
        let (code, _, ws) = ws_connect(addr, &[("Origin", "https://evil.example")]).await;
        assert_eq!(code, 403);
        assert!(ws.is_none());

        // 2. Unauthenticated /ws connects for general UI events, omitting checks_config and active_checks.
        let (code, _, unauth_ws) = ws_connect(addr, &[]).await;
        assert_eq!(code, 101);
        let mut unauth_ws = unauth_ws.unwrap();
        let unauth_snap = unauth_ws.recv_json_timeout(timeout).await;
        assert_eq!(unauth_snap["type"], "snapshot");
        assert!(unauth_snap.get("checks_config").is_none());
        assert!(unauth_snap.get("active_checks").is_none());
        let unauth_snap_str = unauth_snap.to_string();
        assert!(!unauth_snap_str.contains("TOP_SECRET_ENV_VALUE"));
        assert!(!unauth_snap_str.contains("secret-log-line"));

        // 3. Header-authenticated /ws receives checks_config and active_checks in snapshot.
        let auth_hdr = format!("Bearer {token}");
        let (code, _, auth_ws) = ws_connect(addr, &[("Authorization", &auth_hdr)]).await;
        assert_eq!(code, 101);
        let mut auth_ws = auth_ws.unwrap();
        let auth_snap = auth_ws.recv_json_timeout(timeout).await;
        assert_eq!(auth_snap["type"], "snapshot");
        assert_eq!(auth_snap["checks_config"].as_array().unwrap().len(), 2);
        assert_eq!(auth_snap["active_checks"].as_array().unwrap().len(), 1);
        assert!(auth_snap.to_string().contains("TOP_SECRET_ENV_VALUE"));

        let (code, _, x_ws) = ws_connect(addr, &[("X-Args0-Token", &token)]).await;
        assert_eq!(code, 101);
        let x_snap = x_ws.unwrap().recv_json_timeout(timeout).await;
        assert_eq!(x_snap["checks_config"].as_array().unwrap().len(), 2);
        assert_eq!(x_snap["active_checks"].as_array().unwrap().len(), 1);

        // Cancel hang and drain its broadcast events cleanly before Phase 4.
        assert!(state.checks.cancel(&hang_id));
        let _ = state.checks.wait_for(&hang_id).await;
        state.broadcast_json(&serde_json::json!({ "type": "worktrees_updated", "seq": 0 }));
        let pre_unauth = drain_until_sentinel(&mut unauth_ws, 0, timeout).await;
        assert!(!pre_unauth.iter().any(|e| {
            matches!(
                e["type"].as_str(),
                Some("check_log" | "check_updated" | "checks_config_updated")
            )
        }));
        let _ = drain_until_sentinel(&mut auth_ws, 0, timeout).await;

        // 4. Subsequent broadcasts filter check_log, check_updated, and checks_config_updated from unauth WS.
        let mut next = state.config_snapshot().checks;
        next[0]
            .env
            .insert("SECRET_KEY".into(), "ROTATED_SECRET_ENV".into());
        let update_body = serde_json::json!({ "checks": next }).to_string();
        let (code, _) =
            http_request_auth(addr, "PUT", "/api/checks", &token, Some(&update_body)).await;
        assert_eq!(code, 200);

        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &token,
            Some(r#"{"names":["secret_echo"]}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let echo_id = serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let _ = state.checks.wait_for(&echo_id).await;
        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/optimizer/repo-analysis/refresh",
            &token,
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let analysis: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(analysis["snapshot"]["indexed_files"], 1);
        assert_eq!(analysis["entry_points"]["turns_with_hints"], 0);
        let (code, body) = http_request_auth(
            addr,
            "GET",
            "/api/optimizer/repo-analysis",
            &token,
            None,
        ).await;
        assert_eq!(code, 200, "{body}");
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), analysis);

        state.broadcast_json(&serde_json::json!({ "type": "worktrees_updated", "seq": 1 }));

        let auth_events = drain_until_sentinel(&mut auth_ws, 1, timeout).await;
        assert!(auth_events.iter().any(|e| {
            e["type"] == "checks_config_updated" && e.to_string().contains("ROTATED_SECRET_ENV")
        }));
        assert!(auth_events.iter().any(|e| {
            e["type"] == "check_updated"
                && e["run"]["id"] == echo_id.as_str()
                && e["run"]["status"] == "passed"
        }));
        assert!(auth_events.iter().any(|e| {
            e["type"] == "check_log"
                && e["run_id"] == echo_id.as_str()
                && e.to_string().contains("secret-log-line")
        }));

        let analysis_update = auth_events
            .iter()
            .find(|e| e["type"] == "repo_analysis_updated")
            .expect("authorized WebSocket receives the repo analysis update");
        assert_eq!(analysis_update["status"], analysis);

        let unauth_events = drain_until_sentinel(&mut unauth_ws, 1, timeout).await;
        assert!(unauth_events.is_empty(), "unexpected unauth events: {unauth_events:?}");

        // Malformed/incomplete envelopes (including single-element arrays and missing,
        // null, or empty `type`) fail closed and are withheld from unauthenticated subscribers.
        let _ = state.tx.send(r#"["message"]"#.to_string());
        let _ = state
            .tx
            .send(r#"{"active_checks":[{"id":"leak"}]}"#.to_string());
        let _ = state
            .tx
            .send(r#"{"type":null,"lines":["secret-null-type"]}"#.to_string());
        let _ = state
            .tx
            .send(r#"{"type":"","lines":["secret-empty-type"]}"#.to_string());
        state.broadcast_json(&serde_json::json!({ "type": "worktrees_updated", "seq": 10 }));
        let malformed_unauth = drain_until_sentinel(&mut unauth_ws, 10, timeout).await;
        assert!(
            malformed_unauth.is_empty(),
            "malformed envelopes leaked to unauth WS: {malformed_unauth:?}"
        );

        // 5. In-band WebSocket authentication upgrades and downgrades check visibility.
        unauth_ws
            .send_text(&serde_json::json!({"type": "authenticate", "token": "wrong-token"}).to_string())
            .await;
        let bad_auth = unauth_ws.recv_json_timeout(timeout).await;
        assert_eq!(bad_auth["type"], "checks_auth");
        assert_eq!(bad_auth["authorized"], false);
        assert!(bad_auth.get("checks_config").is_none());
        assert!(bad_auth.get("active_checks").is_none());

        let (code, _) =
            http_request_auth(addr, "PUT", "/api/checks", &token, Some(&update_body)).await;
        assert_eq!(code, 200);
        state.broadcast_json(&serde_json::json!({ "type": "worktrees_updated", "seq": 2 }));
        let still_unauth = drain_until_sentinel(&mut unauth_ws, 2, timeout).await;
        assert!(still_unauth.is_empty(), "still-unauth WS leaked: {still_unauth:?}");

        unauth_ws
            .send_text(&serde_json::json!({"type": "authenticate", "token": token}).to_string())
            .await;
        let good_auth = unauth_ws.recv_json_timeout(timeout).await;
        assert_eq!(good_auth["type"], "checks_auth");
        assert_eq!(good_auth["authorized"], true);
        assert_eq!(good_auth["checks_config"].as_array().unwrap().len(), 2);
        assert!(good_auth["active_checks"].is_array());

        let (code, _) =
            http_request_auth(addr, "PUT", "/api/checks", &token, Some(&update_body)).await;
        assert_eq!(code, 200);
        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &token,
            Some(r#"{"names":["secret_echo"]}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let echo_id_2 = serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let _ = state.checks.wait_for(&echo_id_2).await;
        state.broadcast_json(&serde_json::json!({ "type": "worktrees_updated", "seq": 3 }));

        let upgraded_events = drain_until_sentinel(&mut unauth_ws, 3, timeout).await;
        assert!(upgraded_events.iter().any(|e| e["type"] == "checks_config_updated"));
        assert!(upgraded_events.iter().any(|e| {
            e["type"] == "check_updated"
                && e["run"]["id"] == echo_id_2.as_str()
                && e["run"]["status"] == "passed"
        }));
        assert!(upgraded_events.iter().any(|e| {
            e["type"] == "check_log"
                && e["run_id"] == echo_id_2.as_str()
                && e.to_string().contains("secret-log-line")
        }));

        // Clearing token in-band revokes check broadcasts again.
        unauth_ws
            .send_text(&serde_json::json!({"type": "authenticate", "token": null}).to_string())
            .await;
        let cleared_auth = unauth_ws.recv_json_timeout(timeout).await;
        assert_eq!(cleared_auth["type"], "checks_auth");
        assert_eq!(cleared_auth["authorized"], false);

        let (code, _) =
            http_request_auth(addr, "PUT", "/api/checks", &token, Some(&update_body)).await;
        assert_eq!(code, 200);
        state.broadcast_json(&serde_json::json!({ "type": "worktrees_updated", "seq": 4 }));
        let revoked_events = drain_until_sentinel(&mut unauth_ws, 4, timeout).await;
        assert!(revoked_events.is_empty(), "revoked WS leaked: {revoked_events:?}");

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn m7_queued_redefinition_preserves_fifo_execution_order() {
        use args0_core::checks::{CheckSpec, CheckStatus};

        let root = std::env::temp_dir().join(format!("args0-m7-fifo-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        let order_log = root.join("order.log");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("README.md"), "# fifo\n").unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-m", "init"],
        );

        let mut hang = CheckSpec::new("hang", "sleep 30");
        hang.timeout_secs = Some(120);
        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.checks = vec![
            CheckSpec::new("ok", format!("echo v1 >> '{}'", order_log.display())),
            hang,
        ];

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        let token = state.api_token().to_string();
        let _wt = state
            .worktrees
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Part A: Redefine repeatedly while the original check is still Queued behind `hang`.
        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &token,
            Some(r#"{"names":["hang"]}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let hang_id = serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        wait_run_status(&state, &hang_id, CheckStatus::Running).await;

        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &token,
            Some(r#"{"names":["ok"]}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let v1_id = serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            state.checks.live_run(&v1_id).map(|r| r.status),
            Some(CheckStatus::Queued)
        );

        let mut next = state.config_snapshot().checks;
        next[0].cmd = format!("echo v2 >> '{}'", order_log.display());
        let (code, _) = http_request_auth(
            addr,
            "PUT",
            "/api/checks",
            &token,
            Some(&serde_json::json!({ "checks": next }).to_string()),
        )
        .await;
        assert_eq!(code, 200);

        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &token,
            Some(r#"{"names":["ok"]}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let v2_id = serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(v2_id, v1_id);
        assert_eq!(
            state.checks.live_run(&v1_id).map(|r| r.status),
            Some(CheckStatus::Queued)
        );
        assert_eq!(
            state.checks.live_run(&v2_id).map(|r| r.status),
            Some(CheckStatus::Queued)
        );

        // Duplicate enqueue reuses v2 while both v1 and v2 are still queued.
        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &token,
            Some(r#"{"names":["ok"]}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let v2_dup_id = serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(v2_dup_id, v2_id);

        let mut next = state.config_snapshot().checks;
        next[0].cmd = format!("echo v3 >> '{}'", order_log.display());
        let (code, _) = http_request_auth(
            addr,
            "PUT",
            "/api/checks",
            &token,
            Some(&serde_json::json!({ "checks": next }).to_string()),
        )
        .await;
        assert_eq!(code, 200);

        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/worktrees/thread-main/checks/run",
            &token,
            Some(r#"{"names":["ok"]}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let v3_id = serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(v3_id, v2_id);
        assert_eq!(
            state.checks.live_run(&v3_id).map(|r| r.status),
            Some(CheckStatus::Queued)
        );

        assert!(state.checks.cancel(&hang_id));
        let view = wait_checks_idle(addr, "thread-main", &token).await;
        let recorded = std::fs::read_to_string(&order_log).unwrap();
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(lines, vec!["v1", "v2", "v3"]);
        assert_eq!(check_entry(&view, "ok")["latest"]["id"], v3_id.as_str());
        assert_eq!(check_entry(&view, "ok")["state"], "passed");

        // Part B: Rapid back-to-back redefinitions on an idle worktree preserve exact FIFO order.
        std::fs::write(&order_log, "").unwrap();
        let mut rapid_ids = Vec::new();
        for i in 0..5 {
            let mut next = state.config_snapshot().checks;
            next[0].cmd = format!("echo r{i} >> '{}'", order_log.display());
            let (code, _) = http_request_auth(
                addr,
                "PUT",
                "/api/checks",
                &token,
                Some(&serde_json::json!({ "checks": next }).to_string()),
            )
            .await;
            assert_eq!(code, 200);

            let (code, body) = http_request_auth(
                addr,
                "POST",
                "/api/worktrees/thread-main/checks/run",
                &token,
                Some(r#"{"names":["ok"]}"#),
            )
            .await;
            assert_eq!(code, 200, "{body}");
            let id = serde_json::from_str::<Value>(&body).unwrap()["runs"][0]["id"]
                .as_str()
                .unwrap()
                .to_string();
            rapid_ids.push(id);
        }

        let view = wait_checks_idle(addr, "thread-main", &token).await;
        let recorded = std::fs::read_to_string(&order_log).unwrap();
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(lines, vec!["r0", "r1", "r2", "r3", "r4"]);
        assert_eq!(check_entry(&view, "ok")["latest"]["id"], rapid_ids[4].as_str());
        assert_eq!(check_entry(&view, "ok")["state"], "passed");

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn m7_api_token_file_atomic_permissions_and_validation() {
        let root = std::env::temp_dir().join(format!("args0-m7-token-file-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();

        let (tok1, path1) = load_or_create_api_token_file(&root).unwrap();
        assert_eq!(path1, root.join("api.token"));
        assert!(!tok1.is_empty());

        let (tok_again, path_again) = load_or_create_api_token_file(&root).unwrap();
        assert_eq!(tok_again, tok1);
        assert_eq!(path_again, path1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mode = std::fs::metadata(&path1).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            for bad_mode in [0o644, 0o640, 0o604] {
                std::fs::set_permissions(&path1, std::fs::Permissions::from_mode(bad_mode))
                    .unwrap();
                let err = load_or_create_api_token_file(&root)
                    .unwrap_err()
                    .to_string();
                assert!(
                    err.contains("overly permissive"),
                    "expected permissive mode error for {bad_mode:04o}, got: {err}"
                );
            }

            for ok_mode in [0o600, 0o400] {
                std::fs::set_permissions(&path1, std::fs::Permissions::from_mode(ok_mode))
                    .unwrap();
                let (loaded, _) = load_or_create_api_token_file(&root).unwrap();
                assert_eq!(loaded, tok1);
            }

            // Empty token file with valid permissions regenerates atomically with 0600 and leaves no temp files.
            std::fs::set_permissions(&path1, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::write(&path1, "   \n").unwrap();
            let (tok2, _) = load_or_create_api_token_file(&root).unwrap();
            assert!(!tok2.is_empty());
            assert_ne!(tok2, tok1);
            assert_eq!(
                std::fs::metadata(&path1).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let entries: Vec<String> = std::fs::read_dir(&root)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(entries, vec!["api.token"]);

            // Symlinks are rejected even when the target has mode 0600.
            let target = root.join("real.token");
            std::fs::remove_file(&path1).unwrap();
            std::fs::write(&target, "symlink-secret\n").unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::os::unix::fs::symlink(&target, &path1).unwrap();
            let err = load_or_create_api_token_file(&root)
                .unwrap_err()
                .to_string();
            assert!(err.contains("regular file"), "{err}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn m7_api_token_file_concurrent_initialization_converges() {
        let root = std::env::temp_dir().join(format!("args0-m7-token-conc-{}", Uuid::new_v4()));
        let dir = root.join("data");
        std::fs::create_dir_all(&dir).unwrap();

        let run_concurrent = |target_dir: &std::path::Path| -> Vec<String> {
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let b = std::sync::Arc::clone(&barrier);
                    let d = target_dir.to_path_buf();
                    std::thread::spawn(move || {
                        b.wait();
                        let (tok, path) = load_or_create_api_token_file(&d).unwrap();
                        assert_eq!(path, d.join("api.token"));
                        tok
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        };

        // 1. Concurrent callers on an initially empty directory all converge on one token.
        let tokens1 = run_concurrent(&dir);
        let disk_tok1 = std::fs::read_to_string(dir.join("api.token")).unwrap();
        let disk_tok1 = disk_tok1.trim().to_string();
        assert!(!disk_tok1.is_empty());
        assert!(tokens1.iter().all(|t| t == &disk_tok1), "{tokens1:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(dir.join("api.token"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        let entries1: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries1, vec!["api.token"]);

        // 2. Concurrent callers on an initially empty/whitespace 0600 file converge on one new token.
        std::fs::write(dir.join("api.token"), "   \n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.join("api.token"), std::fs::Permissions::from_mode(0o600))
                .unwrap();
        }
        let tokens2 = run_concurrent(&dir);
        let disk_tok2 = std::fs::read_to_string(dir.join("api.token")).unwrap();
        let disk_tok2 = disk_tok2.trim().to_string();
        assert!(!disk_tok2.is_empty());
        assert_ne!(disk_tok2, disk_tok1);
        assert!(tokens2.iter().all(|t| t == &disk_tok2), "{tokens2:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(dir.join("api.token"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        let entries2: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries2, vec!["api.token"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- P0-A: delegated child runs survive parent exit / MCP disconnect ----

    #[tokio::test]
    async fn child_run_not_cancelled_when_parent_cancel_sender_drops() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let cancelled = Arc::new(AtomicBool::new(false));
        let (tx, rx) = tokio::sync::watch::channel(false);
        let child = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            "child done"
        };
        let flag = Arc::clone(&cancelled);
        let drive = tokio::spawn(async move {
            delegation::drive_child_with_parent_cancel(child, Some(rx), move || {
                flag.store(true, Ordering::SeqCst)
            })
            .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        // The parent's turn ended normally: its ActiveRunState (and cancel_tx) is dropped.
        drop(tx);
        assert_eq!(drive.await.unwrap(), "child done");
        assert!(!cancelled.load(Ordering::SeqCst), "sender drop must not cancel the child");
    }

    #[tokio::test]
    async fn child_run_cancelled_on_explicit_parent_cancel() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let cancelled = Arc::new(AtomicBool::new(false));
        let (tx, rx) = tokio::sync::watch::channel(false);
        let seen = Arc::clone(&cancelled);
        // The "child" finishes as soon as it observes the forwarded cancel.
        let child = async move {
            while !seen.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            "child cancelled"
        };
        let flag = Arc::clone(&cancelled);
        let drive = tokio::spawn(async move {
            delegation::drive_child_with_parent_cancel(child, Some(rx), move || {
                flag.store(true, Ordering::SeqCst)
            })
            .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        tx.send(true).unwrap();
        let out = tokio::time::timeout(Duration::from_secs(2), drive)
            .await
            .expect("explicit cancel was not forwarded")
            .unwrap();
        assert_eq!(out, "child cancelled");
        assert!(cancelled.load(Ordering::SeqCst));

        // A cancel that happened before the child started watching is forwarded too.
        let (tx2, rx2) = tokio::sync::watch::channel(true);
        let hit = Arc::new(AtomicBool::new(false));
        let hit2 = Arc::clone(&hit);
        delegation::drive_child_with_parent_cancel(async {}, Some(rx2), move || {
            hit2.store(true, Ordering::SeqCst)
        })
        .await;
        assert!(hit.load(Ordering::SeqCst));
        drop(tx2);
    }

    #[tokio::test]
    async fn awaited_child_survives_mcp_timeout_and_parent_turn_end() {
        let root = std::env::temp_dir().join(format!("args0-del-detach-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("README.md"), "# detach\n").unwrap();
        for args in [
            vec!["init"],
            vec!["checkout", "-B", "main"],
            vec!["config", "user.email", "test@args0.dev"],
            vec!["config", "user.name", "args0-test"],
            vec!["add", "."],
            vec!["commit", "-m", "init"],
        ] {
            StdCommand::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .output()
                .unwrap();
        }

        // Parent: awaits the delegation with a 1s HTTP timeout (standing in for an ACP
        // client's MCP tool-call timeout), gives up, and ends its turn normally.
        let prop_script = root.join("detach_prop.py");
        std::fs::write(
            &prop_script,
            r#"import json, sys, urllib.request
mcp_endpoint = None
mcp_token = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif m == "session/new":
        srv = msg["params"]["mcpServers"][0]
        args = srv["args"]
        mcp_endpoint = args[args.index("--endpoint") + 1]
        mcp_token = {e["name"]: e["value"] for e in srv["env"]}["ARGS0_MCP_TOKEN"]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"detach-p"}}) + "\n")
    elif m == "session/prompt":
        req = urllib.request.Request(
            mcp_endpoint,
            data=json.dumps({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":"delegate_to_role",
                "arguments":{"target_role":"Runner","instruction":"Slow child work","await_result":True}}}).encode("utf-8"),
            headers={"Content-Type":"application/json","Authorization":f"Bearer {mcp_token}"},
            method="POST",
        )
        outcome = "completed"
        try:
            urllib.request.urlopen(req, timeout=1).read()
        except Exception:
            outcome = "timed out"
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"detach-p","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"parent " + outcome}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let run_script = root.join("detach_run.py");
        std::fs::write(
            &run_script,
            r#"import json, os, select, sys, time
cwd = None
while True:
    raw = sys.stdin.readline()
    if not raw:
        break
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif m == "session/new":
        cwd = msg["params"]["cwd"]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"detach-r"}}) + "\n")
    elif m == "session/prompt":
        # Work for 3s, but stop early (like a real agent) if args0 sends session/cancel.
        deadline = time.time() + 3
        cancelled = False
        while time.time() < deadline:
            ready, _, _ = select.select([sys.stdin], [], [], max(0, deadline - time.time()))
            if ready and "session/cancel" in sys.stdin.readline():
                cancelled = True
                break
        if cancelled:
            sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"cancelled"}}) + "\n")
            sys.stdout.flush()
            continue
        with open(os.path.join(cwd, "child.txt"), "w") as f:
            f.write("written by slow child\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"detach-r","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Slow child finished"}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.mcp.enabled = true;
        cfg.delegation.policy = args0_core::models::DelegationPolicy::Auto;
        cfg.delegation.allow_peer_delegation = true; // exercises delegation mechanics, not tier policy
        cfg.acp.auto_approve_permissions = true;
        cfg.acp.agy = AcpCommandSpec {
            program: "python3".into(),
            args: vec![prop_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.acp.codex = AcpCommandSpec {
            program: "python3".into(),
            args: vec![run_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        // Capture the result follow-up to the requester instead of dispatching a new turn.
        let delivered: Arc<std::sync::Mutex<Vec<checks::CheckFollowup>>> = Arc::default();
        {
            let sink = Arc::clone(&delivered);
            *state.checks.followup_hook.lock().unwrap() =
                Some(Box::new(move |f: &checks::CheckFollowup| sink.lock().unwrap().push(f.clone())));
        }

        let proposer = state.config_snapshot().roles[0].clone();
        let inv = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Proposer"),
                "@Proposer delegate slow work",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();

        let prop_msg = tokio::time::timeout(
            Duration::from_secs(15),
            dispatch::run_role_dispatch(
                state.clone(),
                "main".into(),
                inv.id,
                proposer,
                "@Proposer delegate slow work".into(),
                vec![],
                None,
                None,
            ),
        )
        .await
        .expect("parent turn hung")
        .unwrap();
        assert!(
            prop_msg.content.contains("parent timed out"),
            "parent should give up on the awaited call first: {}",
            prop_msg.content
        );

        // The parent is gone (cancel_tx dropped, MCP request abandoned); the child must
        // still run to completion rather than being cancelled or aborted.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let runner_res = loop {
            let msgs = state.store.list_messages(Some("main"), 50).unwrap();
            if let Some(m) = msgs
                .into_iter()
                .find(|m| m.kind == MessageKind::Result && m.role.as_deref() == Some("Runner"))
            {
                break m;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "detached child never produced a result"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert_eq!(runner_res.content, "Slow child finished");
        assert!(!runner_res.content.contains("[Cancelled]"));
        let wt_path = state.worktrees.resolve_worktree_path("thread-main").unwrap();
        assert!(wt_path.join("child.txt").exists());

        // The child released the shared worktree lock.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while state.worktree_locks.is_locked("thread-main") {
            assert!(tokio::time::Instant::now() < deadline, "worktree lock leaked");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(state.active_runs.lock().unwrap().is_empty());

        // Nobody awaited the result any more, so it is routed back to the requester.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while delivered.lock().unwrap().is_empty() {
            assert!(tokio::time::Instant::now() < deadline, "requester was never notified");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        {
            let got = delivered.lock().unwrap();
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].role, "Proposer");
            assert_eq!(got[0].conversation_id, "main");
            assert!(got[0].content.starts_with(delegation::DELEGATION_FOLLOWUP_HEADER), "{}", got[0].content);
            assert!(got[0].content.contains(&format!("result #{}", runner_res.id)), "{}", got[0].content);
            assert!(got[0].content.contains("Slow child finished"), "{}", got[0].content);
        }

        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn async_delegated_child_starts_while_parent_is_still_running_in_shared_worktree() {
        let root = std::env::temp_dir().join(format!("args0-del-concurrent-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("README.md"), "# concurrent\n").unwrap();
        for args in [
            vec!["init"],
            vec!["checkout", "-B", "main"],
            vec!["config", "user.email", "test@args0.dev"],
            vec!["config", "user.name", "args0-test"],
            vec!["add", "."],
            vec!["commit", "-m", "init"],
        ] {
            StdCommand::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .output()
                .unwrap();
        }

        // Parent delegates to Runner with await_result=false, then waits inside its own turn
        // for Runner to write `child_started.txt` in the shared worktree. If Runner were
        // blocked on the worktree lock until Parent finished, Parent would time out.
        let prop_script = root.join("conc_prop.py");
        std::fs::write(
            &prop_script,
            r#"import json, os, sys, time, urllib.request
mcp_endpoint = None
mcp_token = None
cwd = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif m == "session/new":
        cwd = msg["params"]["cwd"]
        srv = msg["params"]["mcpServers"][0]
        args = srv["args"]
        mcp_endpoint = args[args.index("--endpoint") + 1]
        mcp_token = {e["name"]: e["value"] for e in srv["env"]}["ARGS0_MCP_TOKEN"]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"conc-p"}}) + "\n")
    elif m == "session/prompt":
        req = urllib.request.Request(
            mcp_endpoint,
            data=json.dumps({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":"delegate_to_role",
                "arguments":{"target_role":"Runner","instruction":"Run concurrently","await_result":False}}}).encode("utf-8"),
            headers={"Content-Type":"application/json","Authorization":f"Bearer {mcp_token}"},
            method="POST",
        )
        resp = urllib.request.urlopen(req, timeout=5).read().decode("utf-8")
        marker = os.path.join(cwd, "child_started.txt")
        deadline = time.time() + 10.0
        saw_child = False
        while time.time() < deadline:
            if os.path.exists(marker):
                saw_child = True
                break
            time.sleep(0.05)
        text = "saw child concurrently" if saw_child else f"child never started while parent ran ({resp})"
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"conc-p","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let run_script = root.join("conc_run.py");
        std::fs::write(
            &run_script,
            r#"import json, os, sys
cwd = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}}) + "\n")
    elif m == "session/new":
        cwd = msg["params"]["cwd"]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"conc-r"}}) + "\n")
    elif m == "session/prompt":
        with open(os.path.join(cwd, "child_started.txt"), "w") as f:
            f.write("started\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"conc-r","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Runner completed concurrently"}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}}) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.mcp.enabled = true;
        cfg.delegation.policy = args0_core::models::DelegationPolicy::Auto;
        cfg.delegation.allow_peer_delegation = true;
        cfg.acp.auto_approve_permissions = true;
        cfg.acp.agy = AcpCommandSpec {
            program: "python3".into(),
            args: vec![prop_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.acp.codex = AcpCommandSpec {
            program: "python3".into(),
            args: vec![run_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        let delivered: Arc<std::sync::Mutex<Vec<checks::CheckFollowup>>> = Arc::default();
        {
            let sink = Arc::clone(&delivered);
            *state.checks.followup_hook.lock().unwrap() =
                Some(Box::new(move |f: &checks::CheckFollowup| sink.lock().unwrap().push(f.clone())));
        }

        let proposer = state.config_snapshot().roles[0].clone();
        let inv = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Proposer"),
                "@Proposer delegate concurrently",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();

        let prop_msg = tokio::time::timeout(
            Duration::from_secs(20),
            dispatch::run_role_dispatch(
                state.clone(),
                "main".into(),
                inv.id,
                proposer,
                "@Proposer delegate concurrently".into(),
                vec![],
                None,
                None,
            ),
        )
        .await
        .expect("parent turn hung")
        .unwrap();
        assert_eq!(
            prop_msg.content, "saw child concurrently",
            "delegated Runner must start while Proposer is still running in the shared worktree"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while state.worktree_locks.is_locked("thread-main") {
            assert!(tokio::time::Instant::now() < deadline, "worktree lock leaked");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(state.active_runs.lock().unwrap().is_empty());

        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- P0-B: stale upstream session (404 NOT_FOUND) recovery ----

    #[test]
    fn detects_stale_session_not_found() {
        use dispatch::is_stale_session_not_found as stale;
        let upstream = "⚠ NOT_FOUND (code 404): Requested entity was not found.";
        assert!(stale(None, upstream));
        assert!(stale(Some(upstream), ""));
        assert!(stale(Some("ACP error: code 404"), "partial text"));
        assert!(stale(Some("requested entity was not found"), ""));
        assert!(!stale(None, ""));
        assert!(!stale(Some("rate limited (429)"), ""));
        assert!(!stale(None, "Fixed the bug; tests pass."));
        // A long, real answer that merely discusses 404s is not a stale session.
        let long = format!("{} {}", "Handled the endpoint's NOT_FOUND / 404 path.", "x".repeat(800));
        assert!(!stale(None, &long));
        // Short, legitimate answers that mention a 404 are not provider errors.
        for ok in [
            "The endpoint correctly returns status code 404 for a missing record.",
            "Fixed: GET /items/9 now returns NOT_FOUND (404) instead of 500.",
            "404 handling is done; NOT_FOUND is returned for missing ids.",
            "Error handling: a 404 now maps to NOT_FOUND.",
        ] {
            assert!(!stale(None, ok), "{ok}");
        }
        assert!(stale(None, "Error: NOT_FOUND (code 404): Requested entity was not found."));
        assert!(stale(None, "Requested entity was not found."));
        assert!(stale(None, "  ⚠️ NOT_FOUND (code 404): Requested entity was not found  \n"));
        // Anything beyond the bare provider error never matches (review #163).
        for ok in [
            "`NOT_FOUND` is the correct enum value for missing records.",
            "NOT_FOUND\nbut then\nI kept going\nand fixed it",
            "NOT_FOUND is returned for missing ids now.",
            "Requested entity was not found is what users see; kept it.",
            "**NOT_FOUND (code 404): Requested entity was not found.**",
        ] {
            assert!(!stale(None, ok), "{ok}");
            assert!(dispatch::turn_made_progress(ok, 0), "{ok}");
        }

        assert!(!dispatch::turn_made_progress("", 0));
        assert!(!dispatch::turn_made_progress(upstream, 0));
        assert!(dispatch::turn_made_progress("", 1));
        assert!(dispatch::turn_made_progress("Working on it", 0));
    }

    #[test]
    fn stale_session_action_retries_once_only_for_resumed_sessions() {
        use dispatch::{stale_session_action as act, StaleSessionAction as A, StaleSessionCheck};
        let base = StaleSessionCheck {
            stale: true,
            continue_mode: true,
            session_was_fresh: false,
            already_retried: false,
            made_progress: false,
            cancelled: false,
        };
        assert_eq!(act(base), A::Retry);
        assert_eq!(act(StaleSessionCheck { stale: false, ..base }), A::None);
        assert_eq!(act(StaleSessionCheck { already_retried: true, ..base }), A::Hint);
        assert_eq!(act(StaleSessionCheck { session_was_fresh: true, ..base }), A::Hint);
        assert_eq!(act(StaleSessionCheck { made_progress: true, ..base }), A::Evict);
        assert_eq!(act(StaleSessionCheck { cancelled: true, ..base }), A::Evict);
        assert_eq!(act(StaleSessionCheck { continue_mode: false, ..base }), A::Evict);
    }

    #[test]
    fn rate_limit_detection_retry_after_and_failover_gating() {
        use dispatch::{
            extract_retry_after_ms, is_rate_limit_or_quota_error, should_auto_failover_rate_limit,
            turn_made_non_error_progress, RateLimitFailoverCheck,
        };

        assert!(is_rate_limit_or_quota_error(Some("HTTP 429 Too Many Requests"), ""));
        assert!(is_rate_limit_or_quota_error(Some("RESOURCE_EXHAUSTED: quota exceeded"), ""));
        assert!(is_rate_limit_or_quota_error(None, "Error 429: rate limit exceeded, try again in 45s"));
        assert!(is_rate_limit_or_quota_error(None, "5-hour usage limit reached"));
        // Normal prose mentioning 429 or multi-paragraph responses must not false-positive.
        assert!(!is_rate_limit_or_quota_error(None, "Updated handler.\n\nNow returns HTTP 429 on abuse."));
        assert!(!is_rate_limit_or_quota_error(None, "```rs\nconst CODE: u16 = 429;\n```"));
        assert!(!is_rate_limit_or_quota_error(Some("line 14290 syntax error"), ""));

        assert_eq!(extract_retry_after_ms(Some("Retry-After: 45"), ""), Some(45_000));
        assert_eq!(extract_retry_after_ms(Some("try again in 2m"), ""), Some(120_000));
        // Clamped to [30s, 600s].
        assert_eq!(extract_retry_after_ms(Some("retry after 5s"), ""), Some(30_000));
        assert_eq!(extract_retry_after_ms(Some("retry after 30m"), ""), Some(600_000));
        assert_eq!(extract_retry_after_ms(Some("generic 429"), ""), None);

        assert!(!turn_made_non_error_progress("Error 429: rate limit exceeded", 0, true));
        assert!(turn_made_non_error_progress("I started editing...", 0, true));
        assert!(turn_made_non_error_progress("", 1, true));

        let base = RateLimitFailoverCheck {
            rate_limited: true,
            policy_enabled: true,
            already_retried: false,
            explicit_binding_pinned: false,
            made_text_or_tool_progress: false,
            cancelled: false,
        };
        assert!(should_auto_failover_rate_limit(base));
        assert!(!should_auto_failover_rate_limit(RateLimitFailoverCheck { policy_enabled: false, ..base }));
        assert!(!should_auto_failover_rate_limit(RateLimitFailoverCheck { already_retried: true, ..base }));
        assert!(!should_auto_failover_rate_limit(RateLimitFailoverCheck { explicit_binding_pinned: true, ..base }));
        assert!(!should_auto_failover_rate_limit(RateLimitFailoverCheck { made_text_or_tool_progress: true, ..base }));
        assert!(!should_auto_failover_rate_limit(RateLimitFailoverCheck { cancelled: true, ..base }));
    }

    #[tokio::test]
    async fn stale_session_404_evicts_and_retries_once_on_fresh_session() {
        let root = std::env::temp_dir().join(format!("args0-stale-404-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        let mock_state = root.join("mock_state");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&mock_state).unwrap();
        run_git(&repo, &["init"]);
        std::fs::write(repo.join("README.md"), "# stale\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(
            &repo,
            &["-c", "user.name=test", "-c", "user.email=test@example.com", "commit", "-m", "init"],
        );

        // Each process answers its 2nd prompt (the resumed session) with the upstream 404;
        // with `always404` present every prompt fails. Session ids count processes.
        let mock_script = root.join("stale_acp.py");
        std::fs::write(
            &mock_script,
            r#"import json, os, sys
state_dir = os.environ["MOCK_STATE"]
sid = None
prompts = 0
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        emit({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}})
    elif m == "session/new":
        counter = os.path.join(state_dir, "sessions")
        n = int(open(counter).read()) + 1 if os.path.exists(counter) else 1
        open(counter, "w").write(str(n))
        sid = f"s-{n}"
        emit({"jsonrpc":"2.0","id":rid,"result":{"sessionId":sid}})
    elif m == "session/prompt":
        prompts += 1
        if os.path.exists(os.path.join(state_dir, "always404")) or prompts == 2:
            text = "⚠ NOT_FOUND (code 404): Requested entity was not found."
        else:
            text = f"ok from {sid}"
        emit({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}}})
        emit({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}})
    elif rid is not None:
        # e.g. session/set_model for the role's configured model
        emit({"jsonrpc":"2.0","id":rid,"result":{}})
"#,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.acp.agy = AcpCommandSpec {
            program: "python3".into(),
            args: vec![mock_script.to_string_lossy().into_owned()],
            env: HashMap::from([(
                "MOCK_STATE".to_string(),
                mock_state.to_string_lossy().into_owned(),
            )]),
        };
        cfg.roles = vec![Role {
            name: "Proposer".into(),
            provider: AcpProvider::Agy,
            model: Some("gone-model".into()),
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: RoleClass::Worker,
            default_mode: SessionMode::Continue,
            git_policy: GitPolicy::ReviewGated,
            worktree_scope: None,
            default_lease: None,
            kernel_access: false,
            want_verdict: false,
            verdict_schema: None,
            can_record: false,
            can_search_records: false,
            can_delegate: false,
            auto_approve_permissions: Some(true),
            runner_node: None,
            standing_discipline: "Be concise.".into(),
            packs: Vec::new(),
            tool_isolation: None,
            models: Vec::new(),
            review_strategy: None,
            routing: args0_core::models::RoleRoutingPolicy::default(),
        }];
        cfg.mcp.enabled = false;

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let mut state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        state.agents_dir = root.join("agents");
        let role = state.config_snapshot().roles[0].clone();

        let turn = |text: &'static str| {
            let state = state.clone();
            let role = role.clone();
            async move {
                let inv = state
                    .store
                    .insert_message(
                        "main",
                        MessageKind::Invocation,
                        Some("Proposer"),
                        text,
                        &[],
                        None,
                        None,
                        None,
                        &HashMap::new(),
                    )
                    .unwrap();
                let m = tokio::time::timeout(
                    Duration::from_secs(15),
                    dispatch::run_role_dispatch(
                        state.clone(),
                        "main".into(),
                        inv.id,
                        role,
                        text.into(),
                        vec![],
                        None,
                        None,
                    ),
                )
                .await
                .expect("turn hung")
                .unwrap();
                m
            }
        };
        let sessions_spawned =
            || std::fs::read_to_string(mock_state.join("sessions")).unwrap_or_default();

        let first = turn("@Proposer first").await;
        assert_eq!(first.content, "ok from s-1");
        assert_eq!(sessions_spawned(), "1");

        // The pooled session answers 404: it is evicted and the turn retried once on a
        // freshly spawned session, transparently.
        let second = turn("@Proposer second").await;
        assert_eq!(second.content, "ok from s-2");
        assert_eq!(sessions_spawned(), "2");
        let saved = state
            .store
            .get_agent_session("main", "Proposer", "default")
            .unwrap()
            .unwrap();
        assert_eq!(saved.acp_session_id, "s-2");

        // When the fresh session also returns 404, the result carries an actionable hint
        // and the broken session is neither pooled nor persisted.
        std::fs::write(mock_state.join("always404"), "").unwrap();
        let third = turn("@Proposer third").await;
        assert_eq!(sessions_spawned(), "3", "exactly one retry");
        assert!(third.content.contains("NOT_FOUND (code 404)"), "{}", third.content);
        assert!(
            third.content.contains("even on a fresh ACP session")
                && third.content.contains("gone-model"),
            "{}",
            third.content
        );
        assert!(state
            .store
            .get_agent_session("main", "Proposer", "default")
            .unwrap()
            .is_none());

        // The next turn starts a new session instead of reusing the dead one.
        std::fs::remove_file(mock_state.join("always404")).unwrap();
        let fourth = turn("@Proposer fourth").await;
        assert_eq!(fourth.content, "ok from s-4");

        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- Per-thread FIFO queue for user messages sent while a turn is running ----

    #[tokio::test]
    async fn user_messages_sent_while_busy_run_in_fifo_order_with_edit_and_cancel() {
        let root = std::env::temp_dir().join(format!("args0-thread-queue-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init"]);
        std::fs::write(repo.join("README.md"), "# queue\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(
            &repo,
            &["-c", "user.name=test", "-c", "user.email=test@example.com", "commit", "-m", "init"],
        );

        let mock_script = root.join("slow_acp.py");
        std::fs::write(
            &mock_script,
            r#"import json, sys, time
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        emit({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}})
    elif m == "session/new":
        emit({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"q-sess"}})
    elif m == "session/prompt":
        time.sleep(0.5)
        emit({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"q-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}})
        emit({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}})
    elif rid is not None:
        emit({"jsonrpc":"2.0","id":rid,"result":{}})
"#,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.mcp.enabled = false;
        cfg.acp.agy = AcpCommandSpec {
            program: "python3".into(),
            args: vec![mock_script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.roles = vec![Role {
            name: "Proposer".into(),
            provider: AcpProvider::Agy,
            model: None,
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: RoleClass::Worker,
            default_mode: SessionMode::Continue,
            git_policy: GitPolicy::ReviewGated,
            worktree_scope: None,
            default_lease: None,
            kernel_access: false,
            want_verdict: false,
            verdict_schema: None,
            can_record: false,
            can_search_records: false,
            can_delegate: false,
            auto_approve_permissions: Some(true),
            runner_node: None,
            standing_discipline: "Be concise.".into(),
            packs: Vec::new(),
            tool_isolation: None,
            models: Vec::new(),
            review_strategy: None,
            routing: args0_core::models::RoleRoutingPolicy::default(),
        }];
        cfg.default_role = "Proposer".into();

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let mut state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        state.agents_dir = root.join("agents");
        let mut rx = state.tx.subscribe();

        let submit = |text: &str| {
            dispatch::submit_user_dispatch(
                state.clone(),
                "main".into(),
                text.into(),
                None,
                None,
                None,
                true,
            )
        };
        let invocations = || {
            let mut msgs = state.store.list_messages(Some("main"), 100).unwrap();
            msgs.sort_by_key(|m| m.id);
            msgs
        };

        // The first message runs immediately; the rest arrive while it is busy.
        submit("@Proposer first");
        submit("@Proposer second");
        submit("@Proposer third");
        submit("@Proposer fourth");
        let queued: Vec<String> =
            state.thread_queue.list("main").1.into_iter().map(|q| q.content).collect();
        assert_eq!(queued, ["@Proposer second", "@Proposer third", "@Proposer fourth"]);
        // Queued messages are not persisted until they run.
        let persisted: Vec<String> = invocations()
            .into_iter()
            .filter(|m| m.kind == MessageKind::Invocation)
            .map(|m| m.content)
            .collect();
        assert_eq!(persisted, ["@Proposer first"]);

        let mut saw_queue_event = false;
        while let Ok(raw) = rx.try_recv() {
            let v: Value = serde_json::from_str(&raw).unwrap();
            if v["type"] == "queue_updated" && v["conversation_id"] == "main" {
                saw_queue_event = true;
            }
        }
        assert!(saw_queue_event, "queue changes must be broadcast");

        // Edit and cancel while waiting.
        let ids: Vec<String> = state.thread_queue.list("main").1.into_iter().map(|q| q.id).collect();
        assert_eq!(
            state.thread_queue.update(&ids[1], "@Proposer third (edited)".into()),
            Some("main".to_string())
        );
        assert!(state.thread_queue.remove(&ids[0]).is_some());

        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let results = invocations()
                .into_iter()
                .filter(|m| m.kind == MessageKind::Result)
                .count();
            if results >= 3 && !state.thread_queue.is_busy("main") {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "queue did not drain");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // Strictly serialized and in order: each queued message was only persisted (i.e.
        // dispatched) after the previous turn's result.
        let timeline: Vec<(MessageKind, String)> = invocations()
            .into_iter()
            .filter(|m| matches!(m.kind, MessageKind::Invocation | MessageKind::Result))
            .map(|m| (m.kind, m.content))
            .collect();
        assert_eq!(
            timeline,
            vec![
                (MessageKind::Invocation, "@Proposer first".to_string()),
                (MessageKind::Result, "done".to_string()),
                (MessageKind::Invocation, "@Proposer third (edited)".to_string()),
                (MessageKind::Result, "done".to_string()),
                (MessageKind::Invocation, "@Proposer fourth".to_string()),
                (MessageKind::Result, "done".to_string()),
            ]
        );
        assert!(state.thread_queue.snapshot().1.is_empty());

        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- Mid-turn delivery of queued user messages (steering a running turn) ----

    #[test]
    fn mid_turn_injection_rules() {
        use dispatch::{mid_turn_injection as inj, mid_turn_injection_for_run as inj_run};
        use thread_queue::{Injection, QueuedMessage};
        let m = |content: &str| QueuedMessage {
            id: "x".into(),
            conversation_id: "t".into(),
            content: content.into(),
            explicit_roles: None,
            mode: None,
            runner_node: None,
            tier: None,
            binding_id: None,
            attachments: Vec::new(),
            queued_at: 0,
            deliver_mid_turn: true,
            seq: 0,
            scratch: None,
            conversation_incarnation: None,
        };
        assert_eq!(inj(&m("@Coder also fix X"), "Coder", "Planner"), Injection::Deliver);
        assert_eq!(inj(&m("@coder lowercase"), "Coder", "Planner"), Injection::Deliver);
        // No role token: goes to the default role.
        assert_eq!(inj(&m("plain text"), "Coder", "Coder"), Injection::Deliver);
        assert_eq!(inj(&m("plain text"), "Coder", "Planner"), Injection::Skip);
        assert_eq!(inj(&m("@Reviewer look"), "Coder", "Planner"), Injection::Skip);
        // Addressed to the running role but must run as its own turn.
        assert_eq!(inj(&m("@Coder and @Reviewer both"), "Coder", "Planner"), Injection::Block);
        let mut fresh = m("@Coder redo");
        fresh.mode = Some(SessionMode::Fresh);
        assert_eq!(inj(&fresh, "Coder", "Planner"), Injection::Block);
        let mut cont = m("@Coder continue");
        cont.mode = Some(SessionMode::Continue);
        assert_eq!(inj(&cont, "Coder", "Planner"), Injection::Deliver);
        let mut remote = m("@Coder remote");
        remote.runner_node = Some("gpu".into());
        assert_eq!(inj(&remote, "Coder", "Planner"), Injection::Block);
        let mut off = m("@Coder later");
        off.deliver_mid_turn = false;
        assert_eq!(inj(&off, "Coder", "Planner"), Injection::Block);
        let mut explicit = m("Regarding #3: yes");
        explicit.explicit_roles = Some(vec!["@Coder".into()]);
        assert_eq!(inj(&explicit, "Coder", "Planner"), Injection::Deliver);

        // Tier / binding_id mismatch blocks mid-turn injection; matching delivers.
        let mut heavy_msg = m("@Coder escalate");
        heavy_msg.tier = Some(args0_core::models::ModelTier::Heavy);
        assert_eq!(
            inj_run(
                &heavy_msg,
                "Coder",
                Some("hydrogen"),
                Some(args0_core::models::ModelTier::Light),
                "Planner"
            ),
            Injection::Block
        );
        assert_eq!(
            inj_run(
                &heavy_msg,
                "Coder",
                Some("carbon"),
                Some(args0_core::models::ModelTier::Heavy),
                "Planner"
            ),
            Injection::Deliver
        );
        let mut opus_msg = m("@Coder use opus");
        opus_msg.binding_id = Some("opus".into());
        assert_eq!(
            inj_run(
                &opus_msg,
                "Coder",
                Some("hydrogen"),
                Some(args0_core::models::ModelTier::Light),
                "Planner"
            ),
            Injection::Block
        );
        assert_eq!(
            inj_run(
                &opus_msg,
                "Coder",
                Some("OPUS"),
                Some(args0_core::models::ModelTier::Standard),
                "Planner"
            ),
            Injection::Deliver
        );
    }

    #[tokio::test]
    async fn queued_messages_are_delivered_mid_turn_via_tool_results() {
        let root = std::env::temp_dir().join(format!("args0-mid-turn-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        let sync = root.join("sync");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&sync).unwrap();
        run_git(&repo, &["init"]);
        std::fs::write(repo.join("README.md"), "# steer\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(
            &repo,
            &["-c", "user.name=test", "-c", "user.email=test@example.com", "commit", "-m", "init"],
        );

        // Turn 1 waits for `ready`, calls ledger_search, signals `after_tool`, waits for
        // `go`, then calls check_user_messages. Later turns just call ledger_search. Each
        // turn replies with what the tools returned.
        let script = root.join("steer_acp.py");
        std::fs::write(
            &script,
            r#"import json, os, sys, time, urllib.request
sync = os.environ["SYNC_DIR"]
endpoint = token = None
prompts = 0
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def wait_for(name):
    deadline = time.time() + 20
    while not os.path.exists(os.path.join(sync, name)):
        if time.time() > deadline:
            raise SystemExit("timed out waiting for " + name)
        time.sleep(0.02)
def call(rpc_id, name, args):
    req = urllib.request.Request(endpoint, data=json.dumps({"jsonrpc":"2.0","id":rpc_id,"method":"tools/call","params":{"name":name,"arguments":args}}).encode(),
        headers={"Content-Type":"application/json","Authorization":f"Bearer {token}"}, method="POST")
    with urllib.request.urlopen(req, timeout=20) as r:
        return json.loads(r.read().decode())["result"]
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        emit({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}})
    elif m == "session/new":
        srv = msg["params"]["mcpServers"][0]
        endpoint = srv["args"][srv["args"].index("--endpoint") + 1]
        token = {e["name"]: e["value"] for e in srv["env"]}["ARGS0_MCP_TOKEN"]
        emit({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"steer"}})
    elif m == "session/prompt":
        prompts += 1
        out = {"turn": prompts}
        if prompts == 1:
            wait_for("ready")
        res = call(1, "ledger_search", {"query": "anything"})
        out["blocks"] = [c["text"] for c in res["content"]]
        if prompts == 1:
            open(os.path.join(sync, "after_tool"), "w").close()
            wait_for("go")
            inbox = call(2, "check_user_messages", {})
            out["inbox"] = json.loads(inbox["content"][0]["text"])["messages"]
        emit({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"steer","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":json.dumps(out)}}}})
        emit({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}})
    elif rid is not None:
        emit({"jsonrpc":"2.0","id":rid,"result":{}})
"#,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.mcp.enabled = true;
        cfg.acp.auto_approve_permissions = true;
        cfg.acp.agy = AcpCommandSpec {
            program: "python3".into(),
            args: vec![script.to_string_lossy().into_owned()],
            env: HashMap::from([("SYNC_DIR".to_string(), sync.to_string_lossy().into_owned())]),
        };
        cfg.roles = vec![Role {
            name: "Proposer".into(),
            provider: AcpProvider::Agy,
            model: None,
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: RoleClass::Worker,
            default_mode: SessionMode::Continue,
            git_policy: GitPolicy::ReviewGated,
            worktree_scope: None,
            default_lease: None,
            kernel_access: false,
            want_verdict: false,
            verdict_schema: None,
            can_record: false,
            can_search_records: true,
            can_delegate: false,
            auto_approve_permissions: Some(true),
            runner_node: None,
            standing_discipline: "Be concise.".into(),
            packs: Vec::new(),
            tool_isolation: None,
            models: Vec::new(),
            review_strategy: None,
            routing: args0_core::models::RoleRoutingPolicy::default(),
        }];
        cfg.default_role = "Proposer".into();

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let mut state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        state.agents_dir = root.join("agents");

        let submit = |text: &str, deliver: bool| {
            dispatch::submit_user_dispatch(
                state.clone(),
                "main".into(),
                text.into(),
                None,
                None,
                None,
                deliver,
            )
        };
        let wait_file = |name: &str| {
            let path = sync.join(name);
            async move {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
                while !path.exists() {
                    assert!(tokio::time::Instant::now() < deadline, "agent never reached {path:?}");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        };

        submit("@Proposer first", true);
        submit("@Proposer also handle the empty input case", true);
        std::fs::write(sync.join("ready"), "").unwrap();
        wait_file("after_tool").await;
        // Arrives between two tool calls: picked up by check_user_messages.
        submit("@Proposer and keep the public API unchanged", true);
        // Opted out of mid-turn delivery: must run as its own next turn.
        submit("@Proposer later: write the changelog", false);
        std::fs::write(sync.join("go"), "").unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let msgs = loop {
            let mut msgs = state.store.list_messages(Some("main"), 100).unwrap();
            msgs.sort_by_key(|m| m.id);
            let results = msgs.iter().filter(|m| m.kind == MessageKind::Result).count();
            if results >= 2 && !state.thread_queue.is_busy("main") {
                break msgs;
            }
            assert!(tokio::time::Instant::now() < deadline, "turns did not finish");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };

        let results: Vec<Value> = msgs
            .iter()
            .filter(|m| m.kind == MessageKind::Result)
            .map(|m| serde_json::from_str(&m.content).unwrap())
            .collect();
        // Turn 1: the first message rode along with the ledger_search result as an extra
        // block; the second was returned by check_user_messages.
        let blocks = results[0]["blocks"].as_array().unwrap();
        assert_eq!(blocks.len(), 2, "{blocks:?}");
        let notice = blocks[1].as_str().unwrap();
        assert!(notice.starts_with("[args0 user message]"), "{notice}");
        assert!(notice.contains("@Proposer also handle the empty input case"));
        assert!(!notice.contains("changelog"));
        assert_eq!(
            results[0]["inbox"],
            serde_json::json!(["@Proposer and keep the public API unchanged"])
        );
        // Turn 2 is the opted-out message; nothing left to deliver.
        assert_eq!(results[1]["turn"], 2);
        assert_eq!(results[1]["blocks"].as_array().unwrap().len(), 1);

        // Thread history: delivered messages are recorded as notes inside turn 1, and only
        // the opted-out message became its own invocation.
        let timeline: Vec<(MessageKind, String, Option<String>)> = msgs
            .iter()
            .filter(|m| m.kind != MessageKind::Result)
            .map(|m| {
                (
                    m.kind.clone(),
                    m.content.clone(),
                    m.meta.get("delivered_via").and_then(Value::as_str).map(String::from),
                )
            })
            .collect();
        assert_eq!(
            timeline,
            vec![
                (MessageKind::Invocation, "@Proposer first".into(), None),
                (
                    MessageKind::Note,
                    "@Proposer also handle the empty input case".into(),
                    Some("ledger_search".into())
                ),
                (
                    MessageKind::Note,
                    "@Proposer and keep the public API unchanged".into(),
                    Some("check_user_messages".into())
                ),
                (MessageKind::Invocation, "@Proposer later: write the changelog".into(), None),
            ]
        );
        let first_result_id = msgs.iter().find(|m| m.kind == MessageKind::Result).unwrap().id;
        assert!(msgs
            .iter()
            .filter(|m| m.kind == MessageKind::Note)
            .all(|n| n.id < first_result_id && n.meta["delivered_to_role"] == "Proposer"));
        assert!(state.thread_queue.snapshot().1.is_empty());

        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- Review #157 regressions ----

    fn test_state(root: &std::path::Path) -> AppState {
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init"]);
        std::fs::write(repo.join("README.md"), "# t\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(
            &repo,
            &["-c", "user.name=test", "-c", "user.email=test@example.com", "commit", "-m", "init"],
        );
        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.default_role = "Coder".into();
        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let mut state = AppState::new(repo, cfg, store, blobs, worktrees);
        state.agents_dir = root.join("agents");
        state
    }

    fn fake_run(state: &AppState, run_id: &str, role: &str, cold: bool) -> tokio::sync::watch::Sender<bool> {
        let view: state::ActiveRunView = serde_json::from_value(serde_json::json!({
            "run_id": run_id, "conversation_id": "main", "invocation_id": 1, "role": role,
            "provider": "agy", "session_mode": "continue", "worktree": "thread-main",
            "status": "running", "text": "", "thinking": "", "tool_calls": [],
            "cold_reviewer_enforced": cold, "started_at": 0
        }))
        .unwrap();
        let (tx, _rx) = tokio::sync::watch::channel(false);
        let ret = tx.clone();
        assert!(!state.register_active_run(
            run_id,
            state::ActiveRunState {
                view,
                cancel_tx: tx,
                delegations: Vec::new(),
                child_message_ids: Vec::new(),
                before_tree: None,
                turn_start_disk_tree: None,
                git_commits: Vec::new(),
                escalation_request: None,
                evidenced_write_paths: HashMap::new(),
                pre_transfer_diffs: Vec::new(),
                lease_violations: Vec::new(),
            },
        ));
        ret
    }

    fn coder_role() -> Role {
        let mut r = ProjectConfig::default_for_project(std::path::Path::new("/tmp")).roles[0].clone();
        r.name = "Coder".into();
        r.can_search_records = true;
        r
    }

    fn queue_one(state: &AppState, content: &str) {
        // The thread is busy (a fake run is in flight), so this only queues.
        state.thread_queue.enter("main");
        dispatch::submit_user_dispatch(state.clone(), "main".into(), content.into(), None, None, None, true);
    }

    fn mid_turn_notes(state: &AppState) -> Vec<args0_core::models::Message> {
        state
            .store
            .list_messages(Some("main"), 100)
            .unwrap()
            .into_iter()
            .filter(|m| m.meta.get("mid_turn_delivery") == Some(&Value::Bool(true)))
            .collect()
    }

    #[tokio::test]
    async fn mid_turn_delivery_is_only_final_once_confirmed() {
        let root = std::env::temp_dir().join(format!("args0-mtd-ack-{}", Uuid::new_v4()));
        let state = test_state(&root);
        let coder = coder_role();
        let _run = fake_run(&state, "run-1", "Coder", false);
        queue_one(&state, "@Coder first");
        queue_one(&state, "@Coder second");

        // Claimed but never sent (dropped): back at the front of the queue, nothing recorded.
        let d = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-1", "ledger_search").unwrap();
        assert!(state.thread_queue.list("main").1.is_empty());
        assert!(d.notice().contains("ledger_get"));
        drop(d);
        let left: Vec<String> = state.thread_queue.list("main").1.into_iter().map(|m| m.content).collect();
        assert_eq!(left, ["@Coder first", "@Coder second"]);
        assert!(mid_turn_notes(&state).is_empty());

        // The HTTP body confirms only when it is actually handed out.
        let d = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-1", "ledger_search").unwrap();
        let resp = mcp::delivery_ack_response(&serde_json::json!({"ok": 1}), &serde_json::json!({"plain": 1}), d);
        drop(resp); // client gone before the body was sent
        assert_eq!(state.thread_queue.list("main").1.len(), 2);
        assert!(mid_turn_notes(&state).is_empty());

        let d = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-1", "check_user_messages").unwrap();
        let resp = mcp::delivery_ack_response(&serde_json::json!({"ok": 1}), &serde_json::json!({"plain": 1}), d);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], br#"{"ok":1}"#);
        assert!(state.thread_queue.list("main").1.is_empty());
        let notes = mid_turn_notes(&state);
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].content, "@Coder first");
        assert_eq!(notes[0].meta["delivered_via"], "check_user_messages");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn unconfirmed_delivery_is_requeued_when_its_run_ends() {
        let root = std::env::temp_dir().join(format!("args0-mtd-end-{}", Uuid::new_v4()));
        let state = test_state(&root);
        let coder = coder_role();
        let _run = fake_run(&state, "run-1", "Coder", false);
        queue_one(&state, "@Coder late");

        let d = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-1", "ledger_search").unwrap();
        // The run ends (e.g. it was cancelled) before the result went out.
        let removed = state.active_runs.lock().unwrap().remove("run-1");
        assert!(removed.is_some());
        for r in state.thread_queue.release_run_claims("run-1") {
            assert_eq!(r.conversation_id.as_deref(), Some("main"));
        }
        assert_eq!(state.thread_queue.list("main").1.len(), 1);
        // A late confirmation (late HTTP body / remote callback) records nothing.
        d.confirm();
        assert!(mid_turn_notes(&state).is_empty());
        assert_eq!(state.thread_queue.list("main").1.len(), 1);
        // And a run that has ended can't claim at all.
        assert!(dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-1", "x").is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn mid_turn_delivery_refuses_cancelled_ambiguous_and_cold_runs() {
        let root = std::env::temp_dir().join(format!("args0-mtd-guard-{}", Uuid::new_v4()));
        let state = test_state(&root);
        let coder = coder_role();
        let run1 = fake_run(&state, "run-1", "Coder", false);
        queue_one(&state, "@Coder steer");

        // Cancelled run: nothing claimed, including via check_user_messages.
        run1.send_replace(true);
        assert!(dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-1", "check_user_messages").is_none());
        run1.send_replace(false);

        // Two concurrent @Coder runs (e.g. a delegated child): ambiguous, stays queued.
        let _run2 = fake_run(&state, "run-2", "coder", false);
        assert!(dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-1", "x").is_none());
        state.active_runs.lock().unwrap().remove("run-2");

        // Cold reviewer runs never receive mid-turn messages.
        state.active_runs.lock().unwrap().remove("run-1");
        let _cold = fake_run(&state, "run-cold", "Coder", true);
        assert!(dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-cold", "x").is_none());
        assert_eq!(state.thread_queue.list("main").1.len(), 1);

        // No `ledger_get` hint for roles that can't use it.
        state.active_runs.lock().unwrap().remove("run-cold");
        let _run3 = fake_run(&state, "run-3", "Coder", false);
        let mut no_ledger = coder.clone();
        no_ledger.can_search_records = false;
        let d = dispatch::claim_mid_turn_messages(&state, "main", &no_ledger, "run-3", "x").unwrap();
        assert!(!d.notice().contains("ledger_get"));
        d.confirm();

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn cancel_before_child_registers_stops_it_before_the_agent_starts() {
        let root = std::env::temp_dir().join(format!("args0-precancel-{}", Uuid::new_v4()));
        let mut state = test_state(&root);
        let marker = root.join("prompted");
        let script = root.join("never_prompt.py");
        std::fs::write(
            &script,
            format!(
                r#"import json, sys
for raw in sys.stdin:
    msg = json.loads(raw)
    m, rid = msg.get("method"), msg.get("id")
    if m == "session/prompt":
        open({marker:?}, "w").close()
    if rid is not None:
        res = {{"protocolVersion": 1, "agentCapabilities": {{}}}} if m == "initialize" else ({{"sessionId": "s"}} if m == "session/new" else {{"stopReason": "end_turn"}})
        sys.stdout.write(json.dumps({{"jsonrpc": "2.0", "id": rid, "result": res}}) + "\n")
        sys.stdout.flush()
"#,
                marker = marker.to_string_lossy()
            ),
        )
        .unwrap();
        {
            let mut cfg = state.config.write().unwrap();
            cfg.mcp.enabled = false;
            cfg.acp.agy = AcpCommandSpec {
                program: "python3".into(),
                args: vec![script.to_string_lossy().into_owned()],
                env: HashMap::new(),
            };
        }
        state.agents_dir = root.join("agents");
        let mut role = state.config_snapshot().roles[0].clone();
        role.provider = AcpProvider::Agy;
        role.model = None;

        // The parent is cancelled while the child is still waiting to start (not yet in
        // active_runs): the cancel must be kept, not lost.
        state.cancel_run_or_defer("child-run");
        let inv = state
            .store
            .insert_message("main", MessageKind::Invocation, Some(&role.name), "child work", &[], None, None, None, &HashMap::new())
            .unwrap();
        let msg = tokio::time::timeout(
            Duration::from_secs(15),
            dispatch::run_role_dispatch_with_provenance(
                state.clone(),
                "main".into(),
                inv.id,
                role,
                "child work".into(),
                vec![],
                None,
                None,
                args0_core::interaction::DelegationProvenance::default(),
                Some("child-run".into()),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(msg.content.starts_with("[Cancelled]"), "{}", msg.content);
        assert!(!marker.exists(), "the agent must never be prompted");
        assert!(state.active_runs.lock().unwrap().is_empty());
        assert!(state.pending_cancels.lock().unwrap().is_empty());

        // A deferred cancel for a run that never starts doesn't leak.
        state.cancel_run_or_defer("ghost");
        state.forget_pending_cancel("ghost");
        assert!(state.pending_cancels.lock().unwrap().is_empty());

        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn parent_finalization_links_children_that_finished_in_between() {
        let root = std::env::temp_dir().join(format!("args0-reconcile-{}", Uuid::new_v4()));
        let state = test_state(&root);
        let mut meta = HashMap::new();
        meta.insert("parent_run_id".to_string(), Value::String("parent-run".into()));
        // Child result persisted after the parent left active_runs, before it was saved.
        let child = state
            .store
            .insert_message("main", MessageKind::Result, Some("Coder"), "child done", &[], None, None, None, &meta)
            .unwrap();
        let unrelated = state
            .store
            .insert_message("main", MessageKind::Result, Some("Coder"), "other", &[], None, None, None, &HashMap::new())
            .unwrap();
        // A busy thread: the child is far outside any "recent N messages" window.
        for i in 0..600 {
            state
                .store
                .insert_message("main", MessageKind::Note, None, &format!("filler {i}"), &[], None, None, None, &HashMap::new())
                .unwrap();
        }
        let parent = state
            .store
            .insert_message("main", MessageKind::Result, Some("Planner"), "parent done", &[], None, None, None, &HashMap::new())
            .unwrap();
        dispatch::reconcile_child_links(&state, "main", "parent-run", parent.id);
        let child = state.store.get_message(child.id).unwrap().unwrap();
        assert_eq!(child.delegated_by_message_id, Some(parent.id));
        let unrelated = state.store.get_message(unrelated.id).unwrap().unwrap();
        assert_eq!(unrelated.delegated_by_message_id, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn mid_turn_question_stays_visible_on_active_run_before_turn_ends() {
        use args0_core::interaction::{QuestionOption, QuestionPrompt, QuestionResponse};

        let root = std::env::temp_dir().join(format!("args0-live-qa-{}", Uuid::new_v4()));
        let state = test_state(&root);
        let cancel_tx = fake_run(&state, "run-qa", "Coder", false);
        let mut rx = state.tx.subscribe();

        let prompt1 = QuestionPrompt {
            id: "q1".into(),
            question: "Which mode should we use?".into(),
            context: None,
            options: vec![
                QuestionOption {
                    id: "opt_a".into(),
                    label: "Option A".into(),
                    description: None,
                    recommended: true,
                },
                QuestionOption {
                    id: "opt_b".into(),
                    label: "Option B".into(),
                    description: None,
                    recommended: false,
                },
            ],
            multi_select: false,
            allow_other: true,
            other_placeholder: None,
        };

        let state_q1 = state.clone();
        let prompt1_c = prompt1.clone();
        let cancel_rx1 = cancel_tx.subscribe();
        let q1_task = tokio::spawn(async move {
            dispatch::resolve_question(
                &state_q1,
                "run-qa",
                "main",
                "Coder",
                "mcp_ask_user",
                prompt1_c,
                cancel_rx1,
            )
            .await
        });

        let req_id1 = loop {
            let raw = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let ev: Value = serde_json::from_str(&raw).unwrap();
            if ev["type"] == "question_request" {
                break ev["question"]["request_id"].as_str().unwrap().to_string();
            }
        };

        let api_res = api::resolve_pending_question(
            &state,
            &req_id1,
            vec!["opt_a".into()],
            vec![],
            None,
            false,
        )
        .unwrap();
        assert_eq!(api_res["status"], "answered");

        let resolved_ev = loop {
            let raw = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let ev: Value = serde_json::from_str(&raw).unwrap();
            if ev["type"] == "question_resolved" && ev["request_id"] == req_id1 {
                break ev;
            }
        };
        assert_eq!(resolved_ev["run_id"], "run-qa");
        assert_eq!(resolved_ev["qa"]["request_id"], req_id1);
        assert_eq!(resolved_ev["qa"]["source"], "mcp_ask_user");
        assert_eq!(resolved_ev["qa"]["response"]["status"], "answered");
        assert_eq!(
            resolved_ev["qa"]["response"]["selected_labels"],
            serde_json::json!(["Option A"])
        );

        let snap = state.snapshot_active_runs();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].qa_interactions.len(), 1);
        assert_eq!(snap[0].qa_interactions[0].request_id, req_id1);

        let sync = api::build_sync_pending_event(&state, false);
        assert_eq!(
            sync["active_runs"][0]["qa_interactions"][0]["request_id"],
            req_id1
        );

        let resp1 = q1_task.await.unwrap();
        assert_eq!(
            resp1,
            QuestionResponse::Answered {
                selected_ids: vec!["opt_a".into()],
                selected_labels: vec!["Option A".into()],
                other_text: None,
            }
        );
        assert_eq!(state.snapshot_active_runs()[0].qa_interactions.len(), 1);

        // A cancelled question during the active run also broadcasts `qa` and stays visible.
        let prompt2 = QuestionPrompt {
            id: "q2".into(),
            question: "Second question?".into(),
            context: None,
            options: vec![],
            multi_select: false,
            allow_other: true,
            other_placeholder: None,
        };
        let state_q2 = state.clone();
        let cancel_rx2 = cancel_tx.subscribe();
        let q2_task = tokio::spawn(async move {
            dispatch::resolve_question(
                &state_q2,
                "run-qa",
                "main",
                "Coder",
                "mcp_ask_user",
                prompt2,
                cancel_rx2,
            )
            .await
        });

        let req_id2 = loop {
            let raw = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let ev: Value = serde_json::from_str(&raw).unwrap();
            if ev["type"] == "question_request" && ev["question"]["prompt"]["id"] == "q2" {
                break ev["question"]["request_id"].as_str().unwrap().to_string();
            }
        };

        cancel_tx.send(true).unwrap();
        let resp2 = q2_task.await.unwrap();
        assert_eq!(resp2, QuestionResponse::Cancelled);

        let cancel_ev = loop {
            let raw = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let ev: Value = serde_json::from_str(&raw).unwrap();
            if ev["type"] == "question_resolved" && ev["request_id"] == req_id2 {
                break ev;
            }
        };
        assert_eq!(cancel_ev["qa"]["request_id"], req_id2);
        assert_eq!(cancel_ev["qa"]["response"]["status"], "cancelled");

        let final_snap = state.snapshot_active_runs();
        assert_eq!(final_snap[0].qa_interactions.len(), 2);
        assert_eq!(final_snap[0].qa_interactions[0].request_id, req_id1);
        assert_eq!(final_snap[0].qa_interactions[1].request_id, req_id2);
        assert_eq!(
            final_snap[0].qa_interactions[1].response,
            QuestionResponse::Cancelled
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- Review #163 regressions ----

    fn queued_contents(state: &AppState) -> Vec<String> {
        state.thread_queue.list("main").1.into_iter().map(|m| m.content).collect()
    }

    fn end_run(state: &AppState, run_id: &str) {
        // What `remove_active_run` does when a turn finishes.
        state.active_runs.lock().unwrap().remove(run_id);
        state.thread_queue.release_run_claims(run_id);
    }

    #[tokio::test]
    async fn late_http_body_never_carries_a_requeued_message() {
        let root = std::env::temp_dir().join(format!("args0-r163-late-{}", Uuid::new_v4()));
        let state = test_state(&root);
        let coder = coder_role();
        let _run = fake_run(&state, "run-1", "Coder", false);
        queue_one(&state, "@Coder late");

        let d = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-1", "ledger_search").unwrap();
        let resp = mcp::delivery_ack_response(
            &serde_json::json!({"with": d.notice()}),
            &serde_json::json!({"plain": true}),
            d,
        );
        // The run ends before the HTTP stack gets to the body.
        end_run(&state, "run-1");
        assert_eq!(queued_contents(&state), ["@Coder late"]);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert_eq!(text, r#"{"plain":true}"#, "a requeued message must not be sent");
        assert_eq!(queued_contents(&state), ["@Coder late"]);
        assert!(mid_turn_notes(&state).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn transport_failure_after_body_started_requeues() {
        use http_body::Body as _;
        let root = std::env::temp_dir().join(format!("args0-r163-partial-{}", Uuid::new_v4()));
        let state = test_state(&root);
        let coder = coder_role();
        let _run = fake_run(&state, "run-1", "Coder", false);
        queue_one(&state, "@Coder partial");

        let d = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-1", "x").unwrap();
        let resp = mcp::delivery_ack_response(&serde_json::json!({"with": 1}), &serde_json::json!({"plain": 1}), d);
        let mut body = Box::pin(resp.into_body());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        // The data frame is taken, but the stack never comes back for the end of the body
        // (the write failed and the connection was dropped).
        match body.as_mut().poll_frame(&mut cx) {
            std::task::Poll::Ready(Some(Ok(frame))) => {
                assert_eq!(frame.into_data().unwrap(), &br#"{"with":1}"#[..]);
            }
            other => panic!("unexpected poll result: {other:?}"),
        }
        assert!(mid_turn_notes(&state).is_empty(), "not confirmed before the body completes");
        drop(body);
        assert_eq!(queued_contents(&state), ["@Coder partial"]);
        assert!(mid_turn_notes(&state).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn released_deliveries_keep_fifo_order_and_runs_hold_one_claim() {
        let root = std::env::temp_dir().join(format!("args0-r163-fifo-{}", Uuid::new_v4()));
        let state = test_state(&root);
        let coder = coder_role();
        let mut reviewer = coder.clone();
        reviewer.name = "Reviewer".into();
        let _c = fake_run(&state, "run-coder", "Coder", false);
        let _r = fake_run(&state, "run-rev", "Reviewer", false);
        queue_one(&state, "@Coder first");
        queue_one(&state, "@Reviewer second");
        queue_one(&state, "@Coder third");

        let dc = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-coder", "x").unwrap();
        let dr = dispatch::claim_mid_turn_messages(&state, "main", &reviewer, "run-rev", "x").unwrap();
        assert!(queued_contents(&state).is_empty());
        // Dropped in admission order (the case that used to come back reversed)...
        drop(dc);
        drop(dr);
        assert_eq!(queued_contents(&state), ["@Coder first", "@Reviewer second", "@Coder third"]);

        // ...and a run can't open a second claim that would overtake its first.
        let first = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-coder", "x").unwrap();
        queue_one(&state, "@Coder fourth");
        assert!(dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-coder", "x").is_none());
        drop(first);
        assert_eq!(
            queued_contents(&state),
            ["@Coder first", "@Reviewer second", "@Coder third", "@Coder fourth"]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn deleting_a_thread_drops_outstanding_deliveries() {
        let root = std::env::temp_dir().join(format!("args0-r163-clear-{}", Uuid::new_v4()));
        let state = test_state(&root);
        let coder = coder_role();
        let _run = fake_run(&state, "run-1", "Coder", false);
        queue_one(&state, "@Coder cleared");

        let d = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-1", "x").unwrap();
        let resp = mcp::delivery_ack_response(&serde_json::json!({"with": 1}), &serde_json::json!({"plain": 1}), d);
        assert!(state.thread_queue.clear("main"));
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], br#"{"plain":1}"#);
        end_run(&state, "run-1");
        assert!(queued_contents(&state).is_empty(), "cleared messages must not come back");
        assert!(mid_turn_notes(&state).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn remote_reply_sends_only_live_deliveries_and_settles_on_write_result() {
        let root = std::env::temp_dir().join(format!("args0-r163-remote-{}", Uuid::new_v4()));
        let state = test_state(&root);
        let coder = coder_role();
        let _run = fake_run(&state, "run-1", "Coder", false);
        queue_one(&state, "@Coder remote one");

        // Live at write time, write succeeds: notice included and recorded.
        let d = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-1", "ledger_search");
        let reply = dispatch::remote_tool_reply("ledger_search", Ok(serde_json::json!({"hits": 0})), d);
        let (value, delivery) = reply.into_sendable();
        assert!(value["ok"]["args0_user_message"].as_str().unwrap().contains("@Coder remote one"));
        delivery.unwrap().settle(true);
        assert_eq!(mid_turn_notes(&state).len(), 1);

        // Write fails: requeued, nothing recorded.
        queue_one(&state, "@Coder remote two");
        let d = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-1", "x");
        let (_, delivery) = dispatch::remote_tool_reply("x", Err("boom".into()), d).into_sendable();
        delivery.unwrap().settle(false);
        assert_eq!(queued_contents(&state), ["@Coder remote two"]);
        assert_eq!(mid_turn_notes(&state).len(), 1);

        // Released (run ended) while waiting for the writer: the plain result is sent.
        let d = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-1", "check_user_messages");
        let reply = dispatch::remote_tool_reply("check_user_messages", Ok(serde_json::json!({"messages": []})), d);
        assert!(reply.value.to_string().contains("@Coder remote two"));
        end_run(&state, "run-1");
        let (value, delivery) = reply.into_sendable();
        assert!(delivery.is_none());
        assert_eq!(value, serde_json::json!({"ok": {"messages": []}}));
        assert_eq!(queued_contents(&state), ["@Coder remote two"]);
        assert_eq!(mid_turn_notes(&state).len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- Review #169 regressions: the run ends while a delivery is being transmitted ----

    #[tokio::test]
    async fn run_ending_mid_http_body_leaves_the_delivery_to_the_transport() {
        use http_body::Body as _;
        let root = std::env::temp_dir().join(format!("args0-r169-http-{}", Uuid::new_v4()));
        let state = test_state(&root);
        let coder = coder_role();
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let _run = fake_run(&state, "run-1", "Coder", false);

        // Body completes after the run ended: delivered exactly once.
        queue_one(&state, "@Coder partial");
        let d = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-1", "x").unwrap();
        let resp = mcp::delivery_ack_response(&serde_json::json!({"with": 1}), &serde_json::json!({"plain": 1}), d);
        let mut body = Box::pin(resp.into_body());
        match body.as_mut().poll_frame(&mut cx) {
            std::task::Poll::Ready(Some(Ok(frame))) => {
                assert_eq!(frame.into_data().unwrap(), &br#"{"with":1}"#[..]);
            }
            other => panic!("unexpected poll result: {other:?}"),
        }
        end_run(&state, "run-1");
        assert!(queued_contents(&state).is_empty(), "the run ending must not requeue a message being sent");
        assert!(matches!(body.as_mut().poll_frame(&mut cx), std::task::Poll::Ready(None)));
        assert!(body.is_end_stream());
        drop(body);
        assert!(queued_contents(&state).is_empty(), "sent message must not stay queued");
        assert_eq!(mid_turn_notes(&state).len(), 1);

        // Body abandoned after the run ended: requeued exactly once, nothing recorded.
        let _run2 = fake_run(&state, "run-2", "Coder", false);
        queue_one(&state, "@Coder abandoned");
        let d = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-2", "x").unwrap();
        let resp = mcp::delivery_ack_response(&serde_json::json!({"with": 2}), &serde_json::json!({"plain": 2}), d);
        let mut body = Box::pin(resp.into_body());
        assert!(matches!(body.as_mut().poll_frame(&mut cx), std::task::Poll::Ready(Some(Ok(_)))));
        end_run(&state, "run-2");
        assert!(queued_contents(&state).is_empty());
        drop(body);
        assert_eq!(queued_contents(&state), ["@Coder abandoned"]);
        assert_eq!(mid_turn_notes(&state).len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn run_ending_during_remote_write_leaves_the_delivery_to_the_transport() {
        let root = std::env::temp_dir().join(format!("args0-r169-remote-{}", Uuid::new_v4()));
        let state = test_state(&root);
        let coder = coder_role();

        // Write succeeds after the run ended: delivered exactly once.
        let _run = fake_run(&state, "run-1", "Coder", false);
        queue_one(&state, "@Coder remote one");
        let d = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-1", "x");
        let (value, delivery) = dispatch::remote_tool_reply("x", Ok(serde_json::json!(1)), d).into_sendable();
        assert!(value.to_string().contains("@Coder remote one"));
        end_run(&state, "run-1"); // during `write_frame().await`
        assert!(queued_contents(&state).is_empty());
        delivery.unwrap().settle(true);
        assert!(queued_contents(&state).is_empty(), "sent message must not stay queued");
        assert_eq!(mid_turn_notes(&state).len(), 1);

        // Write fails after the run ended: requeued exactly once, nothing recorded.
        let _run2 = fake_run(&state, "run-2", "Coder", false);
        queue_one(&state, "@Coder remote two");
        let d = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-2", "x");
        let (_, delivery) = dispatch::remote_tool_reply("x", Ok(serde_json::json!(2)), d).into_sendable();
        end_run(&state, "run-2");
        assert!(queued_contents(&state).is_empty());
        delivery.unwrap().settle(false);
        assert_eq!(queued_contents(&state), ["@Coder remote two"]);
        assert_eq!(mid_turn_notes(&state).len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- Review #175 regression: a transmission holds the thread after its turn ends ----

    #[tokio::test]
    async fn queued_messages_wait_for_a_transmission_outliving_its_turn() {
        use http_body::Body as _;
        let root = std::env::temp_dir().join(format!("args0-r175-{}", Uuid::new_v4()));
        let state = test_state(&root);
        let coder = coder_role();
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let _run = fake_run(&state, "run-1", "Coder", false);
        queue_one(&state, "@Coder A");
        // B is queued as a next-turn message (mid-turn delivery off).
        dispatch::submit_user_dispatch(state.clone(), "main".into(), "@Coder B".into(), None, None, None, false);

        let d = dispatch::claim_mid_turn_messages(&state, "main", &coder, "run-1", "x").unwrap();
        let resp = mcp::delivery_ack_response(&serde_json::json!({"with": 1}), &serde_json::json!({"plain": 1}), d);
        let mut body = Box::pin(resp.into_body());
        assert!(matches!(body.as_mut().poll_frame(&mut cx), std::task::Poll::Ready(Some(Ok(_)))));
        end_run(&state, "run-1");
        // The turn's busy count goes (what `ThreadBusyGuard` does when the turn ends).
        assert!(state.thread_queue.exit("main").is_none(), "B must wait for A's transmission");
        assert!(state.thread_queue.is_busy("main"));
        assert_eq!(queued_contents(&state), ["@Coder B"]);

        // (Settling here would dispatch a real turn; the queue tests cover both outcomes.)
        assert!(state.thread_queue.clear("main"));
        drop(body);
        assert!(queued_contents(&state).is_empty());
        assert!(!state.thread_queue.is_busy("main"));
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- Review #181 regressions: replacement runs must respect the transmission hold ----

    fn start_run1_with_b_queued(
        state: &AppState,
        coder: &Role,
    ) -> (dispatch::MidTurnDelivery, tokio::sync::watch::Sender<bool>) {
        state.thread_queue.enter("main");
        let run1 = fake_run(state, "run-1", "Coder", false);
        dispatch::submit_user_dispatch(state.clone(), "main".into(), "@Coder A".into(), None, None, None, true);
        let d_a = dispatch::claim_mid_turn_messages(state, "main", coder, "run-1", "x").unwrap();
        dispatch::submit_user_dispatch(state.clone(), "main".into(), "@Coder B".into(), None, None, None, true);
        (d_a, run1)
    }

    fn finish_run1_and_start_replacement(
        state: &AppState,
        coder: &Role,
    ) -> tokio::sync::watch::Sender<bool> {
        end_run(state, "run-1");
        assert!(state.thread_queue.exit("main").is_none());
        state.thread_queue.enter("main");
        let run2 = fake_run(state, "run-2", "Coder", false);
        assert!(dispatch::claim_mid_turn_messages(state, "main", coder, "run-2", "x").is_none());
        assert_eq!(queued_contents(state), ["@Coder B"]);
        run2
    }

    fn confirm_run2_and_finish(
        state: &AppState,
        coder: &Role,
        expected_contents: &[&str],
        expected_runs: &[&str],
    ) {
        let d_2 = dispatch::claim_mid_turn_messages(state, "main", coder, "run-2", "x").unwrap();
        d_2.confirm();
        let notes = mid_turn_notes(state);
        let contents: Vec<&str> = notes.iter().map(|m| m.content.as_str()).collect();
        let runs: Vec<&str> = notes
            .iter()
            .map(|m| m.meta["delivered_to_run"].as_str().unwrap())
            .collect();
        assert_eq!(contents, expected_contents);
        assert_eq!(runs, expected_runs);
        assert!(queued_contents(state).is_empty());
        end_run(state, "run-2");
        assert!(state.thread_queue.exit("main").is_none());
        assert!(!state.thread_queue.is_busy("main"));
    }

    #[tokio::test]
    async fn replacement_run_cannot_overtake_failed_transmission() {
        use http_body::Body as _;
        let root = std::env::temp_dir().join(format!("args0-r181-fail-{}", Uuid::new_v4()));
        let coder = coder_role();
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());

        // HTTP transport: A begins transmitting, run-1 ends, replacement run-2 cannot claim B;
        // once A's body fails, A returns ahead of B for run-2 to claim in FIFO order.
        let state = test_state(&root.join("http"));
        let (d_a, _run1) = start_run1_with_b_queued(&state, &coder);
        let resp = mcp::delivery_ack_response(&serde_json::json!({"with": 1}), &serde_json::json!({"plain": 1}), d_a);
        let mut body = Box::pin(resp.into_body());
        assert!(matches!(body.as_mut().poll_frame(&mut cx), std::task::Poll::Ready(Some(Ok(_)))));
        let _run2 = finish_run1_and_start_replacement(&state, &coder);

        drop(body);
        assert!(mid_turn_notes(&state).is_empty());
        assert_eq!(queued_contents(&state), ["@Coder A", "@Coder B"]);
        confirm_run2_and_finish(&state, &coder, &["@Coder A", "@Coder B"], &["run-2", "run-2"]);

        // Remote transport: same sequence when the remote write fails.
        let state = test_state(&root.join("remote"));
        let (d_a, _run1) = start_run1_with_b_queued(&state, &coder);
        let (value, delivery) = dispatch::remote_tool_reply("x", Ok(serde_json::json!(1)), Some(d_a)).into_sendable();
        assert!(value.to_string().contains("@Coder A"));
        let _run2 = finish_run1_and_start_replacement(&state, &coder);

        delivery.unwrap().settle(false);
        assert!(mid_turn_notes(&state).is_empty());
        assert_eq!(queued_contents(&state), ["@Coder A", "@Coder B"]);
        confirm_run2_and_finish(&state, &coder, &["@Coder A", "@Coder B"], &["run-2", "run-2"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn replacement_run_claims_after_earlier_transmission_succeeds() {
        use http_body::Body as _;
        let root = std::env::temp_dir().join(format!("args0-r181-ok-{}", Uuid::new_v4()));
        let coder = coder_role();
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());

        // HTTP transport: once A's body finishes, A is recorded under run-1 and run-2 claims B.
        let state = test_state(&root.join("http"));
        let (d_a, _run1) = start_run1_with_b_queued(&state, &coder);
        let resp = mcp::delivery_ack_response(&serde_json::json!({"with": 1}), &serde_json::json!({"plain": 1}), d_a);
        let mut body = Box::pin(resp.into_body());
        assert!(matches!(body.as_mut().poll_frame(&mut cx), std::task::Poll::Ready(Some(Ok(_)))));
        let _run2 = finish_run1_and_start_replacement(&state, &coder);

        assert!(matches!(body.as_mut().poll_frame(&mut cx), std::task::Poll::Ready(None)));
        assert!(body.is_end_stream());
        drop(body);
        assert_eq!(mid_turn_notes(&state).len(), 1);
        assert_eq!(mid_turn_notes(&state)[0].content, "@Coder A");
        assert_eq!(mid_turn_notes(&state)[0].meta["delivered_to_run"], "run-1");
        assert_eq!(queued_contents(&state), ["@Coder B"]);
        confirm_run2_and_finish(&state, &coder, &["@Coder A", "@Coder B"], &["run-1", "run-2"]);

        // Remote transport: same sequence when the remote write succeeds.
        let state = test_state(&root.join("remote"));
        let (d_a, _run1) = start_run1_with_b_queued(&state, &coder);
        let (value, delivery) = dispatch::remote_tool_reply("x", Ok(serde_json::json!(1)), Some(d_a)).into_sendable();
        assert!(value.to_string().contains("@Coder A"));
        let _run2 = finish_run1_and_start_replacement(&state, &coder);

        delivery.unwrap().settle(true);
        assert_eq!(mid_turn_notes(&state).len(), 1);
        assert_eq!(mid_turn_notes(&state)[0].content, "@Coder A");
        assert_eq!(mid_turn_notes(&state)[0].meta["delivered_to_run"], "run-1");
        assert_eq!(queued_contents(&state), ["@Coder B"]);
        confirm_run2_and_finish(&state, &coder, &["@Coder A", "@Coder B"], &["run-1", "run-2"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn git_commit_mcp_tool_is_gated_guarded_and_commits_on_worktree_branch() {
        let root = std::env::temp_dir().join(format!("args0-git-commit-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("README.md"), "# repo\n").unwrap();
        std::fs::write(repo.join("src/lib.rs"), "// lib\n").unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-m", "init"],
        );
        let git_out = |dir: &std::path::Path, args: &[&str]| -> String {
            let out = StdCommand::new("git").arg("-C").arg(dir).args(args).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let main_head = git_out(&repo, &["rev-parse", "main"]);

        let mut cfg = ProjectConfig::default_for_profile(&repo, WorkspaceProfile::Dev);
        cfg.allowed_paths = vec!["src/**".into()];
        let role = |name: &str| cfg.roles.iter().find(|r| r.name == name).unwrap().clone();
        let (coder, planner, reviewer) = (role("Coder"), role("Planner"), role("Reviewer"));
        let mut scratch_coder = coder.clone();
        scratch_coder.git_policy = GitPolicy::Scratch;

        // 1. Role gating: workers only, never reviewers or scratch-policy roles.
        assert!(mcp::is_tool_allowed_for_role(&coder, false, false, "git_commit"));
        assert!(mcp::is_tool_allowed_for_role(&planner, false, false, "git_commit"));
        assert!(!mcp::is_tool_allowed_for_role(&reviewer, false, false, "git_commit"));
        assert!(!mcp::is_tool_allowed_for_role(&scratch_coder, false, false, "git_commit"));
        let lists = |r: &Role| {
            mcp::list_tools_for_role(r, false, false)
                .iter()
                .any(|t| t["name"] == "git_commit")
        };
        assert!(lists(&coder));
        assert!(!lists(&reviewer));
        assert!(!lists(&scratch_coder));
        let spec = mcp::list_tools_for_role(&coder, false, false)
            .into_iter()
            .find(|t| t["name"] == "git_commit")
            .unwrap();
        assert_eq!(spec["inputSchema"]["required"], serde_json::json!(["message"]));

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), cfg.clone(), store, blobs, worktrees);
        let wt = state
            .worktrees
            .prepare_worktree("thread-gc", &GitPolicy::ReviewGated)
            .await
            .unwrap();
        std::fs::write(wt.path.join("src/feature.rs"), "pub fn f() {}\n").unwrap();
        std::fs::write(wt.path.join("README.md"), "# edited outside allowed paths\n").unwrap();
        let _run_tx = fake_run(&state, "run-gc", "Coder", false);
        let mut rx = state.tx.subscribe();

        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let turn = mcp::McpTurnContext {
            run_id: "run-gc".into(),
            invocation_id: 1,
            worktree_slug: wt.slug.clone(),
            worktree_path: wt.path.clone(),
            target_node: "local".into(),
            provenance: Default::default(),
            cancel_rx,
            git_policy: GitPolicy::ReviewGated,
            binding_id: None,
            conversation_incarnation: None,
        };
        let call = |r: &Role, t: &mcp::McpTurnContext, args: Value| {
            let (state, r, t) = (state.clone(), r.clone(), t.clone());
            async move {
                mcp::execute_hub_tool(&state, &r, "main", false, false, &t, "git_commit", args)
                    .await
            }
        };
        let ok_args = serde_json::json!({"message": "Add feature", "paths": ["src/feature.rs"]});

        // 2. Refusals: reviewer role, scratch turn, remote node, empty message, bad paths,
        //    files outside allowed_paths.
        let err = call(&reviewer, &turn, ok_args.clone()).await.unwrap_err();
        assert!(err.contains("not permitted"), "{err}");
        let scratch_turn = mcp::McpTurnContext { git_policy: GitPolicy::Scratch, ..turn.clone() };
        let err = call(&coder, &scratch_turn, ok_args.clone()).await.unwrap_err();
        assert!(err.contains("scratch"), "{err}");
        let remote_turn = mcp::McpTurnContext { target_node: "gpu-box".into(), ..turn.clone() };
        let err = call(&coder, &remote_turn, ok_args.clone()).await.unwrap_err();
        assert!(err.contains("only supported on local"), "{err}");
        let err = call(&coder, &turn, serde_json::json!({"message": "   "})).await.unwrap_err();
        assert!(err.contains("non-empty `message`"), "{err}");
        let err = call(&coder, &turn, serde_json::json!({"message": "m", "paths": [1]}))
            .await
            .unwrap_err();
        assert!(err.contains("array of strings"), "{err}");
        let err = call(&coder, &turn, serde_json::json!({"message": "m", "paths": ["README.md"]}))
            .await
            .unwrap_err();
        assert!(err.contains("git_commit failed"), "{err}");

        // 3. Refuses when the worktree is checked out on the protected target branch.
        run_git(&wt.path, &["checkout", "--ignore-other-worktrees", "main"]);
        let err = call(&coder, &turn, ok_args.clone()).await.unwrap_err();
        assert!(err.contains("protected target branch `main`"), "{err}");
        assert_eq!(git_out(&repo, &["rev-parse", "main"]), main_head);
        run_git(&wt.path, &["checkout", "--detach"]);
        assert!(state.active_runs.lock().unwrap()["run-gc"].git_commits.is_empty());

        // 4. Success: commits only the selected allowed file on `args0/<slug>`.
        let res = call(&coder, &turn, ok_args.clone()).await.unwrap();
        assert_eq!(res["worktree"], "thread-gc");
        assert_eq!(res["branch"], "args0/thread-gc");
        assert_eq!(res["files"], serde_json::json!(["src/feature.rs"]));
        let sha = res["commit_sha"].as_str().unwrap();
        assert_eq!(sha.len(), 40);
        assert_eq!(res["commit_short"].as_str().unwrap(), &sha[..8]);
        assert_eq!(git_out(&wt.path, &["rev-parse", "args0/thread-gc"]), sha);
        assert_eq!(git_out(&wt.path, &["log", "-1", "--format=%s"]), "Add feature");
        assert_eq!(git_out(&repo, &["rev-parse", "main"]), main_head);
        assert!(git_out(&wt.path, &["status", "--porcelain"]).contains("README.md"));
        assert_eq!(state.active_runs.lock().unwrap()["run-gc"].git_commits, vec![res.clone()]);
        let mut saw_refresh = false;
        while let Ok(raw) = rx.try_recv() {
            saw_refresh |= raw.contains("\"worktrees_updated\"");
        }
        assert!(saw_refresh, "git_commit must broadcast worktrees_updated");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn acp_quota_endpoints_probe_acp_and_agy_cli_and_validate_provider() {
        let root = std::env::temp_dir().join(format!("args0-quota-api-test-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();

        let codex_mock = root.join("mock_codex.py");
        std::fs::write(
            &codex_mock,
            r#"import json, sys
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentInfo": {"name": "Codex Mock", "version": "1.0"}, "agentCapabilities": {"quota": {}}}}
    elif m == "quota/status":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"pools": [{"poolId": "codex", "state": "available", "meters": [{"meterId": "primary", "usedPercent": 38, "window": "PT5H"}]}]}}
    else:
        resp = {"jsonrpc": "2.0", "id": rid, "result": {}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let agy_mock = root.join("mock_agy.py");
        std::fs::write(
            &agy_mock,
            r#"import json, sys
if len(sys.argv) > 1 and sys.argv[1] == "usage":
    sys.stdout.write(json.dumps({
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "buckets": [
                            {"id": "gem-5h", "window": "5h", "remaining_fraction": 0.8}
                        ]
                    }
                ]
            }
        }
    }) + "\n")
    sys.stdout.flush()
    sys.exit(0)
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {}}}
    else:
        resp = {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "Method not found"}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.acp.agy = AcpCommandSpec {
            program: "python3".into(),
            args: vec![agy_mock.to_string_lossy().into_owned(), "acp".into()],
            env: HashMap::new(),
        };
        cfg.acp.codex = AcpCommandSpec {
            program: "python3".into(),
            args: vec![codex_mock.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.acp.claude_code = AcpCommandSpec {
            program: root.join("nonexistent-claude-acp").to_string_lossy().into_owned(),
            args: vec![],
            env: HashMap::new(),
        };

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let mut state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        state.agents_dir = root.join("agents");

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (code, init_body) = http_get(addr, "/api/acp/quota").await;
        assert_eq!(code, 200);
        let initial: Vec<Value> = serde_json::from_str(&init_body).unwrap();
        assert_eq!(initial.len(), 3);
        assert_eq!(initial[0]["provider"], "agy");
        assert_eq!(initial[0]["fetched"], false);

        let (code, bad_body) = http_request(
            addr,
            "POST",
            "/api/acp/quota/refresh",
            Some(r#"{"provider":"unknown-agent"}"#),
        )
        .await;
        assert_eq!(code, 400, "unexpected status {code}: {bad_body}");

        let (code, ref_body) =
            http_request(addr, "POST", "/api/acp/quota/refresh", Some("{}")).await;
        assert_eq!(code, 200, "refresh failed: {ref_body}");
        let refreshed: Vec<Value> = serde_json::from_str(&ref_body).unwrap();
        assert_eq!(refreshed.len(), 3);

        let (code, after_body) = http_get(addr, "/api/acp/quota").await;
        assert_eq!(code, 200);
        let after: Vec<Value> = serde_json::from_str(&after_body).unwrap();
        let agy = after.iter().find(|q| q["provider"] == "agy").unwrap();
        assert_eq!(agy["supported"], true);
        assert_eq!(agy["source"], "cli");
        assert_eq!(agy["pools"][0]["meters"][0]["used_percent"], 20.0);

        let claude = after.iter().find(|q| q["provider"] == "claude-code").unwrap();
        assert_eq!(claude["available"], false);
        assert_eq!(claude["fetched"], true);

        let codex = after.iter().find(|q| q["provider"] == "codex").unwrap();
        assert_eq!(codex["supported"], true);
        assert_eq!(codex["source"], "acp");
        assert_eq!(codex["pools"][0]["meters"][0]["used_percent"], 38.0);

        // Single-provider refresh with no body on unknown vs known
        let (code, single_body) = http_request(
            addr,
            "POST",
            "/api/acp/quota/refresh",
            Some(r#"{"provider":"codex"}"#),
        )
        .await;
        assert_eq!(code, 200);
        let single: Vec<Value> = serde_json::from_str(&single_body).unwrap();
        assert_eq!(single.len(), 1);
        assert_eq!(single[0]["provider"], "codex");

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn reviewer_fresh_continue_and_delete_conversation_scratch_lifecycle() {
        use args0_core::models::{ModelTier, RoleModelBinding, RoleRoutingPolicy};
        use std::collections::HashMap;

        let root = std::env::temp_dir().join(format!("args0-rev-cont-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        let mock_state = root.join("mock_state");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&mock_state).unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join("README.md"), "# reviewer lifecycle\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let script = root.join("reviewer_acp.py");
        std::fs::write(
            &script,
            r#"import json, os, sys, time
state_dir = os.environ["MOCK_STATE"]
spawns_file = os.path.join(state_dir, "spawns")
prompts_file = os.path.join(state_dir, "prompts.jsonl")
cwd = None
my_spawn = 0
prompt_num = 0
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        emit({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}})
    elif m == "session/new":
        cwd = msg["params"]["cwd"]
        prev = int(open(spawns_file).read().strip()) if os.path.exists(spawns_file) else 0
        my_spawn = prev + 1
        with open(spawns_file, "w") as f:
            f.write(str(my_spawn))
        emit({"jsonrpc":"2.0","id":rid,"result":{"sessionId":f"rev-sess-{my_spawn}"}})
    elif m == "session/prompt":
        prompt_num += 1
        prompt_text = "\n".join(p.get("text", "") for p in msg["params"]["prompt"] if isinstance(p, dict))
        marker_path = os.path.join(cwd, "scratch_marker.txt")
        had_marker = os.path.exists(marker_path)
        if prompt_num == 1:
            with open(marker_path, "w") as f:
                f.write("keep\n")
        feat_path = os.path.join(cwd, "src", "feature.rs")
        feature = open(feat_path).read() if os.path.exists(feat_path) else ""
        with open(prompts_file, "a") as f:
            f.write(json.dumps({
                "spawn": my_spawn,
                "prompt_num": prompt_num,
                "cwd": cwd,
                "had_marker": had_marker,
                "feature": feature,
                "prompt": prompt_text,
            }) + "\n")
        reply = json.dumps({
            "spawn": my_spawn,
            "prompt_num": prompt_num,
            "had_marker": had_marker,
            "feature": feature,
        })
        if "WAIT_FOR_REVIEW_RELEASE" in prompt_text:
            open(os.path.join(state_dir, "review_waiting"), "w").close()
            release_path = os.path.join(state_dir, "review_release")
            deadline = time.monotonic() + 15
            while not os.path.exists(release_path):
                if time.monotonic() >= deadline:
                    raise RuntimeError("review release timed out")
                time.sleep(0.01)
        emit({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":f"rev-sess-{my_spawn}","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":reply}}}})
        if "WAIT_FOR_REVIEW_RELEASE" in prompt_text:
            open(os.path.join(state_dir, "review_finished"), "w").close()
        emit({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn","usage":{"inputTokens":120,"outputTokens":20,"cachedReadTokens":0}}})
    elif rid is not None:
        emit({"jsonrpc":"2.0","id":rid,"result":{}})
"#,
        )
        .unwrap();

        let make_binding = |id: &str, provider: AcpProvider, model: &str, family: &str, priority: i32| RoleModelBinding {
            id: id.into(),
            provider,
            model: Some(model.into()),
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            tier: ModelTier::Standard,
            family: Some(family.into()),
            quota_pool: None,
            runner_node: None,
            priority,
            enabled: true,
            description: None,
        };
        let reviewer = Role {
            name: "Reviewer".into(),
            provider: AcpProvider::ClaudeCode,
            model: None,
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: RoleClass::Reviewer,
            default_mode: SessionMode::Fresh,
            git_policy: GitPolicy::Scratch,
            worktree_scope: None,
            default_lease: None,
            kernel_access: false,
            want_verdict: false,
            verdict_schema: None,
            can_record: false,
            can_search_records: true,
            can_delegate: false,
            auto_approve_permissions: Some(true),
            runner_node: None,
            standing_discipline: "REVIEWER_DISCIPLINE_SENTINEL".into(),
            packs: Vec::new(),
            tool_isolation: None,
            models: vec![
                make_binding("opus", AcpProvider::ClaudeCode, "opus", "claude", 0),
                make_binding("neon", AcpProvider::Agy, "gemini-4-neon", "gemini", 1),
            ],
            review_strategy: None,
            routing: RoleRoutingPolicy::default(),
        };

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.mcp.enabled = false;
        cfg.acp.auto_approve_permissions = true;
        let spec = AcpCommandSpec {
            program: "python3".into(),
            args: vec![script.to_string_lossy().into_owned()],
            env: HashMap::from([(
                "MOCK_STATE".to_string(),
                mock_state.to_string_lossy().into_owned(),
            )]),
        };
        cfg.acp.claude_code = spec.clone();
        cfg.acp.agy = spec;
        cfg.roles = vec![reviewer.clone()];

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let daemon = Arc::new(RunnerDaemonState::new(
            "remote".into(), repo.clone(), root.join("remote"), cfg.clone(), Some("test-token".into()),
        ));
        cfg.runners.push(args0_core::config::RunnerNodeConfig {
            id: "remote".into(),
            name: "remote".into(),
            transport: args0_core::config::RunnerTransport::Tcp {
                address: listener.local_addr().unwrap().to_string(),
            },
            auth_token_env: None,
            auth_token: Some("test-token".into()),
            tags: vec![],
            enabled: true,
            timeout_secs: 30,
        });
        let daemon_task = tokio::spawn(serve_runner_tcp(daemon.clone(), listener));

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let mut state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        state.agents_dir = root.join("agents");

        let thread_wt = state
            .worktrees
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();
        std::fs::create_dir_all(thread_wt.path.join("src")).unwrap();
        std::fs::write(thread_wt.path.join("src/feature.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();

        let insert_inv = |conv: &str, text: &str| {
            state
                .store
                .insert_message(
                    conv,
                    MessageKind::Invocation,
                    Some("Reviewer"),
                    text,
                    &[],
                    None,
                    None,
                    None,
                    &HashMap::new(),
                )
                .unwrap()
        };

        // Turn 1 (Fresh): parks scratch worktree & live session, hides scratch from list_worktrees.
        let inv1 = insert_inv("main", "@Reviewer review feature");
        let msg1 = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv1.id,
            reviewer.clone(),
            "@Reviewer review feature".into(),
            vec![],
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(msg1.meta["session_mode"], "fresh");
        assert_eq!(msg1.meta["worktree"], args0_acp::worktree::scratch_worktree_slug("main", "Reviewer").as_str());
        assert_eq!(msg1.meta["binding_id"], "opus");
        let r1: Value = serde_json::from_str(&msg1.content).unwrap();
        assert_eq!(r1["spawn"], 1);
        assert_eq!(r1["prompt_num"], 1);
        assert_eq!(r1["had_marker"], false);
        assert_eq!(r1["feature"], "pub fn v() -> i32 { 1 }\n");
        assert!(state.worktrees.resolve_worktree_path(args0_acp::worktree::scratch_worktree_slug("main", "Reviewer").as_str()).is_ok());
        let listed = state.worktrees.list_worktrees().await.unwrap();
        assert!(listed.iter().any(|w| w.slug == "thread-main"));
        assert!(!listed.iter().any(|w| args0_acp::worktree::is_scratch_slug(&w.slug)));
        assert_eq!(state.store.list_agent_sessions("main", "Reviewer").unwrap().len(), 1);

        // Turn 2 (Continue): reuses live session & parked scratch worktree without re-prepacking diff.
        let inv2 = insert_inv("main", "@Reviewer explain finding");
        let msg2 = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv2.id,
            reviewer.clone(),
            "@Reviewer explain finding".into(),
            vec![],
            Some(SessionMode::Continue),
            None,
        )
        .await
        .unwrap();
        assert_eq!(msg2.meta["session_mode"], "continue");
        assert_eq!(msg2.meta["worktree"], args0_acp::worktree::scratch_worktree_slug("main", "Reviewer").as_str());
        assert_eq!(msg2.meta["binding_id"], "opus");
        assert_eq!(msg2.meta["selection_reason"], "warm-session-affinity");
        let r2: Value = serde_json::from_str(&msg2.content).unwrap();
        assert_eq!(r2["spawn"], 1);
        assert_eq!(r2["prompt_num"], 2);
        assert_eq!(r2["had_marker"], true);

        // Preview route reflects WarmSessionAffinity while warm, then ThreadBindingAffinity after session reset.
        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let (code, body) = http_request(
            addr,
            "POST",
            "/api/roles/preview-route",
            Some(r#"{"conversation_id":"main","role":"Reviewer","mode":"continue"}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let preview_warm: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(preview_warm["binding_id"], "opus");
        assert_eq!(preview_warm["selection_reason"], "warm-session-affinity");

        state.sessions.reset_all_sessions().await;
        let (code, body) = http_request(
            addr,
            "POST",
            "/api/roles/preview-route",
            Some(r#"{"conversation_id":"main","role":"Reviewer","mode":"continue"}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let preview_thread: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(preview_thread["binding_id"], "opus");
        assert_eq!(preview_thread["selection_reason"], "thread-binding-affinity");

        // Turn 3 (Fresh): updates thread-main, starts a cold session and rotates scratch snapshot.
        std::fs::write(thread_wt.path.join("src/feature.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
        let inv3 = insert_inv("main", "@Reviewer re-review");
        let msg3 = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv3.id,
            reviewer.clone(),
            "@Reviewer re-review".into(),
            vec![],
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(msg3.meta["session_mode"], "fresh");
        assert_eq!(msg3.meta["worktree"], args0_acp::worktree::scratch_worktree_slug("main", "Reviewer").as_str());
        let r3: Value = serde_json::from_str(&msg3.content).unwrap();
        assert_eq!(r3["spawn"], 2);
        assert_eq!(r3["prompt_num"], 1);
        assert_eq!(r3["had_marker"], false);
        assert_eq!(r3["feature"], "pub fn v() -> i32 { 2 }\n");

        let prompts: Vec<Value> = std::fs::read_to_string(mock_state.join("prompts.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(prompts.len(), 3);
        let p1 = prompts[0]["prompt"].as_str().unwrap();
        let p2 = prompts[1]["prompt"].as_str().unwrap();
        let p3 = prompts[2]["prompt"].as_str().unwrap();
        assert!(p1.contains("## Pre-Packed Review Context"), "{p1}");
        assert!(p1.contains("REVIEWER_DISCIPLINE_SENTINEL"), "{p1}");
        assert!(!p2.contains("## Pre-Packed Review Context"), "{p2}");
        assert!(!p2.contains("REVIEWER_DISCIPLINE_SENTINEL"), "{p2}");
        assert!(p3.contains("## Pre-Packed Review Context"), "{p3}");
        assert!(p3.contains("pub fn v() -> i32 { 2 }"), "{p3}");

        // Deleting a conversation cleans up its parked scratch worktrees while keeping others intact.
        state
            .store
            .create_conversation(Some("conv-del"), "Delete Scratch Test")
            .unwrap();
        let inv_del = insert_inv("conv-del", "@Reviewer review conv-del");
        let msg_del = dispatch::run_role_dispatch(
            state.clone(),
            "conv-del".into(),
            inv_del.id,
            reviewer.clone(),
            "@Reviewer review conv-del".into(),
            vec![],
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(msg_del.meta["worktree"], args0_acp::worktree::scratch_worktree_slug("conv-del", "Reviewer").as_str());
        assert!(state.worktrees.resolve_worktree_path(args0_acp::worktree::scratch_worktree_slug("conv-del", "Reviewer").as_str()).is_ok());

        // Ownership must be exact. These must survive deleting `conv-del`:
        // - the persistent role-scoped worktree of conversation `scratch-conv-del` (old
        //   slug scheme collided: `scratch-{conv}-{role}` == `{conv}-{role}`), and
        // - another conversation's parked scratch whose id shares the `conv-del` prefix.
        // A scratch recorded as owned by `conv-del` for a role no longer in config is removed.
        let wt_root = data.join("worktrees");
        std::fs::create_dir_all(wt_root.join("scratch-conv-del-coder")).unwrap();
        std::fs::write(wt_root.join("scratch-conv-del-coder").join("wip.txt"), "uncommitted\n").unwrap();
        let other_scratch = args0_acp::worktree::scratch_worktree_slug("conv-del-x", "Reviewer");
        std::fs::create_dir_all(wt_root.join(&other_scratch)).unwrap();
        state.worktrees.record_scratch_owner(&other_scratch, "conv-del-x", "Reviewer").unwrap();
        let replacement = args0_acp::worktree::scratch_worktree_slug("conv-del", "OtherRole");
        std::fs::create_dir_all(wt_root.join(&replacement)).unwrap();
        state.worktrees.record_scratch_owner(&replacement, "conv-del#replacement", "OtherRole").unwrap();
        let orphan_scratch = args0_acp::worktree::scratch_worktree_slug("conv-del", "RetiredRole");
        std::fs::create_dir_all(wt_root.join(&orphan_scratch)).unwrap();
        state.worktrees.record_scratch_owner(&orphan_scratch, "conv-del", "RetiredRole").unwrap();

        let (code, del_body) =
            http_request(addr, "DELETE", "/api/conversations/conv-del", None).await;
        assert_eq!(code, 204, "{del_body}");
        assert!(wt_root.join("scratch-conv-del-coder").join("wip.txt").exists());
        assert!(wt_root.join(&other_scratch).is_dir());
        assert!(wt_root.join(&replacement).is_dir());
        assert!(!wt_root.join(&orphan_scratch).exists());
        assert!(state.worktrees.resolve_worktree_path(args0_acp::worktree::scratch_worktree_slug("conv-del", "Reviewer").as_str()).is_err());
        assert!(state.worktrees.resolve_worktree_path(args0_acp::worktree::scratch_worktree_slug("main", "Reviewer").as_str()).is_ok());

        // Both old scratch patterns are legal persistent role names.
        let persistent = ["scratch-db607c2a3e8c0dba", "scratch-deadbeef"];
        for slug in persistent {
            let wt = state.worktrees.prepare_worktree(slug, &GitPolicy::ReviewGated).await.unwrap();
            std::fs::write(wt.path.join("pending"), "uncommitted").unwrap();
        }
        state.store.create_conversation(Some("foo"), "Collision").unwrap();
        let turn = |conv: &str, mode, node: &str| {
            let inv = insert_inv(conv, "@Reviewer review");
            dispatch::run_role_dispatch(state.clone(), conv.to_string(), inv.id, reviewer.clone(),
                inv.content, vec![], Some(mode), Some(node.to_owned()))
        };
        for _ in 0..2 {
            let msg = turn("foo", SessionMode::Fresh, "local").await.unwrap();
            assert_eq!(msg.meta["worktree"], ".scratch-db607c2a3e8c0dba");
            assert!(msg.content.contains("had_marker"), "{}", msg.content);
        }
        assert_eq!(http_request(addr, "DELETE", "/api/conversations/foo", None).await.0, 204);
        for slug in persistent {
            assert_eq!(std::fs::read_to_string(wt_root.join(slug).join("pending")).unwrap(), "uncommitted");
        }

        // Run the same ACP fixture through the TCP runner and inspect the actual session and cwd.
        let first = state.store.create_conversation(Some("remote-test"), "Remote").unwrap();
        let slug = args0_acp::worktree::scratch_worktree_slug(&first.id, "Reviewer");
        turn(&first.id, SessionMode::Fresh, "local").await.unwrap();
        assert!(checks::is_scratch_generation_current(&state, &slug, 1));
        let remote_turn = |mode| {
            let fut = turn("remote-test", mode, "remote");
            async move {
                let msg = fut.await.unwrap();
                serde_json::from_str::<Value>(&msg.content).unwrap_or_else(|_| panic!("{}", msg.content))
            }
        };
        let cold = remote_turn(SessionMode::Fresh).await;
        assert!(checks::is_scratch_generation_current(&state, &slug, 2));
        assert_eq!(cold["had_marker"], false);
        let warm = remote_turn(SessionMode::Continue).await;
        assert_eq!(warm["spawn"], cold["spawn"]);
        assert_eq!(warm["had_marker"], true);
        // The remote Fresh superseded the local snapshot.
        let local = turn(&first.id, SessionMode::Continue, "local").await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&local.content).unwrap()["had_marker"], false);
        let rotated = remote_turn(SessionMode::Fresh).await;
        assert_ne!(rotated["spawn"], warm["spawn"]);
        assert_eq!(rotated["had_marker"], false);

        // The reverse switch also invalidates the parked remote process.
        let local_fresh = turn(&first.id, SessionMode::Fresh, "local").await.unwrap();
        let switched = remote_turn(SessionMode::Continue).await;
        assert_eq!(switched["had_marker"], false);
        assert_ne!(switched["spawn"], rotated["spawn"]);

        // Skip cleanup on both nodes. Generation is unchanged across recreation.
        let deleted = state.store.delete_conversation(&first.id).unwrap().unwrap();
        assert_eq!(deleted, first.incarnation);
        let second = state.store.create_conversation(Some(&first.id), "Recreated").unwrap();
        assert_ne!(first.incarnation, second.incarnation);
        let recreated = remote_turn(SessionMode::Continue).await;
        assert_ne!(recreated["spawn"], rotated["spawn"]);
        assert_ne!(recreated["spawn"], switched["spawn"]);
        assert_eq!(recreated["had_marker"], false);
        assert!(daemon.worktrees.is_scratch_owned_by(&slug,
            &format!("{}#{}", second.id, second.incarnation), Some("Reviewer")));

        use crate::runner::RunnerNode;
        let runner = state.runners.get_remote("remote").unwrap();
        runner.delete_conversation(&first.id, Some(&deleted)).await.unwrap();
        runner.delete_conversation(&first.id, None).await.unwrap();
        assert!(daemon.worktrees.is_scratch_owned_by(&slug,
            &format!("{}#{}", second.id, second.incarnation), Some("Reviewer")));
        assert!(daemon.worktrees.resolve_scratch_worktree_path(&slug).unwrap().is_dir());
        let preserved = remote_turn(SessionMode::Continue).await;
        assert_eq!(preserved["spawn"], recreated["spawn"]);
        assert_eq!(preserved["had_marker"], true);

        let local_again = turn(&first.id, SessionMode::Continue, "local").await.unwrap();
        let local_again: Value = serde_json::from_str(&local_again.content).unwrap();
        assert_eq!(local_again["had_marker"], false);
        assert_ne!(local_again["spawn"], serde_json::from_str::<Value>(&local_fresh.content).unwrap()["spawn"]);

        assert_eq!(http_request(addr, "DELETE", "/api/conversations/remote-test", None).await.0, 204);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while daemon.worktrees.scratch_owner(&slug).is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        assert!(daemon.worktrees.resolve_scratch_worktree_path(&slug).is_err());
        state.store.create_conversation(Some(&first.id), "Recreated again").unwrap();
        let after_delete = remote_turn(SessionMode::Continue).await;
        assert_ne!(after_delete["spawn"], recreated["spawn"]);
        assert_eq!(after_delete["had_marker"], false);

        // Pinned Fresh must override the default and keep affinity even after a hub cache reset.
        let inv = insert_inv(&first.id, "@Reviewer pinned review");
        let pinned = dispatch::run_role_dispatch_with_provenance(
            state.clone(), first.id.clone(), inv.id, reviewer.clone(), inv.content, vec![],
            Some(SessionMode::Fresh), Some("remote".into()),
            args0_core::interaction::DelegationProvenance {
                explicit_binding_id: Some("neon".into()),
                ..Default::default()
            },
            None,
        ).await.unwrap();
        assert_eq!(pinned.meta["binding_id"], "neon");
        let pinned: Value = serde_json::from_str(&pinned.content).unwrap();
        assert_eq!(pinned["had_marker"], false);
        let saved = state.store.get_agent_session(&first.id, "Reviewer", "neon").unwrap().unwrap();
        assert!(saved.acp_session_id.is_empty());
        assert_eq!(saved.worktree_path, format!("remote:remote:{slug}"));
        assert_eq!(state.sessions.warm_bindings_for_role(&first.id, None, "Reviewer")[0].binding_id, "neon");
        for clear_cache in [false, true] {
            if clear_cache {
                state.sessions.reset_all_sessions().await;
                assert!(state.sessions.warm_bindings_for_role(&first.id, None, "Reviewer").is_empty());
            }
            let msg = turn(&first.id, SessionMode::Continue, "remote").await.unwrap();
            assert_eq!(msg.meta["binding_id"], "neon");
            let continued: Value = serde_json::from_str(&msg.content).unwrap();
            assert_eq!(continued["spawn"], pinned["spawn"]);
            assert_eq!(continued["had_marker"], true);
        }
        // Exercise both directions on unused slugs, so an in-memory allocator would
        // allocate generation 1 twice and reopen the old marker after the restart.
        for (id, initial_node, fresh_node) in [
            ("restart-local", "local", "remote"),
            ("restart-remote", "remote", "local"),
        ] {
            state.store.create_conversation(Some(id), "Restart").unwrap();
            let old = turn(id, SessionMode::Fresh, initial_node).await.unwrap();
            let old: Value = serde_json::from_str(&old.content).unwrap();
            assert_eq!(old["had_marker"], false);
            let mut restarted = state.clone();
            restarted.checks = Arc::new(checks::CheckManager::new());
            restarted.sessions.reset_all_sessions().await;
            let restarted_turn = |mode, node: &str| {
                let inv = insert_inv(id, "@Reviewer review after restart");
                dispatch::run_role_dispatch(
                    restarted.clone(), id.to_owned(), inv.id, reviewer.clone(),
                    inv.content, vec![], Some(mode), Some(node.to_owned()),
                )
            };
            restarted_turn(SessionMode::Fresh, fresh_node).await.unwrap();
            let continued = restarted_turn(SessionMode::Continue, initial_node).await.unwrap();
            let continued: Value = serde_json::from_str(&continued.content).unwrap();
            assert_eq!(continued["had_marker"], false, "{initial_node} reopened the old scratch snapshot");
            assert_ne!(continued["spawn"], old["spawn"]);
        }

        let old = state.store.create_conversation(Some("in-flight-review"), "In flight").unwrap();
        let inv = insert_inv(&old.id, "@Reviewer WAIT_FOR_REVIEW_RELEASE");
        let inflight = tokio::spawn(dispatch::run_role_dispatch(
            state.clone(), old.id.clone(), inv.id, reviewer.clone(), inv.content, vec![],
            Some(SessionMode::Fresh), Some("remote".into()),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !mock_state.join("review_waiting").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.expect("remote ACP prompt did not reach the gate");
        assert_eq!(http_request(addr, "DELETE", "/api/conversations/in-flight-review", None).await.0, 204);
        let replacement = state.store.create_conversation(Some(&old.id), "Replacement").unwrap();
        assert_ne!(replacement.incarnation, old.incarnation);
        std::fs::write(mock_state.join("review_release"), "").unwrap();
        assert!(inflight.await.unwrap().is_none());
        assert!(mock_state.join("review_finished").exists());
        assert!(state.store.list_messages(Some(&replacement.id), 10).unwrap().is_empty());
        assert!(state.store.list_agent_sessions(&replacement.id, "Reviewer").unwrap().is_empty());
        for incarnation in [Some(replacement.incarnation.as_str()), None] {
            assert!(state.sessions.warm_bindings_for_role(&replacement.id, incarnation, "Reviewer").is_empty());
        }

        // Pending (unpolled) dispatches admitted before deletion must not adopt a replacement
        // conversation on either local or remote runners.
        for (conv_name, runner_node) in [("pending-local", "local"), ("pending-remote", "remote")] {
            let orig = state.store.create_conversation(Some(conv_name), "Pending").unwrap();
            let inv = insert_inv(&orig.id, "@Reviewer WRITE_MARKER");
            let pending = dispatch::run_role_dispatch(
                state.clone(),
                orig.id.clone(),
                inv.id,
                reviewer.clone(),
                inv.content,
                vec![],
                Some(SessionMode::Fresh),
                Some(runner_node.into()),
            );
            assert_eq!(
                http_request(addr, "DELETE", &format!("/api/conversations/{conv_name}"), None).await.0,
                204
            );
            let repl = state.store.create_conversation(Some(&orig.id), "Replacement").unwrap();
            assert_ne!(repl.incarnation, orig.incarnation);
            assert!(
                pending.await.is_none(),
                "pending {runner_node} dispatch must not run in recreated conversation"
            );
            assert!(state.store.list_messages(Some(&repl.id), 10).unwrap().is_empty());
            assert!(state.store.list_agent_sessions(&repl.id, "Reviewer").unwrap().is_empty());
            for inc in [Some(repl.incarnation.as_str()), None] {
                assert!(state.sessions.warm_bindings_for_role(&repl.id, inc, "Reviewer").is_empty());
            }
        }

        daemon.sessions.reset_all_sessions().await;
        daemon_task.abort();
        server_task.abort();
        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn reviewer_detached_check_followup_resumes_same_session_and_binding() {
        use args0_core::checks::CheckSpec;
        use args0_core::models::{ModelTier, RoleModelBinding, RoleRoutingPolicy};
        use std::collections::HashMap;
        use std::time::Duration;

        let root = std::env::temp_dir().join(format!("args0-rev-check-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        let mock_state = root.join("mock_state");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&mock_state).unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join("README.md"), "# reviewer check followup\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let script = root.join("reviewer_check_acp.py");
        std::fs::write(
            &script,
            r#"import json, os, sys, urllib.request
state_dir = os.environ["MOCK_STATE"]
spawns_file = os.path.join(state_dir, "spawns")
prompts_file = os.path.join(state_dir, "prompts.jsonl")
endpoint = token = cwd = None
my_spawn = 0
prompt_num = 0
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def call(rpc_id, name, args):
    req = urllib.request.Request(
        endpoint,
        data=json.dumps({"jsonrpc":"2.0","id":rpc_id,"method":"tools/call","params":{"name":name,"arguments":args}}).encode(),
        headers={"Content-Type":"application/json","Authorization":f"Bearer {token}"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=20) as r:
        return json.loads(r.read().decode())["result"]
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        emit({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}})
    elif m == "session/new":
        cwd = msg["params"]["cwd"]
        srv = msg["params"]["mcpServers"][0]
        endpoint = srv["args"][srv["args"].index("--endpoint") + 1]
        token = {e["name"]: e["value"] for e in srv["env"]}["ARGS0_MCP_TOKEN"]
        prev = int(open(spawns_file).read().strip()) if os.path.exists(spawns_file) else 0
        my_spawn = prev + 1
        with open(spawns_file, "w") as f:
            f.write(str(my_spawn))
        emit({"jsonrpc":"2.0","id":rid,"result":{"sessionId":f"rev-chk-{my_spawn}"}})
    elif m == "session/prompt":
        prompt_num += 1
        prompt_text = "\n".join(p.get("text", "") for p in msg["params"]["prompt"] if isinstance(p, dict))
        with open(prompts_file, "a") as f:
            f.write(json.dumps({
                "spawn": my_spawn,
                "prompt_num": prompt_num,
                "cwd": cwd,
                "prompt": prompt_text,
            }) + "\n")
        if "run slow check" in prompt_text:
            res = call(1, "check_run", {"names": ["slow"], "max_wait_secs": 0})
            payload = json.loads(res["content"][0]["text"])
            assert payload["detached"] is True, payload
            reply = "slow check started"
        elif "[args0 check result]" in prompt_text:
            reply = "check followup handled"
        elif "run hang check" in prompt_text:
            res = call(2, "check_run", {"names": ["hang"], "max_wait_secs": 0})
            payload = json.loads(res["content"][0]["text"])
            assert payload["detached"] is True, payload
            with open(os.path.join(state_dir, "hang_run_id"), "w") as f:
                f.write(payload["runs"][0]["run_id"])
            reply = "hang check started"
        else:
            reply = "fresh review done"
        emit({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":f"rev-chk-{my_spawn}","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":reply}}}})
        emit({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn","usage":{"inputTokens":100,"outputTokens":15,"cachedReadTokens":0}}})
    elif rid is not None:
        emit({"jsonrpc":"2.0","id":rid,"result":{}})
"#,
        )
        .unwrap();

        let make_binding = |id: &str, provider: AcpProvider, model: &str, family: &str, priority: i32| RoleModelBinding {
            id: id.into(),
            provider,
            model: Some(model.into()),
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            tier: ModelTier::Standard,
            family: Some(family.into()),
            quota_pool: None,
            runner_node: None,
            priority,
            enabled: true,
            description: None,
        };
        let reviewer = Role {
            name: "Reviewer".into(),
            provider: AcpProvider::ClaudeCode,
            model: None,
            thinking_level: None,
            agent_mode: None,
            acp_config: HashMap::new(),
            role_class: RoleClass::Reviewer,
            default_mode: SessionMode::Fresh,
            git_policy: GitPolicy::Scratch,
            worktree_scope: None,
            default_lease: None,
            kernel_access: false,
            want_verdict: false,
            verdict_schema: None,
            can_record: false,
            can_search_records: true,
            can_delegate: false,
            auto_approve_permissions: Some(true),
            runner_node: None,
            standing_discipline: "REVIEWER_CHECK_SENTINEL".into(),
            packs: Vec::new(),
            tool_isolation: None,
            models: vec![
                make_binding("opus", AcpProvider::ClaudeCode, "opus", "claude", 0),
                make_binding("neon", AcpProvider::Agy, "gemini-4-neon", "gemini", 1),
            ],
            review_strategy: None,
            routing: RoleRoutingPolicy::default(),
        };

        let mut cfg = ProjectConfig::default_for_project(&repo);
        cfg.mcp.enabled = true;
        cfg.acp.auto_approve_permissions = true;
        let mut hang = CheckSpec::new("hang", "sleep 30");
        hang.timeout_secs = Some(120);
        cfg.checks = vec![
            CheckSpec::new("slow", "sleep 1; echo reviewer-check-ok"),
            hang,
        ];
        let spec = AcpCommandSpec {
            program: "python3".into(),
            args: vec![script.to_string_lossy().into_owned()],
            env: HashMap::from([(
                "MOCK_STATE".to_string(),
                mock_state.to_string_lossy().into_owned(),
            )]),
        };
        cfg.acp.claude_code = spec.clone();
        cfg.acp.agy = spec;
        cfg.roles = vec![reviewer];

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let mut state = AppState::new(repo.clone(), cfg, store, blobs, worktrees);
        state.agents_dir = root.join("agents");

        let thread_wt = state
            .worktrees
            .prepare_worktree("thread-main", &GitPolicy::ReviewGated)
            .await
            .unwrap();
        std::fs::create_dir_all(thread_wt.path.join("src")).unwrap();
        std::fs::write(thread_wt.path.join("src/lib.rs"), "pub fn f() {}\n").unwrap();

        // Seed a prior Coder diff from family "claude" so Fresh Reviewer routes to "neon" (cross-family).
        let mut coder_meta = HashMap::new();
        coder_meta.insert("family".into(), Value::String("claude".into()));
        coder_meta.insert("worktree".into(), Value::String("thread-main".into()));
        state
            .store
            .insert_message(
                "main",
                MessageKind::Result,
                Some("Coder"),
                "implemented",
                &[],
                None,
                Some("diff-blob-1"),
                None,
                &coder_meta,
            )
            .unwrap();

        let reviewer_results = || {
            let mut msgs = state.store.list_messages(Some("main"), 100).unwrap();
            msgs.sort_by_key(|m| m.id);
            msgs.into_iter()
                .filter(|m| m.kind == MessageKind::Result && m.role.as_deref() == Some("Reviewer"))
                .collect::<Vec<_>>()
        };

        dispatch::submit_user_dispatch_with_route(
            state.clone(),
            "main".into(),
            "@Reviewer run slow check".into(),
            None,
            None,
            None,
            None,
            None,
            true,
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
        let results = loop {
            let cur = reviewer_results();
            if cur.len() >= 2 && !state.thread_queue.is_busy("main") {
                break cur;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "expected 2 Reviewer results, got {cur:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].meta["session_mode"], "fresh");
        assert_eq!(results[0].meta["worktree"], args0_acp::worktree::scratch_worktree_slug("main", "Reviewer").as_str());
        assert_eq!(results[0].meta["binding_id"], "neon");
        assert_eq!(results[0].meta["selection_reason"], "cross-family-review");
        assert_eq!(results[0].content, "slow check started");

        assert_eq!(results[1].meta["session_mode"], "continue");
        assert_eq!(results[1].meta["worktree"], args0_acp::worktree::scratch_worktree_slug("main", "Reviewer").as_str());
        assert_eq!(results[1].meta["binding_id"], "neon");
        assert_eq!(results[1].content, "check followup handled");

        let prompts: Vec<Value> = std::fs::read_to_string(mock_state.join("prompts.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(prompts.len(), 2);
        assert_eq!(prompts[0]["spawn"], 1);
        assert_eq!(prompts[1]["spawn"], 1);
        assert_eq!(prompts[0]["cwd"], prompts[1]["cwd"]);
        let p0 = prompts[0]["prompt"].as_str().unwrap();
        let p1 = prompts[1]["prompt"].as_str().unwrap();
        assert!(p0.contains("## Pre-Packed Review Context"), "{p0}");
        assert!(p1.contains("[args0 check result]"), "{p1}");
        assert!(p1.contains("reviewer-check-ok"), "{p1}");
        assert!(!p1.contains("## Pre-Packed Review Context"), "{p1}");

        // Starting a new Fresh review while a detached check is still running cancels it
        // cleanly and never delivers a stale follow-up into the rotated review.
        dispatch::submit_user_dispatch_with_route(
            state.clone(),
            "main".into(),
            "@Reviewer run hang check".into(),
            None,
            Some(SessionMode::Fresh),
            None,
            None,
            None,
            true,
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            if reviewer_results().len() >= 3
                && mock_state.join("hang_run_id").exists()
                && !state.thread_queue.is_busy("main")
            {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "hang check turn did not finish");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let hang_run_id = std::fs::read_to_string(mock_state.join("hang_run_id"))
            .unwrap()
            .trim()
            .to_string();

        dispatch::submit_user_dispatch_with_route(
            state.clone(),
            "main".into(),
            "@Reviewer fresh review after hang".into(),
            None,
            Some(SessionMode::Fresh),
            None,
            None,
            None,
            true,
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            if reviewer_results().len() >= 4 && !state.thread_queue.is_busy("main") {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "rotated fresh turn did not finish");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        let final_results = reviewer_results();
        assert_eq!(final_results.len(), 4, "cancelled check must not deliver follow-up");
        assert_eq!(final_results[3].content, "fresh review done");
        assert!(state.checks.live_run(&hang_run_id).is_none());
        assert!(state.store.get_check_run(&hang_run_id).unwrap().is_none());

        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn parallel_scoped_slices_preserve_warm_session_diffs_and_coalesce_quiescence_checks() {
        use args0_core::checks::CheckSpec;
        use args0_core::models::{ModelTier, RoleModelBinding};
        use std::collections::HashMap;
        use std::time::Duration;

        let root = std::env::temp_dir().join(format!("args0-par-slices-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        let sync = root.join("sync");
        std::fs::create_dir_all(repo.join("crates")).unwrap();
        std::fs::create_dir_all(repo.join("web")).unwrap();
        std::fs::create_dir_all(&sync).unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join("crates/lib.rs"), "pub fn v() -> i32 { 0 }\n").unwrap();
        std::fs::write(repo.join("web/app.ts"), "export const v = 0;\n").unwrap();
        std::fs::write(repo.join("shared.txt"), "base\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let script = root.join("par_slices_acp.py");
        std::fs::write(
            &script,
            r#"import json, os, sys, time, urllib.request
sync_dir = os.environ["SYNC_DIR"]
spawns_file = os.path.join(sync_dir, "spawns")
endpoint = token = cwd = None
my_spawn = 0
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def call(rpc_id, name, args):
    req = urllib.request.Request(
        endpoint,
        data=json.dumps({"jsonrpc":"2.0","id":rpc_id,"method":"tools/call","params":{"name":name,"arguments":args}}).encode(),
        headers={"Content-Type":"application/json","Authorization":f"Bearer {token}"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=20) as r:
        return json.loads(r.read().decode())["result"]
def wait_for(path, timeout=15.0):
    deadline = time.time() + timeout
    while not os.path.exists(path):
        if time.time() > deadline:
            raise RuntimeError(f"timed out waiting for {path}")
        time.sleep(0.02)
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        emit({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}})
    elif m == "session/new":
        cwd = msg["params"]["cwd"]
        srv = msg["params"]["mcpServers"][0]
        endpoint = srv["args"][srv["args"].index("--endpoint") + 1]
        token = {e["name"]: e["value"] for e in srv["env"]}["ARGS0_MCP_TOKEN"]
        prev = int(open(spawns_file).read().strip()) if os.path.exists(spawns_file) else 0
        my_spawn = prev + 1
        with open(spawns_file, "w") as f:
            f.write(str(my_spawn))
        emit({"jsonrpc":"2.0","id":rid,"result":{"sessionId":f"sess-{my_spawn}"}})
    elif m == "session/prompt":
        full_prompt = "\n".join(p.get("text", "") for p in msg["params"]["prompt"] if isinstance(p, dict))
        prompt_text = full_prompt.split('Instruction\n')[-1]
        if "WARM_CODER_INIT" in prompt_text:
            reply = f"warm-spawn-{my_spawn}"
        elif "WARM_CODER_CONTINUE" in prompt_text:
            reply = f"warm-reused-{my_spawn}"
        elif "EXCLUSIVE_WITH_READONLY" in prompt_text:
            with open(os.path.join(cwd, "shared.txt"), "w") as f:
                f.write("exclusive-edit\n")
            open(os.path.join(sync_dir, "excl_wrote"), "w").close()
            wait_for(os.path.join(sync_dir, "ro_done"))
            reply = "exclusive-done"
        elif "/plan READONLY_DURING_EXCL" in prompt_text:
            wait_for(os.path.join(sync_dir, "excl_wrote"))
            reply = "readonly-done"
        elif "STATUS_DURING_EXCL" in prompt_text:
            reply = "status-done" if "READ-ONLY" in full_prompt else "missing lease instruction"
        elif "SLICE_CRATES" in prompt_text:
            open(os.path.join(sync_dir, "slice_crates_started"), "w").close()
            wait_for(os.path.join(sync_dir, "slice_web_started"))
            with open(os.path.join(cwd, "crates/lib.rs"), "w") as f:
                f.write("pub fn v() -> i32 { 42 }\n")
            chk = json.loads(call(10, "check_run", {"names": ["fast"]})["content"][0]["text"])
            with open(os.path.join(sync_dir, "chk_crates.json"), "w") as f:
                json.dump(chk, f)
            open(os.path.join(sync_dir, "slice_crates_checked"), "w").close()
            reply = "slice-crates-ok"
        elif "SLICE_WEB" in prompt_text:
            open(os.path.join(sync_dir, "slice_web_started"), "w").close()
            wait_for(os.path.join(sync_dir, "slice_crates_started"))
            wait_for(os.path.join(sync_dir, "slice_crates_exited"))
            with open(os.path.join(cwd, "web/app.ts"), "w") as f:
                f.write("export const v = 99;\n")
            # Slice Web is now the LAST active writer joining the already-queued quiescence check!
            chk = json.loads(call(11, "check_run", {"names": ["fast"]})["content"][0]["text"])
            with open(os.path.join(sync_dir, "chk_web.json"), "w") as f:
                json.dump(chk, f)
            reply = "slice-web-ok"
        else:
            reply = "ok"
        emit({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":f"sess-{my_spawn}","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":reply}}}})
        emit({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}})
    elif rid is not None:
        emit({"jsonrpc":"2.0","id":rid,"result":{}})
"#,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_profile(&repo, args0_core::models::WorkspaceProfile::Dev);
        cfg.mcp.enabled = true;
        cfg.acp.auto_approve_permissions = true;
        // Disable timeout-based detach (`check_detach_after_secs = 0`) to prove `#895 B2`
        // quiescence detaching prevents the last-writer deadlock without relying on timeouts!
        cfg.optimizer.session.check_detach_after_secs = 0;
        let check_counter = sync.join("check_invocations");
        cfg.checks = vec![CheckSpec::new(
            "fast",
            format!("echo 1 >> {}", check_counter.display()),
        )];
        let cmd_spec = AcpCommandSpec {
            program: "python3".into(),
            args: vec![script.to_string_lossy().into_owned()],
            env: HashMap::from([("SYNC_DIR".to_string(), sync.to_string_lossy().into_owned())]),
        };
        cfg.acp.agy = cmd_spec.clone();
        cfg.acp.codex = cmd_spec.clone();
        cfg.acp.claude_code = cmd_spec;
        for r in &mut cfg.roles {
            if r.name == "Coder" {
                r.models = vec![
                    RoleModelBinding {
                        id: "std".into(),
                        provider: AcpProvider::Agy,
                        model: Some("std-m".into()),
                        thinking_level: None,
                        agent_mode: None,
                        acp_config: HashMap::new(),
                        tier: ModelTier::Standard,
                        family: Some("gemini".into()),
                        quota_pool: None,
                        runner_node: None,
                        priority: 0,
                        enabled: true,
                        description: None,
                    },
                    RoleModelBinding {
                        id: "lite".into(),
                        provider: AcpProvider::Agy,
                        model: Some("lite-m".into()),
                        thinking_level: None,
                        agent_mode: None,
                        acp_config: HashMap::new(),
                        tier: ModelTier::Light,
                        family: Some("gemini".into()),
                        quota_pool: None,
                        runner_node: None,
                        priority: 0,
                        enabled: true,
                        description: None,
                    },
                ];
            }
        }

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let mut state = AppState::new(repo.clone(), cfg.clone(), store, blobs, worktrees);
        state.agents_dir = root.join("agents");

        let coder = cfg.roles.iter().find(|r| r.name == "Coder").unwrap().clone();
        let planner = cfg.roles.iter().find(|r| r.name == "Planner").unwrap().clone();

        let mk_inv = |role_name: &str, text: &str| {
            state
                .store
                .insert_message(
                    "main",
                    MessageKind::Invocation,
                    Some(role_name),
                    text,
                    &[],
                    None,
                    None,
                    None,
                    &HashMap::new(),
                )
                .unwrap()
        };

        // 1. Warm up `@Coder` (`lite` binding) in `Continue` mode (`spawn-1`).
        let inv_warm = mk_inv("Coder", "WARM_CODER_INIT");
        let warm1 = dispatch::run_role_dispatch_with_provenance(
            state.clone(),
            "main".into(),
            inv_warm.id,
            coder.clone(),
            inv_warm.content,
            vec![],
            Some(SessionMode::Continue),
            None,
            args0_core::interaction::DelegationProvenance {
                requested_tier: Some(ModelTier::Light),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(warm1.content, "warm-spawn-1");

        // 2. `#895` Scenario 1: ReadOnly `/plan` finishes mid-way through an `ExclusiveWrite` turn ->
        //    `ExclusiveWrite` retains 100% of its `turn_diff`!
        let inv_excl = mk_inv("Coder", "EXCLUSIVE_WITH_READONLY");
        let st_excl = state.clone();
        let coder_excl = coder.clone();
        let excl_task = tokio::spawn(async move {
            dispatch::run_role_dispatch_with_provenance(
                st_excl,
                "main".into(),
                inv_excl.id,
                coder_excl,
                inv_excl.content,
                vec![],
                Some(SessionMode::Continue),
                None,
                args0_core::interaction::DelegationProvenance {
                    delegation_depth: 1,
                    delegated_by_role: Some("Planner".into()),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap()
        });
        let inv_ro = mk_inv("Planner", "/plan READONLY_DURING_EXCL");
        let ro_msg = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv_ro.id,
            planner.clone(),
            inv_ro.content,
            vec![],
            Some(SessionMode::Continue),
            None,
        )
        .await
        .unwrap();
        assert_eq!(ro_msg.content, "readonly-done");
        assert_eq!(ro_msg.meta.get("lease_mode").and_then(Value::as_str), Some("read-only"));
        // A normal message to the requester must also finish before Coder is released.
        dispatch::submit_user_dispatch(
            state.clone(),
            "main".into(),
            "@Planner STATUS_DURING_EXCL".into(),
            None,
            None,
            None,
            true,
        );
        let status = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(msg) = state
                    .store
                    .list_messages(Some("main"), 100)
                    .unwrap()
                    .into_iter()
                    .find(|m| {
                        m.id > ro_msg.id
                            && m.kind == MessageKind::Result
                            && m.role.as_deref() == Some("Planner")
                    })
                {
                    break msg;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("Planner waited for delegated Coder");
        assert_eq!(status.content, "status-done");
        assert_eq!(status.meta["lease_mode"], "read-only");
        std::fs::write(sync.join("ro_done"), "").unwrap();
        let excl_msg = excl_task.await.unwrap();
        assert_eq!(excl_msg.content, "exclusive-done");
        assert!(
            excl_msg.diff_blob.is_some(),
            "ExclusiveWrite turn must retain its diff after concurrent ReadOnly turn completes"
        );

        let idle = mk_inv("Planner", "IDLE_AFTER_EXCL");
        let idle_msg = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            idle.id,
            planner,
            idle.content,
            vec![],
            Some(SessionMode::Continue),
            None,
        )
        .await
        .unwrap();
        assert_eq!(idle_msg.meta["lease_mode"], "exclusive");

        // 3. Fan out TWO parallel `@Coder (tier="light", mode="fresh")` slices with disjoint `write_paths`.
        //    They synchronize on `slice_crates_started` + `slice_web_started` (proving simultaneous execution!).
        let inv_s1 = mk_inv("Coder", "SLICE_CRATES");
        let inv_s2 = mk_inv("Coder", "SLICE_WEB");
        let st_s1 = state.clone();
        let st_s2 = state.clone();
        let coder_s1 = coder.clone();
        let coder_s2 = coder.clone();
        let sync_s1 = sync.clone();

        let t1 = tokio::spawn(async move {
            let m = dispatch::run_role_dispatch_with_provenance(
                st_s1,
                "main".into(),
                inv_s1.id,
                coder_s1,
                inv_s1.content,
                vec![],
                Some(SessionMode::Fresh),
                None,
                args0_core::interaction::DelegationProvenance {
                    delegation_depth: 1,
                    requested_tier: Some(ModelTier::Light),
                    write_paths: vec!["crates/**".into()],
                    ..Default::default()
                },
                Some("run-slice-crates".into()),
            )
            .await
            .unwrap();
            std::fs::write(sync_s1.join("slice_crates_exited"), "").unwrap();
            m
        });

        let t2 = tokio::spawn(async move {
            dispatch::run_role_dispatch_with_provenance(
                st_s2,
                "main".into(),
                inv_s2.id,
                coder_s2,
                inv_s2.content,
                vec![],
                Some(SessionMode::Fresh),
                None,
                args0_core::interaction::DelegationProvenance {
                    delegation_depth: 1,
                    requested_tier: Some(ModelTier::Light),
                    write_paths: vec!["web/**".into()],
                    ..Default::default()
                },
                Some("run-slice-web".into()),
            )
            .await
            .unwrap()
        });

        let (m1, m2) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(t1, t2)
        })
        .await
        .expect("parallel slices hung");
        let m1 = m1.unwrap();
        let m2 = m2.unwrap();
        assert_eq!(m1.content, "slice-crates-ok");
        assert_eq!(m2.content, "slice-web-ok");

        // Verify pure unblended per-slice turn diffs!
        let diff1 = String::from_utf8(state.blobs.get(m1.diff_blob.as_deref().unwrap()).unwrap()).unwrap();
        let diff2 = String::from_utf8(state.blobs.get(m2.diff_blob.as_deref().unwrap()).unwrap()).unwrap();
        assert!(diff1.contains("crates/lib.rs") && !diff1.contains("web/app.ts"), "{diff1}");
        assert!(diff2.contains("web/app.ts") && !diff2.contains("crates/lib.rs"), "{diff2}");

        // Verify `#895 B2`: BOTH slices detached on `writer_quiescence` (even the last writer with
        // `check_detach_after_secs = 0`) and coalesced onto the SAME queued check run!
        let chk_crates: Value =
            serde_json::from_str(&std::fs::read_to_string(sync.join("chk_crates.json")).unwrap()).unwrap();
        let chk_web: Value =
            serde_json::from_str(&std::fs::read_to_string(sync.join("chk_web.json")).unwrap()).unwrap();
        assert_eq!(chk_crates["detached"], true, "{chk_crates}");
        assert_eq!(chk_web["detached"], true, "{chk_web}");
        assert_eq!(
            chk_crates["runs"][0]["run_id"], chk_web["runs"][0]["run_id"],
            "second slice must coalesce onto queued quiescence check"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !check_counter.exists() {
            assert!(tokio::time::Instant::now() < deadline, "coalesced check never executed");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let invocations = std::fs::read_to_string(&check_counter).unwrap().lines().count();
        assert_eq!(invocations, 1, "coalesced wave check must execute once");

        // 4. Verify the warm `Continue` `@Coder` (`lite` binding, `spawn-1`) was NOT wiped by the parallel Fresh slices!
        let inv_warm2 = mk_inv("Coder", "WARM_CODER_CONTINUE");
        let warm2 = dispatch::run_role_dispatch_with_provenance(
            state.clone(),
            "main".into(),
            inv_warm2.id,
            coder,
            inv_warm2.content,
            vec![],
            Some(SessionMode::Continue),
            None,
            args0_core::interaction::DelegationProvenance {
                requested_tier: Some(ModelTier::Light),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(warm2.content, "warm-reused-1");

        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn awaited_child_rollback_preserves_parent_pre_yield_edits_and_protects_human_ide_edits() {
        use args0_core::models::{ModelTier, RoleModelBinding};
        use std::collections::HashMap;

        let root = std::env::temp_dir().join(format!("args0-await-rb-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join("src/a.rs"), "A0\n").unwrap();
        std::fs::write(repo.join("src/human.rs"), "H0\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let script = root.join("await_rb_acp.py");
        std::fs::write(
            &script,
            r#"import json, os, sys, urllib.request
endpoint = token = cwd = None
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def call(rpc_id, name, args):
    req = urllib.request.Request(
        endpoint,
        data=json.dumps({"jsonrpc":"2.0","id":rpc_id,"method":"tools/call","params":{"name":name,"arguments":args}}).encode(),
        headers={"Content-Type":"application/json","Authorization":f"Bearer {token}"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=20) as r:
        return json.loads(r.read().decode())["result"]
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        emit({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}})
    elif m == "session/new":
        cwd = msg["params"]["cwd"]
        srv = msg["params"]["mcpServers"][0]
        endpoint = srv["args"][srv["args"].index("--endpoint") + 1]
        token = {e["name"]: e["value"] for e in srv["env"]}["ARGS0_MCP_TOKEN"]
        emit({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"rb-sess"}})
    elif m == "session/prompt":
        full_prompt = "\n".join(p.get("text", "") for p in msg["params"]["prompt"] if isinstance(p, dict))
        prompt_text = full_prompt.split('Instruction\n')[-1]
        if "PARENT_A1_THEN_AWAIT" in prompt_text:
            with open(os.path.join(cwd, "src/a.rs"), "w") as f:
                f.write("A1\n")
            res = call(1, "delegate_to_role", {
                "target_role": "Coder",
                "tier": "light",
                "mode": "fresh",
                "write_paths": ["src/**"],
                "await_result": True,
                "instruction": "CHILD_EDIT_A2_AND_ESCALATE",
            })
            reply = "parent-after-child:" + res["content"][0]["text"]
        elif "CHILD_EDIT_A2_AND_ESCALATE" in prompt_text:
            assert open(os.path.join(cwd, "src/a.rs")).read() == "A1\n"
            # Simulate agent file edit with recorded tool_call + tool_call_update evidence on `src/a.rs`,
            # while a human concurrently edits `src/human.rs` inside `src/**` without tool-call attribution!
            emit({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"rb-sess","update":{"sessionUpdate":"tool_call","toolCallId":"tc-a2","title":"write_file","kind":"write","status":"in_progress","rawInput":{"Path":"src/a.rs"}}}})
            with open(os.path.join(cwd, "src/a.rs"), "w") as f:
                f.write("A2\n")
            emit({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"rb-sess","update":{"sessionUpdate":"tool_call_update","toolCallId":"tc-a2","status":"completed","rawInput":{"Path":"src/a.rs"}}}})
            with open(os.path.join(cwd, "src/human.rs"), "w") as f:
                f.write("H1_HUMAN_IDE\n")
            call(2, "request_escalation", {
                "reason": "need standard model",
                "category": "complex_invariant",
                "suggested_tier": "standard",
                "revert_worktree": True,
            })
            reply = "child-escalated"
        else:
            reply = "ok"
        emit({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"rb-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":reply}}}})
        emit({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}})
    elif rid is not None:
        emit({"jsonrpc":"2.0","id":rid,"result":{}})
"#,
        )
        .unwrap();

        let mut cfg = ProjectConfig::default_for_profile(&repo, args0_core::models::WorkspaceProfile::Dev);
        cfg.mcp.enabled = true;
        cfg.acp.auto_approve_permissions = true;
        cfg.delegation.policy = args0_core::models::DelegationPolicy::Auto;
        cfg.workflow.auto_rollback_on_light_escalation = true;
        let cmd_spec = AcpCommandSpec {
            program: "python3".into(),
            args: vec![script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.acp.agy = cmd_spec.clone();
        cfg.acp.codex = cmd_spec;
        for r in &mut cfg.roles {
            if r.name == "Coder" {
                r.models = vec![RoleModelBinding {
                    id: "lite".into(),
                    provider: AcpProvider::Agy,
                    model: Some("lite-m".into()),
                    thinking_level: None,
                    agent_mode: None,
                    acp_config: HashMap::new(),
                    tier: ModelTier::Light,
                    family: Some("gemini".into()),
                    quota_pool: None,
                    runner_node: None,
                    priority: 0,
                    enabled: true,
                    description: None,
                }];
            }
        }

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let mut state = AppState::new(repo.clone(), cfg.clone(), store, blobs, worktrees);
        state.agents_dir = root.join("agents");
        let planner = cfg.roles.iter().find(|r| r.name == "Planner").unwrap().clone();

        let inv = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Planner"),
                "PARENT_A1_THEN_AWAIT",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let parent_msg = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv.id,
            planner,
            inv.content,
            vec![],
            None,
            None,
        )
        .await
        .unwrap();

        assert!(
            parent_msg.content.contains("child-escalated"),
            "awaited child must have executed and returned to parent: {}",
            parent_msg.content
        );
        let wt_path = state.worktrees.resolve_worktree_path("thread-main").unwrap();
        // `#895 B1`: Child's light rollback restored `A1` (parent's pre-yield edit), NOT `A0`!
        assert_eq!(
            std::fs::read_to_string(wt_path.join("src/a.rs")).unwrap(),
            "A1\n"
        );
        // `#895 B4`: Unattributed human IDE edit inside `src/**` was NOT erased by rollback!
        assert_eq!(
            std::fs::read_to_string(wt_path.join("src/human.rs")).unwrap(),
            "H1_HUMAN_IDE\n"
        );
        // Parent's turn diff still carries its `A0 -> A1` attribution!
        let parent_diff =
            String::from_utf8(state.blobs.get(parent_msg.diff_blob.as_deref().unwrap()).unwrap())
                .unwrap();
        assert!(parent_diff.contains("+A1"), "{parent_diff}");

        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn review_906_scoped_commit_preserves_parent_diff_idle_reseed_and_lease_enforcement() {
        use args0_core::models::{GitPolicy, ModelTier, RoleModelBinding};
        use std::collections::HashMap;

        let root = std::env::temp_dir().join(format!("args0-rev906-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-B", "main"]);
        std::fs::write(repo.join("src/parent.rs"), "P0\n").unwrap();
        std::fs::write(repo.join("src/child.rs"), "C0\n").unwrap();
        std::fs::write(repo.join("src/unowned.rs"), "U0\n").unwrap();
        std::fs::write(repo.join("src/idle.rs"), "I0\n").unwrap();
        std::fs::write(repo.join("src/agent_next.rs"), "N0\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let script = root.join("rev906_acp.py");
        std::fs::write(
            &script,
            r#"import json, os, sys, urllib.request
endpoint = token = cwd = None
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def read_msg():
    for raw in sys.stdin:
        raw = raw.strip()
        if raw:
            return json.loads(raw)
    return None
def call(rpc_id, name, args):
    req = urllib.request.Request(
        endpoint,
        data=json.dumps({"jsonrpc":"2.0","id":rpc_id,"method":"tools/call","params":{"name":name,"arguments":args}}).encode(),
        headers={"Content-Type":"application/json","Authorization":f"Bearer {token}"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=20) as r:
        return json.loads(r.read().decode())["result"]
while True:
    msg = read_msg()
    if msg is None:
        break
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        emit({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{}}})
    elif m == "session/new":
        cwd = msg["params"]["cwd"]
        srv = msg["params"]["mcpServers"][0]
        endpoint = srv["args"][srv["args"].index("--endpoint") + 1]
        token = {e["name"]: e["value"] for e in srv["env"]}["ARGS0_MCP_TOKEN"]
        emit({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"rev906-sess"}})
    elif m == "session/prompt":
        full_prompt = "\n".join(p.get("text", "") for p in msg["params"]["prompt"] if isinstance(p, dict))
        prompt_text = full_prompt.split('Instruction\n')[-1]
        if "PARENT_EDIT_BOTH_AND_AWAIT_COMMIT" in prompt_text:
            with open(os.path.join(cwd, "src/parent.rs"), "w") as f:
                f.write("P1_UNFLUSHED_PARENT\n")
            with open(os.path.join(cwd, "src/child.rs"), "w") as f:
                f.write("C1_PRE_YIELD\n")
            res = call(1, "delegate_to_role", {
                "target_role": "Coder",
                "tier": "light",
                "mode": "fresh",
                "write_paths": ["src/child.rs"],
                "await_result": True,
                "instruction": "CHILD_COMMIT_AND_TEST_LEASE",
            })
            reply = "parent-done:" + res["content"][0]["text"]
        elif "CHILD_COMMIT_AND_TEST_LEASE" in prompt_text:
            # 1. Request permission for an unparseable file mutation under ScopedWrite -> must be rejected!
            emit({
                "jsonrpc": "2.0",
                "id": "perm-unparsed",
                "method": "session/request_permission",
                "params": {
                    "sessionId": "rev906-sess",
                    "toolCall": {"title": "edit_file", "kind": "edit", "rawInput": {}},
                    "options": [
                        {"optionId": "allow_once", "name": "Allow", "kind": "allow_once"},
                        {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                    ],
                },
            })
            perm_resp = read_msg()
            selected = perm_resp["result"]["outcome"]["optionId"]
            assert selected == "reject_once", f"expected reject_once for unparseable scoped mutation, got {perm_resp}"

            # 2. Legitimate scoped edit + git_commit on `src/child.rs`
            with open(os.path.join(cwd, "src/child.rs"), "w") as f:
                f.write("C2_COMMITTED_BY_CHILD\n")
            c_res = call(2, "git_commit", {
                "message": "feat: child scoped commit",
                "paths": ["src/child.rs"],
            })
            assert "commit_sha" in c_res["content"][0]["text"], f"git_commit failed: {c_res}"

            # 3. Simulate an unseen out-of-lease shell write (`src/unowned.rs`)
            with open(os.path.join(cwd, "src/unowned.rs"), "w") as f:
                f.write("U1_SHELL_WRITE\n")
            reply = "child-committed"
        elif "NEXT_TURN_AFTER_IDLE_EDIT" in prompt_text:
            with open(os.path.join(cwd, "src/agent_next.rs"), "w") as f:
                f.write("N1_AGENT\n")
            reply = "next-turn-done"
        else:
            reply = "ok"
        emit({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"rev906-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":reply}}}})
        emit({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}})
    elif rid is not None:
        emit({"jsonrpc":"2.0","id":rid,"result":{}})
"#,
        )
        .unwrap();

        let mut cfg =
            ProjectConfig::default_for_profile(&repo, args0_core::models::WorkspaceProfile::Dev);
        cfg.mcp.enabled = true;
        cfg.acp.auto_approve_permissions = true;
        cfg.git_policy = GitPolicy::BranchAuto;
        cfg.delegation.policy = args0_core::models::DelegationPolicy::Auto;
        let cmd_spec = AcpCommandSpec {
            program: "python3".into(),
            args: vec![script.to_string_lossy().into_owned()],
            env: HashMap::new(),
        };
        cfg.acp.agy = cmd_spec.clone();
        cfg.acp.codex = cmd_spec;
        for r in &mut cfg.roles {
            if r.name == "Planner" || r.name == "Coder" {
                r.git_policy = GitPolicy::BranchAuto;
            }
            if r.name == "Coder" {
                r.models = vec![RoleModelBinding {
                    id: "lite".into(),
                    provider: AcpProvider::Agy,
                    model: Some("lite-m".into()),
                    thinking_level: None,
                    agent_mode: None,
                    acp_config: HashMap::new(),
                    tier: ModelTier::Light,
                    family: Some("gemini".into()),
                    quota_pool: None,
                    runner_node: None,
                    priority: 0,
                    enabled: true,
                    description: None,
                }];
            }
        }

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let mut state = AppState::new(repo.clone(), cfg.clone(), store, blobs, worktrees);
        state.agents_dir = root.join("agents");
        let planner = cfg.roles.iter().find(|r| r.name == "Planner").unwrap().clone();

        let inv1 = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Planner"),
                "PARENT_EDIT_BOTH_AND_AWAIT_COMMIT",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let parent_msg = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv1.id,
            planner.clone(),
            inv1.content,
            vec![],
            None,
            None,
        )
        .await
        .unwrap();

        assert!(
            parent_msg.content.contains("child-committed"),
            "expected child commit result in parent output: {}",
            parent_msg.content
        );
        // Major #5: child's unattributed out-of-lease shell write was surfaced in both child
        // metadata/warning and parent's awaited delegation result!
        assert!(
            parent_msg.content.contains("unattributed:src/unowned.rs"),
            "parent delegation result must surface child lease_violations: {}",
            parent_msg.content
        );
        let all_msgs = state.store.list_messages(Some("main"), 50).unwrap();
        let child_msg = all_msgs
            .iter()
            .find(|m| m.kind == MessageKind::Result && m.role.as_deref() == Some("Coder"))
            .expect("child result persisted");
        assert!(
            child_msg.content.contains("[args0 lease warning:")
                && child_msg.content.contains("unattributed:src/unowned.rs"),
            "child turn output must surface lease warning: {}",
            child_msg.content
        );

        // Major #2: Parent's unflushed dirty edit on `src/parent.rs` MUST still be present in
        // Parent's turn_diff (never swallowed by Child's post-commit baseline refresh)!
        let parent_diff = String::from_utf8(
            state
                .blobs
                .get(parent_msg.diff_blob.as_deref().expect("parent diff blob"))
                .unwrap(),
        )
        .unwrap();
        assert!(
            parent_diff.contains("+P1_UNFLUSHED_PARENT"),
            "parent's unflushed edit on src/parent.rs must survive child's git_commit: {parent_diff}"
        );

        // Major #3: While the worktree is idle between turns, a human edits `src/idle.rs`.
        // The next ExclusiveWrite turn must reseed `canonical_tree` and NOT attribute `src/idle.rs`!
        let wt_path = state.worktrees.resolve_worktree_path("thread-main").unwrap();
        std::fs::write(wt_path.join("src/idle.rs"), "I1_IDLE_HUMAN_EDIT\n").unwrap();

        let inv2 = state
            .store
            .insert_message(
                "main",
                MessageKind::Invocation,
                Some("Planner"),
                "NEXT_TURN_AFTER_IDLE_EDIT",
                &[],
                None,
                None,
                None,
                &HashMap::new(),
            )
            .unwrap();
        let next_msg = dispatch::run_role_dispatch(
            state.clone(),
            "main".into(),
            inv2.id,
            planner,
            inv2.content,
            vec![],
            None,
            None,
        )
        .await
        .unwrap();
        let next_diff = String::from_utf8(
            state
                .blobs
                .get(next_msg.diff_blob.as_deref().expect("next diff blob"))
                .unwrap(),
        )
        .unwrap();
        assert!(next_diff.contains("+N1_AGENT"), "{next_diff}");
        assert!(
            !next_diff.contains("I1_IDLE_HUMAN_EDIT") && !next_diff.contains("src/idle.rs"),
            "idle human edit between turns must NOT be attributed to next turn's diff: {next_diff}"
        );

        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn reload_config_updates_state_and_broadcasts_events() {
        let root = std::env::temp_dir().join(format!(
            "args0-reload-events-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(repo.join("README.md"), "# reload\n").unwrap();

        let initial_cfg = ProjectConfig::default_for_project(&repo);
        initial_cfg.save(&repo).unwrap();

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), initial_cfg.clone(), store, blobs, worktrees);
        let token = state.api_token().to_string();

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let timeout = std::time::Duration::from_secs(5);
        async fn drain_until_sentinel(
            ws: &mut TestWsClient,
            seq: i64,
            timeout: std::time::Duration,
        ) -> Vec<Value> {
            let mut events = Vec::new();
            loop {
                let ev = ws.recv_json_timeout(timeout).await;
                if ev["type"] == "worktrees_updated" && ev["seq"].as_i64() == Some(seq) {
                    return events;
                }
                events.push(ev);
            }
        }

        let (code, _, unauth_ws) = ws_connect(addr, &[]).await;
        assert_eq!(code, 101);
        let mut unauth_ws = unauth_ws.unwrap();
        let _ = unauth_ws.recv_json_timeout(timeout).await; // snapshot

        let auth_hdr = format!("Bearer {token}");
        let (code, _, auth_ws) = ws_connect(addr, &[("Authorization", &auth_hdr)]).await;
        assert_eq!(code, 101);
        let mut auth_ws = auth_ws.unwrap();
        let _ = auth_ws.recv_json_timeout(timeout).await; // snapshot

        // Modify .args0/config.toml on disk across multiple sections.
        let mut updated_cfg = initial_cfg.clone();
        updated_cfg.project_name = "reloaded-project".to_string();
        let mut new_role = updated_cfg.roles[0].clone();
        new_role.name = "Auditor".to_string();
        updated_cfg.roles.push(new_role);
        let mut secret_check = args0_core::checks::CheckSpec::new("lint", "echo ok");
        secret_check
            .env
            .insert("SECRET_CHECK_TOKEN".into(), "SUPER_SECRET_42".into());
        updated_cfg.checks = vec![secret_check];
        updated_cfg.services = vec![args0_core::services::ServiceSpec::new(
            "web",
            "python3 -m http.server",
        )];
        updated_cfg.runners.push(args0_core::config::RunnerNodeConfig {
            id: "gpu-box".into(),
            name: "GPU Box".into(),
            transport: args0_core::config::RunnerTransport::Tcp {
                address: "127.0.0.1:7499".into(),
            },
            auth_token: None,
            auth_token_env: None,
            tags: vec!["gpu".into()],
            enabled: true,
            timeout_secs: 30,
        });
        updated_cfg.optimizer.daily_token_budget = Some(123_456);
        updated_cfg.delegation.max_depth = 7;
        updated_cfg.backup.interval_hours = 12;
        updated_cfg.save(&repo).unwrap();

        let (code, body) =
            http_request_auth(addr, "POST", "/api/project/config/reload", &token, None).await;
        assert_eq!(code, 200, "{body}");
        let report: state::ConfigReloadReport = serde_json::from_str(&body).unwrap();
        assert_eq!(report.project, "reloaded-project");
        for section in [
            "project",
            "roles",
            "checks",
            "services",
            "runners",
            "optimizer",
            "delegation",
            "backup",
        ] {
            assert!(
                report.changed_sections.iter().any(|s| s == section),
                "expected {section} in {:?}",
                report.changed_sections
            );
        }

        // Verify in-memory state and RunnerManager synced.
        let snap = state.config_snapshot();
        assert_eq!(snap.project_name, "reloaded-project");
        assert!(snap.roles.iter().any(|r| r.name == "Auditor"));
        assert_eq!(snap.checks.len(), 1);
        assert_eq!(snap.services.len(), 1);
        assert_eq!(snap.optimizer.daily_token_budget, Some(123_456));
        assert_eq!(snap.delegation.max_depth, 7);
        assert_eq!(snap.backup.interval_hours, 12);
        let runners = state.runners.snapshot_views(&state).await;
        assert!(runners.iter().any(|r| r.id == "gpu-box"));

        // Verify WS events and protected-event filtering.
        state.broadcast_json(&serde_json::json!({ "type": "worktrees_updated", "seq": 99 }));
        let auth_events = drain_until_sentinel(&mut auth_ws, 99, timeout).await;
        let unauth_events = drain_until_sentinel(&mut unauth_ws, 99, timeout).await;

        assert!(auth_events.iter().any(|e| e["type"] == "config_reloaded"));
        assert!(auth_events
            .iter()
            .any(|e| e["type"] == "checks_config_updated"
                && e.to_string().contains("SUPER_SECRET_42")));
        assert!(auth_events
            .iter()
            .any(|e| e["type"] == "services_config_updated"));

        assert!(unauth_events.iter().any(|e| e["type"] == "config_reloaded"));
        assert!(!unauth_events.iter().any(|e| matches!(
            e["type"].as_str(),
            Some("checks_config_updated" | "services_config_updated")
        )));
        assert!(!unauth_events
            .iter()
            .any(|e| e.to_string().contains("SUPER_SECRET_42")));

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn reload_config_rejects_invalid_toml_and_preserves_previous_config() {
        let root = std::env::temp_dir().join(format!(
            "args0-reload-invalid-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&data).unwrap();

        let mut initial_cfg = ProjectConfig::default_for_project(&repo);
        initial_cfg.project_name = "stable-project".to_string();
        let cfg_path = initial_cfg.save(&repo).unwrap();

        let store = Store::open(data.join("state.db")).unwrap();
        let blobs = BlobStore::open(data.join("blobs")).unwrap();
        let worktrees = WorktreeManager::new(&repo, data.join("worktrees"));
        let state = AppState::new(repo.clone(), initial_cfg, store, blobs, worktrees);
        let token = state.api_token().to_string();

        let app = api::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Malformed TOML syntax.
        std::fs::write(&cfg_path, "project_name = \"broken\n[[checks").unwrap();
        let (code, body) =
            http_request_auth(addr, "POST", "/api/project/config/reload", &token, None).await;
        assert_eq!(code, 400, "{body}");
        let err_json: Value = serde_json::from_str(&body).unwrap();
        assert!(err_json["error"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(state.config_snapshot().project_name, "stable-project");

        // 2. Valid TOML but invalid [[checks]] (empty command).
        std::fs::write(
            &cfg_path,
            "project_name = \"bad-checks\"\n\n[[checks]]\nname = \"empty\"\ncommand = \"   \"\n",
        )
        .unwrap();
        let (code, body) =
            http_request_auth(addr, "POST", "/api/project/config/reload", &token, None).await;
        assert_eq!(code, 400, "{body}");
        assert_eq!(state.config_snapshot().project_name, "stable-project");

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn reload_config_reloads_user_acp_layer_and_self_update() {
        let root = std::env::temp_dir().join(format!(
            "args0-reload-user-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let mut initial_cfg = ProjectConfig::default_for_project(&repo);
        initial_cfg.project_name = "user-layer-proj".to_string();
        initial_cfg.save(&repo).unwrap();

        let user_cfg_path = root.join("user-config.toml");
        std::fs::write(
            &user_cfg_path,
            r#"
[self_update]
mode = "off"
poll_secs = 60

[acp.custom.myagent]
program = "/usr/bin/old-agent"
"#,
        )
        .unwrap();

        let updater = Arc::new(self_update::SelfUpdater::new(
            args0_core::config::UserConfig::load_from_path(&user_cfg_path).self_update,
        ));
        assert_eq!(
            updater.config().mode,
            args0_core::config::SelfUpdateMode::Off
        );

        let auth = Arc::new(args0_server::auth::AuthManager::new("admin-secret", None).unwrap());
        let d = daemon::DaemonState::new(
            daemon::DaemonConfig {
                auth,
                allowed_origins: Arc::new(vec![]),
                require_auth_always: true,
                preview_origin: None,
                registry_path: None,
                credential_env_names: vec![],
                self_update: Some(Arc::clone(&updater)),
            },
            axum::Router::new(),
        );
        let entry = d.add_project(repo.clone(), false).await.unwrap();

        // Update user config on disk.
        std::fs::write(
            &user_cfg_path,
            r#"
[self_update]
mode = "manual"
poll_secs = 42

[acp.custom.myagent]
program = "/usr/bin/new-agent"
"#,
        )
        .unwrap();

        let report = d.reload_all_configs_with(&user_cfg_path).await;
        assert!(report.self_update_changed);
        assert_eq!(
            updater.config().mode,
            args0_core::config::SelfUpdateMode::Manual
        );
        assert_eq!(updater.config().poll_secs, 42);
        assert_eq!(report.projects.len(), 1);
        assert!(report.projects[0].error.is_none());
        let proj = d.project(&entry.id).unwrap();
        assert_eq!(
            proj.state
                .config_snapshot()
                .acp
                .custom
                .get("myagent")
                .map(|s| s.program.as_str()),
            Some("/usr/bin/new-agent")
        );

        d.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn reload_config_endpoint_enforces_auth() {
        let root = std::env::temp_dir().join(format!(
            "args0-reload-auth-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        ProjectConfig::default_for_project(&repo)
            .save(&repo)
            .unwrap();

        let auth = Arc::new(args0_server::auth::AuthManager::new("admin-tok", None).unwrap());
        let pair_code = auth
            .create_pairing_code(Some(Duration::from_secs(60)))
            .code;
        let device = auth
            .exchange_pairing_code(
                &pair_code,
                "phone",
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            )
            .unwrap();
        let device_token = device.token;

        let d = daemon::DaemonState::new(
            daemon::DaemonConfig {
                auth,
                allowed_origins: Arc::new(vec![]),
                require_auth_always: true,
                preview_origin: None,
                registry_path: None,
                credential_env_names: vec![],
                self_update: None,
            },
            axum::Router::new(),
        );
        let _id = d.add_project(repo.clone(), false).await.unwrap();

        let app = daemon::daemon_router(d.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        // 1. Unauthenticated requests are rejected with 401.
        let (code, _) = http_request(addr, "POST", "/api/project/config/reload", None).await;
        assert_eq!(code, 401);
        let (code, _) = http_request(addr, "POST", "/api/system/config/reload", None).await;
        assert_eq!(code, 401);

        // 2. Paired device token can reload a project, but NOT system-wide config (403).
        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/project/config/reload",
            &device_token,
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let (code, _) = http_request_auth(
            addr,
            "POST",
            "/api/system/config/reload",
            &device_token,
            None,
        )
        .await;
        assert_eq!(code, 403);

        // 3. Admin token succeeds on /api/system/config/reload.
        let (code, body) = http_request_auth(
            addr,
            "POST",
            "/api/system/config/reload",
            "admin-tok",
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");

        server_task.abort();
        d.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&root);
    }
}
