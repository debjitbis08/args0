use anyhow::Result;
use args0_acp::client::{probe_availability, AcpAvailability};
use args0_acp::worktree::WorktreeManager;
use args0_core::config::{external_data_dir, ProjectConfig};
use args0_core::models::{Message, MessageKind};
use args0_core::optimizer::OptimizationPipeline;
use args0_core::packet::assemble_packet;
use args0_core::parser::parse_tokens;
use args0_store::artifacts::{seal_directory, verify_directory};
use args0_store::blobs::BlobStore;
use args0_store::db::Store;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::broadcast;
use tower_http::cors::CorsLayer;
use tower_http::services::{ServeDir, ServeFile};
use tracing::info;

#[derive(Parser)]
#[command(name = "args0", about = "Open-source ACP multi-agent research workbench")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize `.args0/config.toml` in a project directory.
    Init {
        #[arg(long, default_value = ".")]
        project: PathBuf,
    },
    /// Run the args0 HTTP + WebSocket daemon (and serve the SolidJS PWA).
    Serve {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long, default_value = "127.0.0.1:7420")]
        bind: SocketAddr,
        #[arg(long)]
        web_dist: Option<PathBuf>,
    },
    /// Create a hot, zstd-compressed SQLite backup snapshot.
    Backup {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Seal or verify large Tier-2 experiment artifact directories.
    Artifact {
        #[command(subcommand)]
        action: ArtifactCommands,
    },
}

#[derive(Subcommand)]
enum ArtifactCommands {
    /// Seal an artifact directory and write a SHA-256 manifest JSON.
    Seal {
        #[arg(long)]
        name: String,
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        manifest_out: PathBuf,
    },
    /// Verify an artifact directory against a sealed SHA-256 manifest JSON.
    Verify {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        manifest: PathBuf,
    },
}

#[derive(Clone)]
struct AppState {
    project_root: PathBuf,
    config: Arc<ProjectConfig>,
    store: Store,
    blobs: BlobStore,
    worktrees: WorktreeManager,
    acp_status: AcpAvailability,
    tx: broadcast::Sender<String>,
}

#[derive(Serialize)]
struct HealthResponse {
    ok: bool,
    project: String,
    data_dir: String,
    acp: AcpAvailability,
}

#[derive(Deserialize)]
struct SearchParams {
    q: String,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientEvent {
    PostNote {
        conversation_id: String,
        content: String,
    },
    Dispatch {
        conversation_id: String,
        content: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "args0=info,tower_http=info".into()),
        )
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Init { project } => {
            let cfg = ProjectConfig::default_for_project(&project);
            let path = cfg.save(&project)?;
            println!("Initialized {}", path.display());
        }
        Commands::Backup { project, out } => {
            let data_dir = external_data_dir(&project);
            let store = Store::open(data_dir.join("state.db"))?;
            let snap = store.backup_compressed(&out)?;
            println!("Created backup snapshot: {}", snap.display());
        }
        Commands::Artifact { action } => match action {
            ArtifactCommands::Seal {
                name,
                dir,
                manifest_out,
            } => {
                let manifest = seal_directory(&name, &dir, None, None, None)?;
                let json = serde_json::to_string_pretty(&manifest)?;
                std::fs::write(&manifest_out, json)?;
                println!(
                    "Sealed {} ({} files, {} bytes, root={})",
                    manifest.name,
                    manifest.files.len(),
                    manifest.total_bytes,
                    manifest.sha256_root
                );
            }
            ArtifactCommands::Verify { dir, manifest } => {
                let raw = std::fs::read_to_string(&manifest)?;
                let parsed = serde_json::from_str(&raw)?;
                let mismatches = verify_directory(&dir, &parsed)?;
                if mismatches.is_empty() {
                    println!("OK: all files verified against manifest.");
                } else {
                    for m in &mismatches {
                        eprintln!("MISMATCH: {m}");
                    }
                    std::process::exit(1);
                }
            }
        },
        Commands::Serve {
            project,
            bind,
            web_dist,
        } => {
            run_server(project, bind, web_dist).await?;
        }
    }

    Ok(())
}

async fn run_server(project_root: PathBuf, bind: SocketAddr, web_dist: Option<PathBuf>) -> Result<()> {
    let project_root = project_root.canonicalize().unwrap_or(project_root);
    let config = Arc::new(ProjectConfig::load_or_default(&project_root)?);
    let data_dir = external_data_dir(&project_root);
    let store = Store::open(data_dir.join("state.db"))?;
    let blobs = BlobStore::open(data_dir.join("blobs"))?;
    let worktrees = WorktreeManager::new(&project_root, data_dir.join("worktrees"));
    let acp_status = probe_availability(&config.acp);
    let (tx, _) = broadcast::channel::<String>(256);

    info!(
        project = %config.project_name,
        data_dir = %data_dir.display(),
        agy = acp_status.agy,
        claude_code = acp_status.claude_code,
        codex = acp_status.codex,
        "Starting args0 server"
    );

    let state = AppState {
        project_root: project_root.clone(),
        config,
        store,
        blobs,
        worktrees,
        acp_status,
        tx,
    };

    let mut app = Router::new()
        .route("/api/health", get(health))
        .route("/api/search", get(search))
        .route("/ws", get(ws_handler))
        .layer(CorsLayer::permissive())
        .with_state(state);

    let dist_dir = web_dist.unwrap_or_else(|| PathBuf::from("web/dist"));
    if dist_dir.is_dir() {
        let index = dist_dir.join("index.html");
        app = app.fallback_service(ServeDir::new(dist_dir).not_found_service(ServeFile::new(index)));
    }

    let listener = tokio::net::TcpListener::bind(bind).await?;
    info!("Listening on http://{bind}");
    axum::serve(listener, app).await?;
    Ok(())
}

