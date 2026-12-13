mod api;
mod dispatch;
mod state;
mod web_assets;

use anyhow::Result;
use args0_acp::client::{binary_exists, probe_availability, probe_provider_catalog, ProviderCatalog};
use args0_acp::worktree::WorktreeManager;
use args0_core::config::{external_data_dir, ProjectConfig};
use args0_store::artifacts::{seal_directory, verify_directory};
use args0_store::blobs::BlobStore;
use args0_store::db::Store;
use clap::{Parser, Subcommand};
use state::AppState;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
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
    let config = ProjectConfig::load_or_default(&project_root)?;
    let data_dir = external_data_dir(&project_root);
    let store = Store::open(data_dir.join("state.db"))?;
    let blobs = BlobStore::open(data_dir.join("blobs"))?;
    let worktrees = WorktreeManager::new(&project_root, data_dir.join("worktrees"));
    let acp_status = probe_availability(&config.acp);

    info!(
        project = %config.project_name,
        data_dir = %data_dir.display(),
        agy = acp_status.agy,
        claude_code = acp_status.claude_code,
        codex = acp_status.codex,
        "Starting args0 server"
    );

    let state = AppState::new(project_root, config, store, blobs, worktrees);
    spawn_startup_catalog_probe(state.clone());
    let app = attach_web_ui(api::router(state), web_dist)?;

    let listener = tokio::net::TcpListener::bind(bind).await?;
    info!("Listening on http://{bind}");
    axum::serve(listener, app).await?;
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
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use args0_acp::client::PermissionDecision;
    use args0_core::config::{AcpCommandSpec, ProjectConfig};
    use args0_core::models::{AcpProvider, GitPolicy, MessageKind, Role, RoleClass, SessionMode};
    use serde_json::Value;
    use std::collections::HashMap;
    use std::process::Command as StdCommand;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use uuid::Uuid;

    async fn http_request_full(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> (u16, String, String) {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = if let Some(b) = body {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                b.len()
            )
        } else {
            format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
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
            kernel_access: true,
            want_verdict: false,
            can_record: true,
            can_search_records: true,
            can_delegate: true,
            auto_approve_permissions: Some(false),
            standing_discipline: "Be concise.".into(),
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
        assert_eq!(wt_json[0]["slug"].as_str().unwrap(), "main-proposer");

        server_task.abort();
        // Shutdown persistent session cleanly before removing temp dir.
        state.sessions.reset_session("main", "Proposer").await;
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
        let (code, wt_status_body) = http_get(addr, "/api/worktrees/main-runner/status").await;
        assert_eq!(code, 200);
        let wt_status_json: Value = serde_json::from_str(&wt_status_body).unwrap();
        assert!(wt_status_json["has_confirmed_verdict"].as_bool().unwrap());
        assert_eq!(wt_status_json["dirty_files"].as_u64().unwrap(), 2);

        // Dirty target repo produces 409 Conflict on Head promote.
        std::fs::write(repo.join("dirty.tmp"), "dirty").unwrap();
        let (code, _) = http_request(
            addr,
            "POST",
            "/api/worktrees/main-runner/promote",
            Some(r#"{"mode":"head","files":["src/lib.rs"],"message":"promote gate fix"}"#),
        )
        .await;
        assert_eq!(code, 409);
        std::fs::remove_file(repo.join("dirty.tmp")).unwrap();

        // Clean repo promotes cleanly and records audit trail.
        let (code, prom_body) = http_request(
            addr,
            "POST",
            "/api/worktrees/main-runner/promote",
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
            "/api/worktrees/main-runner/discard",
            Some(r#"{}"#),
        )
        .await;
        assert_eq!(code, 204);

        server_task.abort();
        state.sessions.reset_all_sessions().await;
        let _ = std::fs::remove_dir_all(&root);
    }
}
