//! SEC-1 (default-deny remote auth gate) + SEC-3 (token hygiene) proof obligations against
//! the real `args0 serve` binary.

mod common;

use axum::http::{Method, StatusCode};
use common::{http, start, ws_connect, Opts};
use sha2::{Digest, Sha256};

const UNKNOWN_PROJECT: &str = "nope-0123456789ab";

/// Daemon routes that are intentionally reachable without credentials (SEC-1). Adding a route
/// here is a deliberate security decision and must match `SECURITY.md`.
const PUBLIC_ROUTES: &[(&str, &str)] = &[
    ("GET", "/api/health"),
    ("GET", "/api/auth/status"),
    ("POST", "/api/pair/exchange"),
];

fn assert_public_auth_status(r: &common::HttpResp, root: &std::path::Path, project_id: &str) {
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let v = r.json();
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(
        keys,
        ["auth_required", "authenticated", "multi_project", "principal"]
    );
    assert_eq!(v["auth_required"], true);
    assert_eq!(v["authenticated"], false);
    assert!(v["principal"].is_null());
    assert_eq!(v["multi_project"], true);
    assert!(
        !r.body.contains(project_id)
            && !r.body.contains("alpha")
            && !r.body.contains(root.to_str().unwrap()),
        "public /api/auth/status leaked project/host metadata: {}",
        r.body
    );
}

/// Every `(METHOD, path)` registered with `.route(...)` in the workbench routers, recovered
/// from source because axum routers can't be introspected at runtime. New routes are covered
/// automatically.
fn registered_routes(file: &str) -> Vec<(Method, String)> {
    let src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join(file),
    )
    .unwrap();
    let mut out = Vec::new();
    let mut rest = src.as_str();
    while let Some(i) = rest.find(".route(") {
        rest = &rest[i + ".route(".len()..];
        // The call's arguments run to the matching close paren.
        let mut depth = 1usize;
        let end = rest
            .char_indices()
            .find(|&(_, c)| {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                depth == 0
            })
            .map(|(j, _)| j)
            .expect("unbalanced .route(");
        let args = &rest[..end];
        let q1 = args.find('"').expect("route path literal");
        let q2 = q1 + 1 + args[q1 + 1..].find('"').unwrap();
        let path = &args[q1 + 1..q2];
        let handlers = &args[q2 + 1..];
        let mut found = false;
        for (name, method) in [
            ("get", Method::GET),
            ("post", Method::POST),
            ("put", Method::PUT),
            ("patch", Method::PATCH),
            ("delete", Method::DELETE),
            ("any", Method::GET),
        ] {
            let call = format!("{name}(");
            let hit = handlers.match_indices(&call).any(|(k, _)| {
                k == 0
                    || !handlers.as_bytes()[k - 1].is_ascii_alphanumeric()
                        && handlers.as_bytes()[k - 1] != b'_'
            });
            if hit {
                out.push((method, path.to_string()));
                found = true;
            }
        }
        assert!(found, "{file}: no recognised method for route {path}");
    }
    out
}

