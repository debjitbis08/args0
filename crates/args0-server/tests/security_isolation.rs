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