async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        ok: true,
        project: state.config.project_name.clone(),
        data_dir: external_data_dir(&state.project_root)
            .to_string_lossy()
            .into_owned(),
        acp: state.acp_status.clone(),
    })
}

async fn search(
    State(state): State<AppState>,
    Query(params): Query<SearchParams>,
) -> Json<Vec<Message>> {
    let hits = state
        .store
        .search_messages(&params.q, 50)
        .unwrap_or_default();
    Json(hits)
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<AppState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: AppState) {
    let snapshot = serde_json::json!({
        "type": "snapshot",
        "project": state.config.project_name,
        "git_policy": state.config.git_policy,
        "roles": state.config.roles,
        "acp": state.acp_status,
        "conversations": state.store.list_conversations().unwrap_or_default(),
        "messages": state.store.list_messages(None, 200).unwrap_or_default(),
    });
    if socket
        .send(WsMessage::Text(snapshot.to_string().into()))
        .await
        .is_err()
    {
        return;
    }

    let mut rx = state.tx.subscribe();
    loop {
        tokio::select! {
            Ok(broadcast_msg) = rx.recv() => {
                if socket.send(WsMessage::Text(broadcast_msg.into())).await.is_err() {
                    break;
                }
            }
            Some(Ok(msg)) = socket.recv() => {
                if let WsMessage::Text(txt) = msg {
                    if let Ok(evt) = serde_json::from_str::<ClientEvent>(&txt) {
                        handle_client_event(evt, &state).await;
                    }
                } else if matches!(msg, WsMessage::Close(_)) {
                    break;
                }
            }
            else => break,
        }
    }
}

async fn handle_client_event(evt: ClientEvent, state: &AppState) {
    match evt {
        ClientEvent::PostNote {
            conversation_id,
            content,
        } => {
            let parsed = parse_tokens(&content);
            if let Ok(msg) = state.store.insert_message(
                &conversation_id,
                MessageKind::Note,
                None,
                &content,
                &parsed.refs,
                None,
                None,
                None,
                &HashMap::new(),
            ) {
                let payload = serde_json::json!({ "type": "message", "message": msg });
                let _ = state.tx.send(payload.to_string());
            }
        }
        ClientEvent::Dispatch {
            conversation_id,
            content,
        } => {
            let parsed = parse_tokens(&content);
            let target_role_name = parsed
                .roles
                .first()
                .cloned()
                .unwrap_or_else(|| state.config.default_role.clone());

            let inv_msg = match state.store.insert_message(
                &conversation_id,
                MessageKind::Invocation,
                Some(&target_role_name),
                &content,
                &parsed.refs,
                None,
                None,
                None,
                &HashMap::new(),
            ) {
                Ok(m) => m,
                Err(_) => return,
            };
            let _ = state.tx.send(
                serde_json::json!({ "type": "message", "message": inv_msg }).to_string(),
            );

            // Assemble & optimize minimal #ID packet (M1 wires live ACP streaming here).
            if let Some(role) = state
                .config
                .roles
                .iter()
                .find(|r| r.name.eq_ignore_ascii_case(&target_role_name))
            {
                let ref_msgs = state
                    .store
                    .get_messages_by_ids(&parsed.refs)
                    .unwrap_or_default();
                let packet = assemble_packet(role, None, &content, &ref_msgs);
                let pipeline = OptimizationPipeline::from_config(&state.config.optimizer);
                if let Ok((opt_packet, report)) = pipeline.run(packet).await {
                    let preview = format!(
                        "[args0 M0 packet ready for @{} via {:?} — {} chars (was {}, refs: {:?})]\n\
                         Live ACP subprocess streaming lands in M1.",
                        role.name,
                        role.provider,
                        opt_packet.estimated_input_chars,
                        report.chars_before,
                        opt_packet.referenced_ids
                    );
                    let _ = state.blobs.put(opt_packet.user_prompt.as_bytes());
                    let _ = state.worktrees.head_commit().await;
                    if let Ok(res_msg) = state.store.insert_message(
                        &conversation_id,
                        MessageKind::Result,
                        Some(&role.name),
                        &preview,
                        &parsed.refs,
                        None,
                        None,
                        None,
                        &HashMap::new(),
                    ) {
                        let _ = state.tx.send(
                            serde_json::json!({ "type": "message", "message": res_msg })
                                .to_string(),
                        );
                    }
                }
            }
        }
    }
}
