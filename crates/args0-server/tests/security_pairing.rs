//! SEC-4 (atomic single-use pairing, brute-force limits, live revocation) and SEC-3
//! (single-use WS tickets) proof obligations against the real `args0 serve` binary.

mod common;

use axum::http::{Method, StatusCode};
use common::{http, start, ws_connect, Frame, Opts};
use serde_json::json;
use std::time::{Duration, Instant};

async fn start_code(d: &common::Daemon, ttl: Option<u64>) -> String {
    let body = match ttl {
        Some(t) => json!({ "ttl_secs": t }),
        None => json!({}),
    };
    let r = d.admin(Method::POST, "/api/pair/start", Some(body)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    r.json()["code"].as_str().unwrap().to_string()
}

async fn exchange(d: &common::Daemon, code: &str) -> common::HttpResp {
    exchange_at(d.addr, code).await
}

async fn exchange_at(addr: std::net::SocketAddr, code: &str) -> common::HttpResp {
    http(
        addr,
        Method::POST,
        "/api/pair/exchange",
        &[],
        Some(json!({ "code": code, "device_name": "dev" })),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_exchanges_of_one_code_succeed_exactly_once() {
    let d = start(Opts::default()).await;
    let code = start_code(&d, None).await;
    assert!(
        code.len() >= 26,
        "pairing code should carry >=128 bits: {code}"
    );
    let handles: Vec<_> = (0..20)
        .map(|_| {
            let (addr, code) = (d.addr, code.clone());
            tokio::spawn(async move { exchange_at(addr, &code).await })
        })
        .collect();
    let mut results = Vec::new();
    for h in handles {
        results.push(h.await.unwrap());
    }
    let ok: Vec<_> = results
        .iter()
        .filter(|r| r.status == StatusCode::OK)
        .collect();
    assert_eq!(ok.len(), 1, "exactly one exchange must win");
    for r in results.iter().filter(|r| r.status != StatusCode::OK) {
        assert!(
            r.status == StatusCode::UNAUTHORIZED || r.status == StatusCode::TOO_MANY_REQUESTS,
            "{}",
            r.status
        );
        assert!(!r.body.contains("token"));
    }
    let token = ok[0].json()["token"].as_str().unwrap().to_string();
    assert_eq!(token.len(), 64);
    let r = d.admin(Method::GET, "/api/devices", None).await;
    assert_eq!(r.json().as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn expired_and_unknown_codes_are_rejected() {
    let d = start(Opts::default()).await;
    let code = start_code(&d, Some(1)).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(exchange(&d, &code).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        exchange(&d, "AAAA-BBBB-CCCC").await.status,
        StatusCode::UNAUTHORIZED
    );
    // A burned/expired code is gone for good.
    assert_eq!(exchange(&d, &code).await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn brute_force_is_rate_limited_per_client() {
    let d = start(Opts::default()).await;
    let code = start_code(&d, None).await;
    for i in 0..5 {
        let r = exchange(&d, &format!("WRONG-{i}")).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "attempt {i}");
    }
    // Further attempts are refused, even with the valid code, until the window passes.
    assert_eq!(
        exchange(&d, "WRONG-X").await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        exchange(&d, &code).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    // Spoofed forwarding headers don't buy a fresh bucket.
    let r = http(
        d.addr,
        Method::POST,
        "/api/pair/exchange",
        &[("x-forwarded-for", "198.51.100.7")],
        Some(json!({ "code": code })),
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn ws_tickets_are_single_use_and_revocation_closes_live_sockets() {
    let d = start(Opts {
        extra_args: vec!["--require-auth".into()],
        ..Default::default()
    })
    .await;
    let project_id = d.project_ids().await[0].0.clone();
    let (device_id, token) = d.pair_device("phone").await;
    let device_auth = format!("Bearer {token}");

    let ticket = |auth: String| {
        let addr = d.addr;
        async move {
            let r = http(
                addr,
                Method::POST,
                "/api/ws-ticket",
                &[("authorization", auth.as_str())],
                None,
            )
            .await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.body);
            let v = r.json();
            assert_eq!(v["expires_in"], 30);
            v["ticket"].as_str().unwrap().to_string()
        }
    };

    // Ticket-authenticated sockets (project-scoped and legacy) for the device.
    let t1 = ticket(device_auth.clone()).await;
    assert_eq!(t1.len(), 32);
    let mut ws1 = ws_connect(d.addr, &format!("/api/p/{project_id}/ws?ticket={t1}"), &[])
        .await
        .expect("ticket WS");
    let snap = ws1.snapshot().await;
    assert_eq!(snap["type"], "snapshot");
    // Authenticated sockets receive protected snapshot fields.
    assert!(snap.get("checks_config").is_some());
    // Tickets are single use.
    assert_eq!(
        ws_connect(d.addr, &format!("/api/p/{project_id}/ws?ticket={t1}"), &[])
            .await
            .err(),
        Some(401)
    );
    assert_eq!(
        ws_connect(d.addr, "/ws?ticket=deadbeef", &[]).await.err(),
        Some(401)
    );
    let t2 = ticket(device_auth.clone()).await;
    let mut ws2 = ws_connect(d.addr, &format!("/ws?ticket={t2}"), &[])
        .await
        .expect("legacy WS");
    ws2.snapshot().await;
    // Header-authenticated device socket.
    let mut ws3 = ws_connect(d.addr, "/ws", &[("authorization", device_auth.as_str())])
        .await
        .expect("header WS");
    ws3.snapshot().await;
    // An admin socket must survive the device revocation.
    let admin_ticket = ticket(d.bearer()).await;
    let mut admin_ws = ws_connect(d.addr, &format!("/ws?ticket={admin_ticket}"), &[])
        .await
        .expect("admin WS");
    admin_ws.snapshot().await;
    // A ticket minted before revocation must not work afterwards.
    let unused = ticket(device_auth.clone()).await;

    let revoked_at = Instant::now();
    let r = d
        .admin(Method::DELETE, &format!("/api/devices/{device_id}"), None)
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);

    for ws in [&mut ws1, &mut ws2, &mut ws3] {
        loop {
            match ws.next(Duration::from_secs(3)).await {
                Some(Frame::Close(code, reason)) => {
                    assert_eq!(code, Some(1008));
                    assert_eq!(reason, "device revoked");
                    break;
                }
                Some(_) => continue,
                None => panic!("device socket not closed after revocation"),
            }
        }
    }
    assert!(revoked_at.elapsed() < Duration::from_secs(3));
    assert!(
        !matches!(
            admin_ws.next(Duration::from_millis(300)).await,
            Some(Frame::Close(..))
        ),
        "admin socket must stay open"
    );

    assert_eq!(
        ws_connect(d.addr, &format!("/ws?ticket={unused}"), &[])
            .await
            .err(),
        Some(401)
    );
    let r = http(
        d.addr,
        Method::POST,
        "/api/ws-ticket",
        &[("authorization", device_auth.as_str())],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = d
        .admin(Method::DELETE, &format!("/api/devices/{device_id}"), None)
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[cfg(unix)]
#[tokio::test]
async fn graceful_shutdown_is_not_device_revocation_and_pairing_survives() {
    let mut d = start(Opts {
        extra_args: vec!["--require-auth".into()],
        ..Default::default()
    })
    .await;
    let (_device_id, token) = d.pair_device("phone").await;
    let device_auth = format!("Bearer {token}");
    let mut ws = ws_connect(d.addr, "/ws", &[("authorization", device_auth.as_str())])
        .await
        .expect("device WS");
    ws.snapshot().await;

    let daemon_pid = d.child.id().unwrap();
    assert!(std::process::Command::new("kill")
        .args(["-TERM", &daemon_pid.to_string()])
        .status()
        .unwrap()
        .success());
    let status = tokio::time::timeout(Duration::from_secs(15), d.child.wait())
        .await
        .expect("daemon did not exit after SIGTERM")
        .unwrap();
    assert!(status.success(), "daemon exit status {status}");

    let mut close = None;
    while let Some(frame) = ws.next(Duration::from_secs(1)).await {
        if let Frame::Close(code, reason) = frame {
            close = Some((code, reason));
            break;
        }
    }
    if let Some((code, reason)) = close {
        assert_ne!(
            code,
            Some(1008),
            "ordinary shutdown must not be reported as a policy violation: {reason}"
        );
    }

    let devices_path = d.xdg.join("args0/devices.toml");
    let reloaded = args0_server::auth::AuthManager::new("admin", Some(devices_path)).unwrap();
    assert!(
        reloaded.authenticate(Some(&token)).is_some(),
        "redeployment must preserve the paired device credential"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn unreadable_device_store_rejects_tokens_and_closes_live_sockets() {
    use std::os::unix::fs::PermissionsExt;

    struct ModeRestore(std::path::PathBuf, u32);
    impl Drop for ModeRestore {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
        }
    }

    let d = start(Opts {
        extra_args: vec!["--require-auth".into()],
        ..Default::default()
    })
    .await;
    let (_device_id, token) = d.pair_device("phone").await;
    let device_auth = format!("Bearer {token}");
    let mut ws = ws_connect(d.addr, "/ws", &[("authorization", device_auth.as_str())])
        .await
        .expect("device WS");
    assert_eq!(ws.snapshot().await["type"], "snapshot");

    let devices_path = d.xdg.join("args0/devices.toml");
    let _restore = ModeRestore(devices_path.clone(), 0o600);
    std::fs::set_permissions(&devices_path, std::fs::Permissions::from_mode(0o000)).unwrap();

    // Daemon watcher notices the permission change and closes the live device socket.
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero(),
            "device socket was not closed after devices.toml became unreadable"
        );
        match ws.next(left).await {
            Some(Frame::Close(code, reason)) => {
                assert_eq!(code, Some(1008));
                assert_eq!(reason, "device revoked");
                break;
            }
            Some(_) => continue,
            None => panic!("device socket closed without close frame or timed out"),
        }
    }

    // Device token fails closed, while admin token still works.
    let r = d
        .get(
            "/api/conversations",
            &[("authorization", device_auth.as_str())],
        )
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = d.admin(Method::GET, "/api/projects", None).await;
    assert_eq!(r.status, StatusCode::OK);

    // Restoring 0600 restores device authentication.
    std::fs::set_permissions(&devices_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let r = d
        .get(
            "/api/conversations",
            &[("authorization", device_auth.as_str())],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
}
