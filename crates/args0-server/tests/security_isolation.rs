//! SEC-5 (multi-project isolation) proof obligations: two live projects in one daemon, with
//! conversations, files, WebSocket snapshots and previews never crossing project boundaries.

mod common;

use axum::http::{Method, StatusCode};
use common::{git, http, start, ws_connect, Opts};
use serde_json::json;
use std::time::{Duration, Instant};

const HELPER_ENV: &str = "ARGS0_SECURITY_ISOLATION_UPSTREAM";

/// Not a real test: when run by the daemon as a `[[services]]` command, serves a tiny HTTP
/// app that identifies itself.
#[test]
#[ignore = "helper process for the preview isolation test"]
fn isolation_upstream_helper() {
    if std::env::var(HELPER_ENV).as_deref() != Ok("1") {
        return;
    }
    let port: u16 = std::env::var("PORT").unwrap().parse().unwrap();
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(async move {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .unwrap();
            let app = axum::Router::new().fallback(|| async { "alpha-service" });
            axum::serve(listener, app).await.unwrap();
        });
}

#[tokio::test]
async fn two_projects_in_one_daemon_stay_isolated() {
    let helper = std::env::current_exe().unwrap();
    let services = format!(
        "\n[[services]]\nname = \"web\"\ncmd = \"exec '{}' --exact isolation_upstream_helper --ignored --nocapture --test-threads=1\"\nready_timeout_secs = 60\n[services.env]\n{HELPER_ENV} = \"1\"\n",
        helper.display()
    );
    let d = start(Opts {
        projects: vec![("alpha", services.clone()), ("beta", services)],
        extra_args: vec!["--require-auth".into()],
        ..Default::default()
    })
    .await;
    let projects = d.project_ids().await;
    assert_eq!(projects.len(), 2);
    let a = projects.iter().find(|p| p.1 == "alpha").unwrap().0.clone();
    let b = projects.iter().find(|p| p.1 == "beta").unwrap().0.clone();
    assert_ne!(a, b);
    let pa = |rest: &str| format!("/api/p/{a}/{rest}");
    let pb = |rest: &str| format!("/api/p/{b}/{rest}");

    // Unknown project ids 404 (authenticated), for HTTP and WebSocket.
    let auth = d.bearer();
    for path in [
        "/api/p/nope-0123456789ab/conversations",
        "/api/p/nope-0123456789ab/ws",
        "/api/p/..%2Falpha/conversations",
        "/api/p/",
    ] {
        let r = d.get(path, &[("authorization", auth.as_str())]).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(
        ws_connect(
            d.addr,
            "/api/p/nope-0123456789ab/ws",
            &[("authorization", auth.as_str())]
        )
        .await
        .err(),
        Some(404)
    );

    // Conversations are per project.
    let r = d
        .admin(
            Method::POST,
            &pa("conversations"),
            Some(json!({"title": "alpha-only thread"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let conv_id = r.json()["id"].as_str().unwrap().to_string();
    let la = d.admin(Method::GET, &pa("conversations"), None).await.body;
    let lb = d.admin(Method::GET, &pb("conversations"), None).await.body;
    assert!(la.contains("alpha-only thread"));
    assert!(!lb.contains("alpha-only thread") && !lb.contains(&conv_id));
    // Legacy routes hit the default (first loaded) project.
    let legacy = d.admin(Method::GET, "/api/conversations", None).await.body;
    assert!(legacy.contains("alpha-only thread"));
    // Mutating alpha's conversation through beta's scope fails.
    let r = d
        .admin(
            Method::PATCH,
            &pb(&format!("conversations/{conv_id}")),
            Some(json!({"title": "pwned"})),
        )
        .await;
    assert_ne!(r.status, StatusCode::OK, "{}", r.body);
    assert!(d
        .admin(Method::GET, &pa("conversations"), None)
        .await
        .body
        .contains("alpha-only thread"));

    // Files are per project; beta can't reach alpha's tree.
    std::fs::write(d.projects[0].join("alpha-secret.txt"), "ALPHA-SECRET").unwrap();
    let r = d
        .admin(
            Method::GET,
            &pa("files/content?path=alpha-secret.txt"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.body.contains("ALPHA-SECRET"));
    for path in [
        "alpha-secret.txt",
        "../alpha/alpha-secret.txt",
        "..%2Falpha%2Falpha-secret.txt",
        d.projects[0].join("alpha-secret.txt").to_str().unwrap(),
    ] {
        let r = d
            .admin(
                Method::GET,
                &pb(&format!("files/content?path={path}")),
                None,
            )
            .await;
        assert_ne!(r.status, StatusCode::OK, "{path}");
        assert!(!r.body.contains("ALPHA-SECRET"), "{path}");
    }

    // WebSocket snapshots are scoped to the addressed project.
    for (id, name) in [(&a, "alpha"), (&b, "beta")] {
        let mut ws = ws_connect(
            d.addr,
            &format!("/api/p/{id}/ws"),
            &[("authorization", auth.as_str())],
        )
        .await
        .expect("project WS");
        let snap = ws.snapshot().await;
        assert_eq!(snap["project"], name);
        assert_eq!(snap["services_project_id"], id.as_str());
        let has_alpha_conv = snap["conversations"]
            .to_string()
            .contains("alpha-only thread");
        assert_eq!(has_alpha_conv, name == "alpha");
    }

    // Previews resolve only under the owning project's id.
    let wt = d
        .xdg
        .join(format!("args0/projects/{a}/worktrees/thread-iso"));
    git(
        &d.projects[0],
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "thread-iso",
            wt.to_str().unwrap(),
        ],
    );
    let r = d
        .admin(
            Method::POST,
            &pa("worktrees/thread-iso/services/web/start"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.json()["project_id"], a.as_str());
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let v = d
            .admin(Method::GET, &pa("worktrees/thread-iso/services"), None)
            .await
            .json();
        match v["services"][0]["instance"]["status"].as_str() {
            Some("ready") => break,
            Some("failed") | Some("stopped") => panic!("service failed: {v}"),
            _ => {}
        }
        assert!(Instant::now() < deadline, "service never became ready");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let r = http(
        d.preview,
        Method::GET,
        &format!("/preview/{a}/thread-iso/web/"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body, "alpha-service");
    let r = http(
        d.preview,
        Method::GET,
        &format!("/preview/{b}/thread-iso/web/"),
        &[],
        None,
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::NOT_FOUND,
        "alpha's service leaked under beta's id"
    );
    // Beta doesn't even know alpha's worktree.
    let v = d
        .admin(Method::GET, &pb("worktrees/thread-iso/services"), None)
        .await;
    assert_eq!(v.status, StatusCode::NOT_FOUND, "{}", v.body);
    assert!(!d
        .admin(Method::GET, &pb("services"), None)
        .await
        .body
        .contains("thread-iso\""));

    // Unloading beta makes its scope (and previews) disappear; alpha is unaffected.
    let r = d
        .admin(Method::DELETE, &format!("/api/projects/{b}"), None)
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(
        d.admin(Method::GET, &pb("conversations"), None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        d.admin(Method::GET, &pa("conversations"), None)
            .await
            .status,
        StatusCode::OK
    );
    let r = d
        .admin(Method::DELETE, &format!("/api/projects/{a}"), None)
        .await;
    assert_eq!(
        r.status,
        StatusCode::CONFLICT,
        "the last project can't be removed"
    );

    // Re-adding beta by path restores it under the same deterministic id and persists it.
    let r = d
        .admin(
            Method::POST,
            "/api/projects",
            Some(json!({"path": d.projects[1].to_str().unwrap()})),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(r.json()["id"], b.as_str());
    let registry = std::fs::read_to_string(d.xdg.join("args0/projects.toml")).unwrap();
    assert!(registry.contains(d.projects[1].to_str().unwrap()));

    let r = d
        .admin(
            Method::POST,
            &pa("worktrees/thread-iso/services/web/stop"),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn cold_reviewers_pack_live_diff_and_exclude_parent_tool_history() {
    use args0_core::checks::{CheckRun, CheckStatus};
    use args0_core::models::MessageKind;
    use args0_store::{blobs::BlobStore, db::Store};
    use common::Frame;
    use std::{collections::HashMap, fs};

    let script = r#"
import json, sys
for raw in sys.stdin:
    msg = json.loads(raw)
    if "id" not in msg:
        continue
    method = msg.get("method")
    if method == "initialize":
        out = {"protocolVersion": 1, "agentCapabilities": {}}
    elif method == "session/new":
        out = {"sessionId": "review"}
    elif method == "session/prompt":
        prompt = json.dumps(msg["params"]["prompt"])
        assert "worker_history_only" not in prompt, prompt
        assert "WORKER_TRANSCRIPT_ONLY" not in prompt, prompt
        out = {"stopReason": "end_turn"}
    else:
        out = {}
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": out}), flush=True)
"#;
    let mut config = format!(
        "[acp.custom.review-fixture]\nprogram = \"python3\"\nargs = [\"-c\", {}]\n[mcp]\nenabled = false\n",
        json!(script)
    );
    for (name, policy) in [
        ("ScratchReview", "scratch"),
        ("SharedReview", "review-gated"),
    ] {
        config.push_str(&format!(
            r#"
[[roles]]
name = "{name}"
provider = {{ custom = "review-fixture" }}
role_class = "reviewer"
git_policy = "{policy}"
worktree_scope = "thread"
default_mode = "fresh"
"#
        ));
    }
    let d = start(Opts {
        projects: vec![("alpha", config)],
        extra_args: vec!["--require-auth".into()],
        ..Default::default()
    })
    .await;
    let project = &d.projects[0];
    fs::write(
        project.join("worker_history_only.rs"),
        "fn worker_history_only() {}\n",
    )
    .unwrap();
    fs::write(
        project.join("review.rs"),
        "fn review_target() {\n    let value = 1;\n}\n",
    )
    .unwrap();
    git(project, &["add", "worker_history_only.rs", "review.rs"]);
    git(
        project,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "add review fixtures",
        ],
    );

    let project_id = d.project_ids().await[0].0.clone();
    let data = d.xdg.join("args0/projects").join(&project_id);
    let worktree = data.join("worktrees/thread-main");
    git(
        project,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "thread-main",
            worktree.to_str().unwrap(),
        ],
    );
    fs::write(
        worktree.join("review.rs"),
        "fn review_target() {\n    let value = 2;\n}\n",
    )
    .unwrap();
    let store = Store::open(data.join("state.db")).unwrap();
    let blobs = BlobStore::open(data.join("blobs")).unwrap();
    let worker_meta = HashMap::from([(
        "tool_calls".to_owned(),
        json!([{"kind":"read", "input":{"path":"worker_history_only.rs"}, "status":"completed"}]),
    )]);
    store
        .insert_message(
            "main",
            MessageKind::Result,
            Some("Coder"),
            "WORKER_TRANSCRIPT_ONLY",
            &[],
            None,
            None,
            None,
            &worker_meta,
        )
        .unwrap();

    // A cited, stale patch must not suppress the live worktree prepack.
    let referenced_patch = b"diff --git a/review.rs b/review.rs\n--- a/review.rs\n+++ b/review.rs\n@@ -2 +2 @@\n-    let value = 1;\n+    let value = 0;\n";
    let patch_hash = blobs.put(referenced_patch).unwrap();
    let cited = store
        .insert_message(
            "main",
            MessageKind::Result,
            Some("Coder"),
            "CITED_REVIEW_PROSE",
            &[],
            None,
            Some(&patch_hash),
            None,
            &HashMap::from([("worktree".into(), json!("thread-main"))]),
        )
        .unwrap();

    // Compute the same tree a check would record, then leave the worktree's real index clean.
    git(&worktree, &["add", "review.rs"]);
    let tree = std::process::Command::new("git")
        .current_dir(&worktree)
        .arg("write-tree")
        .output()
        .unwrap();
    assert!(tree.status.success());
    let tree = String::from_utf8(tree.stdout).unwrap().trim().to_owned();
    git(&worktree, &["reset", "-q", "HEAD", "--", "review.rs"]);
    for (name, tree_sha) in [("fresh-check", tree), ("old-check", "old-tree".into())] {
        store
            .upsert_check_run(&CheckRun {
                id: name.into(),
                worktree: "thread-main".into(),
                name: name.into(),
                cmd: "true".into(),
                required: false,
                tree_sha: Some(tree_sha),
                status: CheckStatus::Passed,
                exit_code: Some(0),
                created_at: 1,
                started_at: Some(1),
                finished_at: Some(2),
                duration_ms: Some(1),
                output: String::new(),
                output_truncated: false,
                triggered_by: "test".into(),
                spec_fingerprint: None,
                error: None,
                source_run_id: None,
            })
            .unwrap();
    }

    let auth = d.bearer();
    let mut ws = ws_connect(
        d.addr,
        &format!("/api/p/{project_id}/ws"),
        &[("authorization", &auth)],
    )
    .await
    .unwrap();
    ws.snapshot().await;
    for role in ["ScratchReview", "SharedReview"] {
        ws.send_json(json!({"type":"dispatch","conversation_id":"main","content":format!("@{role} review #{}", cited.id)})).await;
        let deadline = Instant::now() + Duration::from_secs(30);
        let result = loop {
            let frame = ws
                .next(deadline.saturating_duration_since(Instant::now()))
                .await
                .expect("review result");
            if let Frame::Text(text) = frame {
                let event: serde_json::Value = serde_json::from_str(&text).unwrap();
                let message = &event["message"];
                if message["kind"] == "result" && message["role"] == role {
                    break message.clone();
                }
            }
        };
        let meta = &result["meta"];
        assert_eq!(meta["stop_reason"], "end_turn", "{result}");
        assert_eq!(meta["optimization"]["history_turns_before"], 0);
        let telemetry = &meta["entry_points"];
        assert_eq!(telemetry["mode"], "reviewer_diff");
        assert!(telemetry["chars"].as_u64().unwrap() > 0);
        assert_eq!(telemetry["predicted_files"], json!(["review.rs"]));
        assert_eq!(telemetry["hit_read_count"], 0);
        let prompt = blobs.get(meta["packet_blob"].as_str().unwrap()).unwrap();
        let prompt = String::from_utf8(prompt).unwrap();
        for marker in [
            "## Review Entry Points (active diff symbols)",
            "`fn review_target` (L1-3)",
            "Pre-Packed Review Context",
            "Complete worktree diff attached",
            "fresh-check: Passed",
            "CITED_REVIEW_PROSE",
            "+    let value = 2;",
            "+    let value = 0;",
        ] {
            assert!(prompt.contains(marker), "{role} missing {marker}: {prompt}");
        }
        assert!(!prompt.contains("worker_history_only"), "{role}: {prompt}");
        assert!(
            !prompt.contains("WORKER_TRANSCRIPT_ONLY"),
            "{role}: {prompt}"
        );
        if role == "ScratchReview" {
            assert!(!prompt.contains("old-check"), "{prompt}");
        } else {
            assert!(prompt.contains("old-check: stale"), "{prompt}");
        }
    }
}

#[tokio::test]
async fn optimizer_analyze_cli_loads_and_refreshes_project_snapshots() {
    let daemon = start(Opts {
        projects: vec![("alpha", "[optimizer.entry_points]\nanalyze_interval_mins = 0".into())],
        ..Default::default()
    })
    .await;
    let project = &daemon.projects[0];
    let analyze = |json: bool, refresh: bool| {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_args0"));
        command
            .env("XDG_DATA_HOME", &daemon.xdg)
            .args(["optimizer", "analyze", "--project"])
            .arg(project);
        if json {
            command.arg("--json");
        }
        if refresh {
            command.arg("--refresh");
        }
        async move {
            let output = command.output().await.unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8(output.stdout).unwrap()
        }
    };
    let initial: serde_json::Value = serde_json::from_str(&analyze(true, false).await).unwrap();
    assert!(initial["indexed_files"].as_array().unwrap().iter().any(|file| file["path"] == "README.md"));
    let initial_symbols: usize = initial["indexed_files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["symbols"].as_array().unwrap().len())
        .sum();
    let cached: serde_json::Value = serde_json::from_str(&analyze(true, false).await).unwrap();
    assert_eq!(cached, initial);

    std::fs::write(project.join("new.rs"), "fn new_entry_point() {}\n").unwrap();
    git(project, &["add", "new.rs"]);
    git(project, &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-qm", "Add source"]);
    let refreshed: serde_json::Value = serde_json::from_str(&analyze(true, true).await).unwrap();
    assert_ne!(refreshed["head_sha"], initial["head_sha"]);
    let human = analyze(false, false).await;
    assert!(human.contains(refreshed["head_sha"].as_str().unwrap()));
    assert!(refreshed["indexed_files"].as_array().unwrap().iter().any(|file| {
        file["path"] == "new.rs" && file["symbols"][0]["name"] == "fn new_entry_point"
    }));
    assert!(human.contains(&format!(", {} symbols,", initial_symbols + 1)), "{human}");
    assert!(human.contains("Hit@5"));
}
