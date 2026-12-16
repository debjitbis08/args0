//! SEC-7 (preview origin isolation) + SEC-5 proof obligations.
//!
//! Two layers:
//! 1. The preview proxy router (`args0_server::preview`) against an in-test echo upstream:
//!    credential stripping, isolation headers, `project_id` scoping, WebSocket upgrades.
//! 2. The real `args0 serve` binary: distinct preview origin, no `/preview/...` on the
//!    workbench origin, CORS rejection of the preview origin (even if allow-listed by
//!    mistake), workbench CSP without `unsafe-eval`, auth-gated services API, and a supervised
//!    `[[services]]` instance proxied end to end and reaped on stop / daemon shutdown.

use args0_server::preview::{preview_router, PreviewTargetResolver};
use axum::body::Body;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PROJECT_ID: &str = "demo-0123456789ab";
const HELPER_ENV: &str = "ARGS0_SECURITY_PREVIEW_UPSTREAM";

// ---------------------------------------------------------------------------
// Echo upstream (also run as a supervised `[[services]]` process via the helper test)
// ---------------------------------------------------------------------------

async fn echo(req: Request) -> Response {
    let headers: serde_json::Map<String, Value> = req
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str().to_string(), json!(v.to_str().unwrap_or(""))))
        .collect();
    let mut resp = Json(json!({
        "method": req.method().as_str(),
        "uri": req.uri().to_string(),
        "headers": headers,
    }))
    .into_response();
    // A hostile/naive app trying to plant cookies and weaken isolation headers.
    resp.headers_mut()
        .insert("set-cookie", "planted=1; Path=/".parse().unwrap());
    resp.headers_mut()
        .insert("referrer-policy", "unsafe-url".parse().unwrap());
    resp
}

/// Headers that must never reach a previewed app (credentials + spoofable forwarding).
const FORBIDDEN_UPSTREAM: &[&str] = &[
    "cookie",
    "authorization",
    "proxy-authorization",
    "x-args0-token",
    "x-forwarded-for",
    "x-real-ip",
];

async fn ws_echo(headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    // Refuse the upgrade if any credential leaked through the proxy's handshake.
    if let Some(leaked) = FORBIDDEN_UPSTREAM.iter().find(|h| headers.contains_key(**h)) {
        return (StatusCode::FORBIDDEN, format!("leaked {leaked}")).into_response();
    }
    if headers.get("x-forwarded-host").and_then(|v| v.to_str().ok()) == Some("evil.example") {
        return (StatusCode::FORBIDDEN, "spoofed x-forwarded-host").into_response();
    }
    ws.on_upgrade(|mut socket| async move {
        while let Some(Ok(msg)) = socket.recv().await {
            if let Message::Text(t) = msg {
                if socket.send(Message::Text(t)).await.is_err() {
                    break;
                }
            }
        }
    })
}

fn echo_router() -> Router {
    Router::new()
        .route("/ws", get(ws_echo))
        .route(
            "/env/{name}",
            get(|axum::extract::Path(name): axum::extract::Path<String>| async move {
                std::env::var(&name).unwrap_or_else(|_| "unset".into())
            }),
        )
        .route(
            "/redirect",
            get(|| async { (StatusCode::FOUND, [("location", "/login")]) }),
        )
        .fallback(echo)
}

async fn spawn_echo_upstream() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, echo_router()).await.unwrap();
    });
    addr
}

/// Not a real test: when spawned by the daemon as a `[[services]]` command (with
/// `ARGS0_SECURITY_PREVIEW_UPSTREAM=1` and `PORT`), serves the echo upstream forever.
#[test]
#[ignore = "helper process for the end-to-end service test"]
fn preview_upstream_helper() {
    if std::env::var(HELPER_ENV).as_deref() != Ok("1") {
        return;
    }
    let port: u16 = std::env::var("PORT").unwrap().parse().unwrap();
    tokio::runtime::Runtime::new().unwrap().block_on(async move {
        let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        println!("echo upstream listening on {port}");
        axum::serve(listener, echo_router()).await.unwrap();
    });
}

