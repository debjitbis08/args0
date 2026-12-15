//! SEC-2 (DNS rebinding / CSRF / cross-site WebSocket hijacking) proof obligations against the
//! real `args0 serve` binary.

mod common;

use axum::http::{Method, StatusCode};
use common::{http, start, ws_connect, Opts};

#[tokio::test]
async fn spoofed_or_missing_host_headers_are_rejected_before_any_handler() {
    let d = start(Opts {
        extra_args: vec![
            "--allow-host".into(),
            "*.ts.net".into(),
            "--allow-host".into(),
            "devbox.lan".into(),
            "--allow-origin".into(),
            "https://work.example.com".into(),
        ],
        ..Default::default()
    })
    .await;
    let auth = d.bearer();
    let project_id = d.project_ids().await[0].0.clone();

    for host in [
        "evil.com",
        "evil.com:80",
        "127.0.0.1.evil.com",
        "ts.net",
        "devbox.lan.evil.com",
        "attacker.example.com",
        "",
    ] {
        for path in ["/api/health", "/", "/api/conversations", "/api/auth/status"] {
            let r = d
                .get(path, &[("host", host), ("authorization", auth.as_str())])
                .await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "Host {host:?} {path}");
        }
        let r = http(
            d.addr,
            Method::POST,
            "/api/pair/exchange",
            &[("host", host)],
            Some(serde_json::json!({"code": "X"})),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "Host {host:?} pair");
        for path in ["/ws".to_string(), format!("/api/p/{project_id}/ws")] {
            assert_eq!(
                ws_connect(
                    d.addr,
                    &path,
                    &[("host", host), ("authorization", auth.as_str())]
                )
                .await
                .err(),
                Some(403),
                "Host {host:?} {path}"
            );
        }
    }

    // Allow-listed hosts (exact, wildcard, implied by --allow-origin, loopback aliases) pass.
    for host in [
        d.addr.to_string(),
        format!("localhost:{}", d.addr.port()),
        "laptop.tail1234.ts.net".to_string(),
        "LAPTOP.tail1234.TS.NET:443".to_string(),
        "devbox.lan:7420".to_string(),
        "work.example.com".to_string(),
    ] {
        let r = d.get("/api/health", &[("host", host.as_str())]).await;
        assert_eq!(r.status, StatusCode::OK, "Host {host}");
        let r = d
            .get(
                "/api/projects",
                &[("host", host.as_str()), ("authorization", auth.as_str())],
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "Host {host}");
    }
}

#[tokio::test]
async fn cross_origin_mutations_and_websockets_are_forbidden() {
    let d = start(Opts {
        extra_args: vec!["--allow-origin".into(), "https://work.example.com".into()],
        ..Default::default()
    })
    .await;
    let auth = d.bearer();
    let project_id = d.project_ids().await[0].0.clone();

    let evil: &[(&str, &str)] = &[("origin", "http://evil.com")];
    let mutations = [
        (Method::POST, "/api/conversations".to_string()),
        (Method::POST, format!("/api/p/{project_id}/conversations")),
        (Method::POST, "/api/projects".to_string()),
        (Method::POST, "/api/pair/start".to_string()),
        (Method::POST, "/api/pair/exchange".to_string()),
        (Method::POST, "/api/ws-ticket".to_string()),
        (Method::DELETE, "/api/devices/dev_x".to_string()),
        (Method::PUT, "/api/roles".to_string()),
        (Method::PATCH, "/api/conversations/main".to_string()),
    ];
    for (m, p) in &mutations {
        for headers in [
            evil.to_vec(),
            vec![("origin", "null")],
            vec![("origin", "http://127.0.0.1.evil.com")],
            vec![("sec-fetch-site", "cross-site")],
            // SEC-2.3: browser-originated (Fetch Metadata present) without `Origin`.
            vec![("sec-fetch-site", "same-origin")],
            vec![("sec-fetch-site", "none")],
            vec![("sec-fetch-mode", "cors")],
        ] {
            let mut h = headers.clone();
            h.push(("authorization", auth.as_str()));
            let r = http(d.addr, m.clone(), p, &h, Some(serde_json::json!({}))).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{m} {p} {headers:?}");
            assert!(r.header("access-control-allow-origin").is_none());
        }
    }
    for path in ["/ws".to_string(), format!("/api/p/{project_id}/ws")] {
        for sfs in ["same-origin", "none"] {
            assert_eq!(
                ws_connect(
                    d.addr,
                    &path,
                    &[("sec-fetch-site", sfs), ("authorization", auth.as_str())]
                )
                .await
                .err(),
                Some(403),
                "{path}: browser WS upgrade without Origin ({sfs})"
            );
        }
        for origin in ["http://evil.com", "null"] {
            assert_eq!(
                ws_connect(
                    d.addr,
                    &path,
                    &[("origin", origin), ("authorization", auth.as_str())]
                )
                .await
                .err(),
                Some(403),
                "{path} from {origin}"
            );
        }
    }

    // Browser navigations (GET without Origin) and non-browser clients (no Fetch Metadata,
    // e.g. the CLI / MCP) are unaffected.
    let r = d
        .get(
            "/api/health",
            &[("sec-fetch-site", "none"), ("sec-fetch-mode", "navigate")],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = http(
        d.addr,
        Method::POST,
        "/api/ws-ticket",
        &[("authorization", auth.as_str())],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "non-browser client: {}", r.body);

    // Same-origin and explicitly allow-listed origins work.
    let same = format!("http://{}", d.addr);
    let r = http(
        d.addr,
        Method::POST,
        "/api/conversations",
        &[("origin", same.as_str()), ("sec-fetch-site", "same-origin")],
        Some(serde_json::json!({"title": "same origin"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let r = http(
        d.addr,
        Method::POST,
        "/api/ws-ticket",
        &[
            ("origin", "https://work.example.com"),
            ("sec-fetch-site", "cross-site"),
            ("authorization", auth.as_str()),
        ],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        r.header("access-control-allow-origin"),
        Some("https://work.example.com")
    );
    let mut ws = ws_connect(
        d.addr,
        &format!("/api/p/{project_id}/ws"),
        &[("origin", same.as_str())],
    )
    .await
    .expect("same-origin WS");
    assert_eq!(ws.snapshot().await["type"], "snapshot");
}