/// Fills `{param}` / `{*rest}` segments with placeholder values.
fn concrete(path: &str) -> String {
    path.split('/')
        .map(|seg| {
            if seg.starts_with('{') && seg.ends_with('}') {
                "x0"
            } else {
                seg
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Every protected route: all daemon routes except [`PUBLIC_ROUTES`], plus every project route
/// under its legacy `/api/...` path and its scoped `/api/p/{id}/...` path (also for an unknown
/// project id, which must not reveal existence before auth).
fn protected_routes(project_id: &str) -> Vec<(Method, String)> {
    let daemon = registered_routes("daemon.rs");
    let project = registered_routes("api.rs");
    // Guard against the parser silently matching nothing.
    assert!(
        daemon.len() >= 9,
        "parsed only {} daemon routes",
        daemon.len()
    );
    assert!(
        project.len() >= 90,
        "parsed only {} project routes",
        project.len()
    );
    let is_public = |m: &Method, p: &str| {
        PUBLIC_ROUTES
            .iter()
            .any(|(pm, pp)| m.as_str() == *pm && p == *pp)
    };
    let mut routes = Vec::new();
    for (m, p) in &daemon {
        if !is_public(m, p) && !p.starts_with("/api/p/") {
            routes.push((m.clone(), concrete(p)));
        }
    }
    for (m, p) in &project {
        if p == "/ws" {
            continue; // Covered by real upgrade attempts below.
        }
        if !is_public(m, p) {
            routes.push((m.clone(), concrete(p)));
        }
        let scoped = p
            .strip_prefix("/api")
            .expect("project routes live under /api");
        routes.push((m.clone(), concrete(&format!("/api/p/{project_id}{scoped}"))));
        routes.push((
            m.clone(),
            concrete(&format!("/api/p/{UNKNOWN_PROJECT}{scoped}")),
        ));
    }
    routes.sort_by(|a, b| (a.0.as_str(), &a.1).cmp(&(b.0.as_str(), &b.1)));
    routes.dedup();
    routes
}

async fn assert_all_unauthorized(d: &common::Daemon, extra: &[(&str, &str)], project_id: &str) {
    for (method, path) in protected_routes(project_id) {
        let body = (method != Method::GET).then(|| serde_json::json!({}));
        let r = http(d.addr, method.clone(), &path, extra, body).await;
        assert_eq!(
            r.status,
            StatusCode::UNAUTHORIZED,
            "{method} {path}: {}",
            r.body
        );
    }
    for path in ["/ws".to_string(), format!("/api/p/{project_id}/ws")] {
        assert_eq!(
            ws_connect(d.addr, &path, extra).await.err(),
            Some(401),
            "{path}"
        );
    }
}

#[tokio::test]
async fn non_loopback_bind_denies_unauthenticated_requests_everywhere() {
    let d = start(Opts {
        bind_ip: "0.0.0.0",
        ..Default::default()
    })
    .await;
    let project_id = d.project_ids().await[0].0.clone();
    assert_all_unauthorized(&d, &[], &project_id).await;

    // Minimal unauthenticated health: no paths, names or ACP probes.
    let r = d.get("/api/health", &[]).await;
    assert_eq!(r.status, StatusCode::OK);
    let v = r.json();
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "auth_required",
            "multi_project",
            "ok",
            "version",
            "web_embedded"
        ]
    );
    assert_eq!(v["auth_required"], true);
    assert!(!r.body.contains("alpha") && !r.body.contains(d.root.to_str().unwrap()));

    let r = d.get("/api/auth/status", &[]).await;
    assert_public_auth_status(&r, &d.root, &project_id);

    // Invalid bearer tokens must not elevate or leak protected /api/auth/status fields.
    let r = d
        .get("/api/auth/status", &[("authorization", "Bearer wrong-token")])
        .await;
    assert_public_auth_status(&r, &d.root, &project_id);

    // Static PWA routes are never auth-gated.
    assert_ne!(d.get("/", &[]).await.status, StatusCode::UNAUTHORIZED);

    // The admin token unlocks everything; full health and auth status are shown then.
    let auth = d.bearer();
    let r = d
        .get("/api/auth/status", &[("authorization", auth.as_str())])
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let v = r.json();
    assert_eq!(v["auth_required"], true);
    assert_eq!(v["authenticated"], true);
    assert_eq!(v["principal"], serde_json::json!({ "kind": "admin_token" }));
    assert_eq!(v["default_project_id"], project_id);

    let r = d
        .get("/api/health", &[("authorization", auth.as_str())])
        .await;
    assert_eq!(r.json()["project"], "alpha");
    for path in [
        "/api/conversations".to_string(),
        format!("/api/p/{project_id}/conversations"),
    ] {
        let r = d.get(&path, &[("authorization", auth.as_str())]).await;
        assert_eq!(r.status, StatusCode::OK, "{path}: {}", r.body);
    }
    let r = d
        .get("/api/projects", &[("x-args0-token", d.token.as_str())])
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = d
        .get(
            &format!("/api/p/{UNKNOWN_PROJECT}/conversations"),
            &[("authorization", auth.as_str())],
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // Invalid tokens are refused.
    for bad in ["Bearer wrong-token", "Bearer ", "Basic Zm9vOmJhcg=="] {
        let r = d.get("/api/conversations", &[("authorization", bad)]).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{bad}");
    }

    // Paired device tokens work until revoked.
    let (device_id, device_token) = d.pair_device("phone").await;
    let device_auth = format!("Bearer {device_token}");
    let r = d
        .get(
            "/api/auth/status",
            &[("authorization", device_auth.as_str())],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let v = r.json();
    assert_eq!(v["auth_required"], true);
    assert_eq!(v["authenticated"], true);
    assert_eq!(
        v["principal"],
        serde_json::json!({ "kind": "device", "id": device_id, "name": "phone" })
    );
    assert_eq!(v["default_project_id"], project_id);

    let r = d
        .get(
            "/api/conversations",
            &[("authorization", device_auth.as_str())],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    // Device principals also pass project-level gated routes (checks/services).
    let r = d
        .get("/api/checks", &[("authorization", device_auth.as_str())])
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let r = d
        .admin(Method::DELETE, &format!("/api/devices/{device_id}"), None)
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_all_unauthorized(&d, &[("authorization", device_auth.as_str())], &project_id).await;
    let r = d
        .get(
            "/api/auth/status",
            &[("authorization", device_auth.as_str())],
        )
        .await;
    assert_public_auth_status(&r, &d.root, &project_id);
}

#[tokio::test]
async fn loopback_bind_requires_auth_for_proxied_and_remote_host_requests() {
    let d = start(Opts {
        extra_args: vec!["--allow-host".into(), "*.ts.net".into()],
        ..Default::default()
    })
    .await;
    let project_id = d.project_ids().await[0].0.clone();

    // Pure loopback stays backward compatible for the workbench API...
    let r = d.get("/api/conversations", &[]).await;
    assert_eq!(r.status, StatusCode::OK);
    let local_status = d.get("/api/auth/status", &[]).await;
    assert_eq!(local_status.status, StatusCode::OK);
    let local_status = local_status.json();
    assert_eq!(local_status["auth_required"], false);
    assert_eq!(local_status["authenticated"], false);
    assert_eq!(local_status["default_project_id"], project_id);
    // ...but device management, pairing and checks are always gated.
    for (m, p) in [
        (Method::GET, "/api/devices"),
        (Method::POST, "/api/pair/start"),
        (Method::POST, "/api/ws-ticket"),
        (Method::GET, "/api/checks"),
    ] {
        let r = http(d.addr, m.clone(), p, &[], Some(serde_json::json!({}))).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{m} {p}");
    }

    // A reverse proxy / tunnel on loopback, or a remote Host, flips to default deny.
    for headers in [
        vec![("x-forwarded-for", "203.0.113.9")],
        vec![("forwarded", "for=203.0.113.9")],
        vec![("x-forwarded-host", "box.example.com")],
        vec![("host", "box.tail1234.ts.net")],
    ] {
        assert_all_unauthorized(&d, &headers, &project_id).await;
        let r = d.get("/api/health", &headers).await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(r.json()["auth_required"], true);
        let r = d.get("/api/auth/status", &headers).await;
        assert_public_auth_status(&r, &d.root, &project_id);
    }
}

#[tokio::test]
async fn require_auth_flag_gates_loopback_too() {
    let d = start(Opts {
        extra_args: vec!["--require-auth".into()],
        ..Default::default()
    })
    .await;
    let project_id = d.project_ids().await[0].0.clone();
    assert_all_unauthorized(&d, &[], &project_id).await;
    let r = d.get("/api/auth/status", &[]).await;
    assert_public_auth_status(&r, &d.root, &project_id);
}

#[cfg(unix)]
#[tokio::test]
async fn daemon_files_are_private_and_never_hold_plaintext_device_tokens() {
    use std::os::unix::fs::PermissionsExt;
    let d = start(Opts {
        token_via_env: false,
        ..Default::default()
    })
    .await;
    let base = d.xdg.join("args0");
    let token_file = base.join("api.token");
    assert_eq!(d.token.len(), 64, "admin token should be 256-bit hex");
    let mode = std::fs::metadata(&token_file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let (_, t1) = d.pair_device("laptop").await;
    let (_, t2) = d.pair_device("tablet").await;
    assert_ne!(t1, t2);
    let devices = base.join("devices.toml");
    let mode = std::fs::metadata(&devices).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let raw = std::fs::read_to_string(&devices).unwrap();
    for t in [&t1, &t2] {
        assert!(
            !raw.contains(t.as_str()),
            "plaintext device token persisted"
        );
        assert!(raw.contains(&hex::encode(Sha256::digest(t.as_bytes()))));
    }
    assert!(!raw.contains(&d.token));

    // Device listing never exposes hashes.
    let r = d.admin(Method::GET, "/api/devices", None).await;
    assert_eq!(r.json().as_array().unwrap().len(), 2);
    assert!(!r.body.contains("token"));

    // daemon.addr points at the running daemon.
    let addr = std::fs::read_to_string(base.join("daemon.addr")).unwrap();
    assert_eq!(addr.trim(), format!("http://{}", d.addr));
}