// ---------------------------------------------------------------------------
// Minimal HTTP client
// ---------------------------------------------------------------------------

struct HttpResp {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl HttpResp {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|e| panic!("non-JSON body ({e}): {}", self.body))
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

async fn http(
    addr: SocketAddr,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> HttpResp {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(conn);
    let mut builder = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("host", addr.to_string());
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let req = match body {
        Some(b) => builder
            .header("content-type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let resp = sender.send_request(req).await.unwrap();
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(Body::new(body), 4 << 20).await.unwrap();
    HttpResp {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

async fn get_(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> HttpResp {
    http(addr, Method::GET, path, headers, None).await
}

fn assert_preview_isolation_headers(r: &HttpResp) {
    assert_eq!(r.header("cross-origin-opener-policy"), Some("same-origin"));
    assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(r.header("referrer-policy"), Some("no-referrer"));
}

fn assert_credentials_stripped(echoed: &Value) {
    let h = &echoed["headers"];
    for name in ["cookie", "authorization", "x-args0-token", "proxy-authorization"] {
        assert!(h.get(name).is_none(), "`{name}` leaked upstream: {h}");
    }
    assert_eq!(h["x-forwarded-for"], Value::Null, "spoofed X-Forwarded-For forwarded");
}

// ---------------------------------------------------------------------------
// Layer 1: preview proxy router
// ---------------------------------------------------------------------------

struct StaticResolver(SocketAddr);

impl PreviewTargetResolver for StaticResolver {
    fn resolve(&self, project_id: &str, slug: &str, service: &str) -> Option<SocketAddr> {
        (project_id == PROJECT_ID && slug == "thread-a" && service == "web").then_some(self.0)
    }
}

async fn spawn_preview(resolver: Arc<dyn PreviewTargetResolver>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, preview_router(resolver, Some("http://127.0.0.1:7422".into())))
            .await
            .unwrap();
    });
    addr
}

const CREDENTIAL_HEADERS: &[(&str, &str)] = &[
    ("cookie", "args0_session=secret"),
    ("authorization", "Bearer workbench-secret-token"),
    ("x-args0-token", "workbench-secret-token"),
    ("proxy-authorization", "Basic Zm9vOmJhcg=="),
    ("x-forwarded-for", "6.6.6.6"),
];

#[tokio::test]
async fn preview_proxy_strips_credentials_and_sets_isolation_headers() {
    let upstream = spawn_echo_upstream().await;
    let preview = spawn_preview(Arc::new(StaticResolver(upstream))).await;
    let base = format!("/preview/{PROJECT_ID}/thread-a/web");

    let r = get_(preview, &format!("{base}/some/page?q=1&token=x"), CREDENTIAL_HEADERS).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_preview_isolation_headers(&r);
    assert!(r.header("set-cookie").is_none(), "upstream Set-Cookie must be dropped");
    let echoed = r.json();
    assert_eq!(echoed["uri"], "/some/page?q=1&token=x");
    assert_credentials_stripped(&echoed);
    assert_eq!(echoed["headers"]["host"], upstream.to_string());
    assert_eq!(echoed["headers"]["x-forwarded-prefix"], base);

    // Mount root (with and without trailing slash) and POST bodies.
    let r = get_(preview, &base, &[]).await;
    assert_eq!(r.status, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(r.header("location"), Some(format!("{base}/").as_str()));
    assert_preview_isolation_headers(&r);
    let r = http(preview, Method::POST, &format!("{base}/"), CREDENTIAL_HEADERS, Some(json!({"a": 1}))).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json()["method"], "POST");
    assert_credentials_stripped(&r.json());

    // Upstream redirects stay under the mount prefix.
    let r = get_(preview, &format!("{base}/redirect"), &[]).await;
    assert_eq!(r.status, StatusCode::FOUND);
    assert_eq!(r.header("location"), Some(format!("{base}/login").as_str()));
}

#[tokio::test]
async fn preview_proxy_404s_on_mismatched_project_and_unknown_targets() {
    let upstream = spawn_echo_upstream().await;
    let preview = spawn_preview(Arc::new(StaticResolver(upstream))).await;
    for path in [
        "/preview/other-0123456789ab/thread-a/web/".to_string(),
        "/preview/other-0123456789ab/thread-a/web".to_string(),
        format!("/preview/{PROJECT_ID}/thread-b/web/"),
        format!("/preview/{PROJECT_ID}/thread-a/api/"),
        "/preview/..%2F..%2Fetc/thread-a/web/".to_string(),
        "/api/health".to_string(),
        "/ws".to_string(),
        "/".to_string(),
    ] {
        let r = get_(preview, &path, &[]).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}");
        assert_preview_isolation_headers(&r);
    }
}

struct NonLoopbackResolver;

impl PreviewTargetResolver for NonLoopbackResolver {
    fn resolve(&self, _: &str, _: &str, _: &str) -> Option<SocketAddr> {
        Some("10.1.2.3:80".parse().unwrap())
    }
}

#[tokio::test]
async fn preview_proxy_refuses_non_loopback_upstreams() {
    let preview = spawn_preview(Arc::new(NonLoopbackResolver)).await;
    let r = get_(preview, &format!("/preview/{PROJECT_ID}/thread-a/web/"), &[]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn preview_proxy_upgrades_websockets_without_forwarding_credentials() {
    let upstream = spawn_echo_upstream().await;
    let preview = spawn_preview(Arc::new(StaticResolver(upstream))).await;
    let mut s = TcpStream::connect(preview).await.unwrap();
    let req = format!(
        "GET /preview/{PROJECT_ID}/thread-a/web/ws HTTP/1.1\r\nHost: {preview}\r\n\
         Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nCookie: a=b\r\n\
         Authorization: Bearer secret\r\nX-Args0-Token: secret\r\n\
         Proxy-Authorization: Basic eDp5\r\nX-Forwarded-For: 6.6.6.6\r\n\
         X-Real-IP: 6.6.6.6\r\nX-Forwarded-Host: evil.example\r\n\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_eq!(s.read(&mut byte).await.unwrap(), 1, "connection closed early");
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    // The upstream refuses the upgrade (403) if any credential reached its handshake.
    assert!(head.starts_with("http/1.1 101"), "credentials leaked upstream: {head}");
    assert!(head.contains("cross-origin-opener-policy: same-origin"));

    // One masked client text frame "ping" -> unmasked echo frame.
    let mask = [1u8, 2, 3, 4];
    let mut frame = vec![0x81, 0x80 | 4];
    frame.extend_from_slice(&mask);
    frame.extend(b"ping".iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    s.write_all(&frame).await.unwrap();
    let mut reply = [0u8; 6];
    tokio::time::timeout(Duration::from_secs(5), s.read_exact(&mut reply))
        .await
        .expect("websocket echo timed out")
        .unwrap();
    assert_eq!(&reply, &[0x81, 4, b'p', b'i', b'n', b'g']);
}

// ---------------------------------------------------------------------------
// Layer 2: the real `args0 serve` binary
// ---------------------------------------------------------------------------

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git must be installed");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn pid_alive(pid: u64) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

struct Daemon {
    child: tokio::process::Child,
    workbench: SocketAddr,
    preview: SocketAddr,
    root: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const TOKEN: &str = "security-preview-test-token-0123456789";
/// Nondefault `--auth-token-env` name; services must never inherit it (SEC-3).
const TOKEN_ENV: &str = "ARGS0_SEC7_CUSTOM_TOKEN_VAR";

/// Starts `args0 serve`; `extra_args(preview_addr)` adds flags that depend on the chosen ports.
async fn start_daemon(
    services_toml: &str,
    extra_args: impl FnOnce(SocketAddr) -> Vec<String>,
) -> Daemon {
    let root = std::env::temp_dir().join(format!("args0-sec7-{}", uuid::Uuid::new_v4().simple()));
    let project = root.join("proj");
    let xdg = root.join("xdg");
    std::fs::create_dir_all(project.join(".args0")).unwrap();
    std::fs::create_dir_all(&xdg).unwrap();
    std::fs::write(
        project.join(".args0/config.toml"),
        format!("project_name = \"proj\"\n{services_toml}"),
    )
    .unwrap();
    std::fs::write(project.join("README.md"), "fixture\n").unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    git(&project, &["-c", "user.email=t@example.com", "-c", "user.name=t", "add", "-A"]);
    git(
        &project,
        &["-c", "user.email=t@example.com", "-c", "user.name=t", "commit", "-qm", "init"],
    );

    let workbench: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let preview: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let preview_origin = format!("http://{preview}");
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_args0"))
        .arg("serve")
        .arg("--project")
        .arg(&project)
        .arg("--bind")
        .arg(workbench.to_string())
        .arg("--preview-bind")
        .arg(preview.to_string())
        .arg("--auth-token-env")
        .arg(TOKEN_ENV)
        .env(TOKEN_ENV, TOKEN)
        // Misconfiguration on purpose: the preview origin must still never be trusted.
        .arg("--allow-origin")
        .arg(&preview_origin)
        .args(extra_args(preview))
        .env("XDG_DATA_HOME", &xdg)
        .env_remove("ARGS0_API_TOKEN")
        .env_remove("ARGS0_ALLOWED_ORIGINS")
        .env("RUST_LOG", "args0=warn")
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn args0 serve");
    let daemon = Daemon {
        child,
        workbench,
        preview,
        root,
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if TcpStream::connect(workbench).await.is_ok() && TcpStream::connect(preview).await.is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "args0 serve did not start");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    daemon
}

fn auth() -> (&'static str, String) {
    ("authorization", format!("Bearer {TOKEN}"))
}

async fn api(d: &Daemon, method: Method, path: &str) -> HttpResp {
    let (k, v) = auth();
    http(d.workbench, method, path, &[(k, v.as_str())], None).await
}

#[tokio::test]
async fn daemon_serves_preview_on_distinct_origin_and_rejects_it_on_workbench() {
    let d = start_daemon("", |_| Vec::new()).await;
    let preview_origin = format!("http://{}", d.preview);
    assert_ne!(d.workbench.port(), d.preview.port());

    // Workbench responses carry a strict CSP without unsafe-eval.
    let r = get_(d.workbench, "/api/health", &[]).await;
    assert_eq!(r.status, StatusCode::OK);
    let csp = r.header("content-security-policy").expect("workbench CSP");
    assert!(csp.contains("default-src 'self'") && csp.contains("script-src 'self'"));
    assert!(csp.contains("object-src 'none'") && csp.contains("frame-ancestors 'none'"));
    assert!(!csp.contains("unsafe-eval"), "{csp}");
    let r = get_(d.workbench, "/", &[]).await;
    assert!(!r.header("content-security-policy").unwrap().contains("unsafe-eval"));

    // `/preview/...` is never served on the workbench origin (not even as SPA fallback).
    let services = api(&d, Method::GET, "/api/services").await;
    assert_eq!(services.status, StatusCode::OK, "{}", services.body);
    let project_id = services.json()["project_id"].as_str().unwrap().to_string();
    assert_eq!(services.json()["preview_origin"], preview_origin);
    for path in [
        format!("/preview/{project_id}/thread-x/web/"),
        "/preview".to_string(),
        "/preview/".to_string(),
        "/preview?x=1".to_string(),
        "//preview/p/t/web/".to_string(),
    ] {
        let r = get_(d.workbench, &path, &[]).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}");
        assert!(r.header("content-security-policy").is_some());
    }

    // The preview listener serves no workbench surface.
    for path in ["/", "/api/health", "/api/services", "/ws", "/index.html"] {
        let (k, v) = auth();
        let r = get_(d.preview, path, &[(k, v.as_str())]).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path} on preview origin");
        assert_preview_isolation_headers(&r);
    }

    // CORS: the preview origin is rejected by `/api/*` even though it was passed to
    // --allow-origin, and never receives Access-Control-Allow-Origin.
    for (method, path) in [(Method::GET, "/api/health"), (Method::GET, "/api/services"), (Method::OPTIONS, "/api/services")] {
        let (k, v) = auth();
        let r = http(
            d.workbench,
            method.clone(),
            path,
            &[
                ("origin", preview_origin.as_str()),
                ("sec-fetch-site", "same-site"),
                ("access-control-request-method", "GET"),
                (k, v.as_str()),
            ],
            None,
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{method} {path}: {}", r.body);
        assert!(r.header("access-control-allow-origin").is_none());
    }
    let r = http(
        d.workbench,
        Method::GET,
        "/ws",
        &[
            ("origin", preview_origin.as_str()),
            ("connection", "Upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-version", "13"),
            ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "cross-site WS from preview origin");

    // Services control plane is auth-gated (SEC-1).
    let r = get_(d.workbench, "/api/services", &[]).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = http(d.workbench, Method::POST, "/api/worktrees/thread-x/services/web/start", &[], None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn daemon_supervises_service_and_proxies_it_end_to_end() {
    let helper = std::env::current_exe().unwrap();
    let services_toml = format!(
        "\n[[services]]\nname = \"echo\"\ncmd = \"exec '{}' --exact preview_upstream_helper --ignored --nocapture --test-threads=1\"\nready_timeout_secs = 60\n[services.env]\n{HELPER_ENV} = \"1\"\n",
        helper.display()
    );
    let d = start_daemon(&services_toml, |_| Vec::new()).await;
    let cfg = api(&d, Method::GET, "/api/services").await.json();
    let project_id = cfg["project_id"].as_str().unwrap().to_string();

    // Create a real git worktree where the daemon keeps them.
    let project = d.root.join("proj");
    let wt = d.root.join(format!("xdg/args0/projects/{project_id}/worktrees/thread-e2e"));
    git(&project, &["worktree", "add", "-q", "-b", "thread-e2e", wt.to_str().unwrap()]);

    // Unknown services 404; ephemeral scratch worktrees never host services.
    let r = api(&d, Method::POST, "/api/worktrees/thread-e2e/services/nope/start").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let scratch = wt.with_file_name(".scratch-0001abcd0001abcd");
    git(&project, &["worktree", "add", "-q", "--detach", scratch.to_str().unwrap()]);
    let r = api(&d, Method::POST, "/api/worktrees/.scratch-0001abcd0001abcd/services/echo/start").await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert!(r.body.contains("scratch"));

    let r = api(&d, Method::POST, "/api/worktrees/thread-e2e/services/echo/start").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let started = r.json();
    assert_eq!(started["project_id"], project_id);
    let preview_path = format!("/preview/{project_id}/thread-e2e/echo/");
    assert_eq!(started["preview_path"], preview_path);
    assert_eq!(
        started["preview_url"],
        format!("http://{}{preview_path}", d.preview)
    );
    let preview_url = started["preview_url"].as_str().unwrap();
    assert!(!preview_url.contains(TOKEN) && !preview_url.contains("token"));

    // Wait for Ready.
    let deadline = Instant::now() + Duration::from_secs(90);
    let view = loop {
        let v = api(&d, Method::GET, "/api/worktrees/thread-e2e/services").await.json();
        let inst = v["services"][0]["instance"].clone();
        match inst["status"].as_str() {
            Some("ready") => break inst,
            Some("failed") | Some("stopped") => panic!("service did not start: {inst}"),
            _ => {}
        }
        assert!(Instant::now() < deadline, "service never became ready: {v}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let pid = view["pid"].as_u64().unwrap();
    assert!(pid_alive(pid));
    let local_port = view["local_port"].as_u64().unwrap();
    assert_ne!(local_port, d.preview.port() as u64);

    // Proxied through the isolated origin with credentials stripped.
    let r = get_(d.preview, &format!("{preview_path}hello?x=1"), CREDENTIAL_HEADERS).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_preview_isolation_headers(&r);
    assert!(r.header("set-cookie").is_none());
    let echoed = r.json();
    assert_eq!(echoed["uri"], "/hello?x=1");
    assert_credentials_stripped(&echoed);

    // The service never inherited the workbench token (custom --auth-token-env name).
    let r = get_(d.preview, &format!("{preview_path}env/{TOKEN_ENV}"), &[]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body, "unset", "service inherited the workbench token");

    // Mismatched project_id never resolves, even for a running service.
    let r = get_(d.preview, "/preview/other-0123456789ab/thread-e2e/echo/", &[]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // Logs are auth-gated and bounded.
    let r = get_(d.workbench, "/api/worktrees/thread-e2e/services/echo/logs", &[]).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let logs = api(&d, Method::GET, "/api/worktrees/thread-e2e/services/echo/logs?limit=50").await;
    assert_eq!(logs.status, StatusCode::OK);
    assert!(logs.json()["lines"].as_array().unwrap().len() <= 50);
    assert!(logs.body.contains("echo upstream listening"), "{}", logs.body);

    // Stop reaps the process and the preview disappears.
    let r = api(&d, Method::POST, "/api/worktrees/thread-e2e/services/echo/stop").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json()["status"], "stopped");
    assert!(!pid_alive(pid), "service process survived stop");
    let r = get_(d.preview, &format!("{preview_path}hello"), &[]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // Restart then SIGTERM the daemon: graceful shutdown reaps the service process group.
    let r = api(&d, Method::POST, "/api/worktrees/thread-e2e/services/echo/restart").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let pid2 = r.json()["pid"].as_u64();
    let deadline = Instant::now() + Duration::from_secs(30);
    let pid2 = match pid2 {
        Some(p) => p,
        None => loop {
            let v = api(&d, Method::GET, "/api/worktrees/thread-e2e/services").await.json();
            if let Some(p) = v["services"][0]["instance"]["pid"].as_u64() {
                break p;
            }
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(100)).await;
        },
    };
    assert!(pid_alive(pid2));
    let mut d = d;
    let daemon_pid = d.child.id().unwrap();
    std::process::Command::new("kill")
        .args(["-TERM", &daemon_pid.to_string()])
        .status()
        .unwrap();
    let status = tokio::time::timeout(Duration::from_secs(40), d.child.wait())
        .await
        .expect("daemon did not exit after SIGTERM")
        .unwrap();
    assert!(status.success(), "daemon exit status {status}");
    assert!(!pid_alive(pid2), "service process survived daemon shutdown");
}

#[tokio::test]
async fn preview_base_url_override_never_trusts_listener_or_advertised_origin() {
    let advertised = "https://preview.example.test:9443";
    let trusted = "http://trusted.example.test";
    // Misconfiguration on purpose: the advertised origin *and* every alias of the actual
    // listener are allow-listed; none of them may become a trusted workbench origin.
    let d = start_daemon("", |preview| {
        let mut args = vec!["--preview-base-url".to_string(), format!("{advertised}/")];
        for origin in [
            advertised.to_string(),
            format!("http://127.0.0.1:{}", preview.port()),
            format!("http://localhost:{}", preview.port()),
            trusted.to_string(),
        ] {
            args.push("--allow-origin".into());
            args.push(origin);
        }
        args
    })
    .await;

    let cfg = api(&d, Method::GET, "/api/services").await;
    assert_eq!(cfg.json()["preview_origin"], advertised);

    let candidates = [
        advertised.to_string(),
        format!("http://127.0.0.1:{}", d.preview.port()),
        format!("http://localhost:{}", d.preview.port()),
    ];
    for origin in &candidates {
        for method in [Method::GET, Method::OPTIONS] {
            let (k, v) = auth();
            let r = http(
                d.workbench,
                method.clone(),
                "/api/services",
                &[
                    ("origin", origin.as_str()),
                    ("sec-fetch-site", "cross-site"),
                    ("access-control-request-method", "GET"),
                    (k, v.as_str()),
                ],
                None,
            )
            .await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{method} from {origin}: {}", r.body);
            assert!(r.header("access-control-allow-origin").is_none());
        }
    }
    // Control: a genuinely trusted origin still works, so the filtering is targeted.
    let r = http(
        d.workbench,
        Method::OPTIONS,
        "/api/services",
        &[
            ("origin", trusted),
            ("sec-fetch-site", "cross-site"),
            ("access-control-request-method", "GET"),
        ],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(r.header("access-control-allow-origin"), Some(trusted));
}

#[tokio::test]
async fn canonicalized_preview_origins_are_excluded_from_cors() {
    let advertised_raw = "http://[0:0:0:0:0:0:0:1]:9443";
    let advertised_canonical = "http://[::1]:9443";
    let trusted = "http://trusted.example.test";
    let d = start_daemon("", |preview| {
        let mut args = vec!["--preview-base-url".to_string(), advertised_raw.to_string()];
        for origin in [
            advertised_canonical.to_string(),
            advertised_raw.to_string(),
            "http://[::1]:09443".to_string(),
            format!("http://127.1:{}", preview.port()),
            format!("http://0177.0.0.1:{}", preview.port()),
            trusted.to_string(),
        ] {
            args.push("--allow-origin".into());
            args.push(origin);
        }
        args
    })
    .await;

    let cfg = api(&d, Method::GET, "/api/services").await;
    assert_eq!(cfg.status, StatusCode::OK, "{}", cfg.body);
    assert_eq!(cfg.json()["preview_origin"], advertised_canonical);

    let candidates = [
        advertised_canonical.to_string(),
        advertised_raw.to_string(),
        format!("http://127.0.0.1:{}", d.preview.port()),
        format!("http://127.1:{}", d.preview.port()),
    ];
    for origin in &candidates {
        for method in [Method::GET, Method::OPTIONS] {
            let (k, v) = auth();
            let r = http(
                d.workbench,
                method.clone(),
                "/api/services",
                &[
                    ("origin", origin.as_str()),
                    ("sec-fetch-site", "cross-site"),
                    ("access-control-request-method", "GET"),
                    (k, v.as_str()),
                ],
                None,
            )
            .await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{method} from {origin}: {}", r.body);
            assert!(r.header("access-control-allow-origin").is_none());
        }
    }

    // Positive control: a genuinely trusted origin still receives CORS headers.
    let r = http(
        d.workbench,
        Method::OPTIONS,
        "/api/services",
        &[
            ("origin", trusted),
            ("sec-fetch-site", "cross-site"),
            ("access-control-request-method", "GET"),
        ],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(r.header("access-control-allow-origin"), Some(trusted));
    drop(d);

    // Workbench equality check also canonicalizes origins before comparing.
    let root = std::env::temp_dir().join(format!("args0-sec7-eq-{}", uuid::Uuid::new_v4().simple()));
    let project = root.join("proj");
    let xdg = root.join("xdg");
    std::fs::create_dir_all(project.join(".args0")).unwrap();
    std::fs::create_dir_all(&xdg).unwrap();
    std::fs::write(project.join(".args0/config.toml"), "project_name = \"proj\"\n").unwrap();
    std::fs::write(project.join("README.md"), "fixture\n").unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    git(&project, &["-c", "user.email=t@example.com", "-c", "user.name=t", "add", "-A"]);
    git(
        &project,
        &["-c", "user.email=t@example.com", "-c", "user.name=t", "commit", "-qm", "init"],
    );
    let wb_port = free_port();
    let pv_port = free_port();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_args0"))
        .arg("serve")
        .arg("--project")
        .arg(&project)
        .arg("--bind")
        .arg(format!("127.0.0.1:{wb_port}"))
        .arg("--preview-bind")
        .arg(format!("127.0.0.1:{pv_port}"))
        .arg("--preview-base-url")
        .arg(format!("http://127.1:{wb_port}"))
        .arg("--auth-token-env")
        .arg(TOKEN_ENV)
        .env(TOKEN_ENV, TOKEN)
        .env("XDG_DATA_HOME", &xdg)
        .output()
        .expect("run args0 serve");
    let _ = std::fs::remove_dir_all(&root);
    assert!(!out.status.success(), "expected serve to reject workbench-equivalent preview origin");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("must differ from the workbench origin"),
        "unexpected stderr: {stderr}"
    );
}
