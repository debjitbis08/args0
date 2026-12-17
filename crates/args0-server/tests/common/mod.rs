//! Shared harness for the `security_*` integration tests: spawns the real `args0 serve`
//! binary against throwaway projects + `XDG_DATA_HOME`, and speaks raw HTTP/1.1 and
//! WebSocket so tests control every header (Host, Origin, forwarding headers, ...).
#![allow(dead_code)]

use axum::body::Body;
use axum::http::{HeaderMap, Method, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub const TOKEN: &str = "security-suite-admin-token-0123456789abcdef";
const TOKEN_ENV: &str = "ARGS0_SECURITY_SUITE_TOKEN";

pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

pub fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git must be installed");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

pub struct Daemon {
    pub child: tokio::process::Child,
    /// Address tests connect to (always loopback).
    pub addr: SocketAddr,
    pub preview: SocketAddr,
    pub root: PathBuf,
    pub xdg: PathBuf,
    pub projects: Vec<PathBuf>,
    pub token: String,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub struct Opts<'a> {
    /// `(directory name, extra config.toml)` per project, loaded in order.
    pub projects: Vec<(&'a str, String)>,
    /// Bind IP (`127.0.0.1` or `0.0.0.0`).
    pub bind_ip: &'a str,
    pub extra_args: Vec<String>,
    /// Pass the admin token via `--auth-token-env`; otherwise read the generated `api.token`.
    pub token_via_env: bool,
}

impl Default for Opts<'_> {
    fn default() -> Self {
        Self {
            projects: vec![("alpha", String::new())],
            bind_ip: "127.0.0.1",
            extra_args: Vec::new(),
            token_via_env: true,
        }
    }
}

pub async fn start(opts: Opts<'_>) -> Daemon {
    let root = std::env::temp_dir().join(format!("args0-sec-{}", uuid::Uuid::new_v4().simple()));
    let xdg = root.join("xdg");
    std::fs::create_dir_all(&xdg).unwrap();
    let mut projects = Vec::new();
    for (name, extra) in &opts.projects {
        let p = root.join(name);
        std::fs::create_dir_all(p.join(".args0")).unwrap();
        std::fs::write(
            p.join(".args0/config.toml"),
            format!("project_name = \"{name}\"\n{extra}"),
        )
        .unwrap();
        std::fs::write(p.join("README.md"), format!("{name} fixture\n")).unwrap();
        git(&p, &["init", "-q", "-b", "main"]);
        git(
            &p,
            &[
                "-c",
                "user.email=t@example.com",
                "-c",
                "user.name=t",
                "add",
                "-A",
            ],
        );
        git(
            &p,
            &[
                "-c",
                "user.email=t@example.com",
                "-c",
                "user.name=t",
                "commit",
                "-qm",
                "init",
            ],
        );
        projects.push(p.canonicalize().unwrap());
    }
    let port = free_port();
    let preview: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let stderr_path = root.join("serve.stderr");
    let stderr = std::fs::File::create(&stderr_path).unwrap();
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_args0"));
    cmd.arg("serve");
    for p in &projects {
        cmd.arg("--project").arg(p);
    }
    cmd.arg("--bind")
        .arg(format!("{}:{port}", opts.bind_ip))
        .arg("--preview-bind")
        .arg(preview.to_string())
        .args(&opts.extra_args)
        .env("XDG_DATA_HOME", &xdg)
        .env_remove("ARGS0_API_TOKEN")
        .env_remove("ARGS0_ALLOWED_ORIGINS")
        .env_remove("ARGS0_ALLOWED_HOSTS")
        .env_remove("ARGS0_REQUIRE_AUTH")
        .env("RUST_LOG", "args0=warn")
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .kill_on_drop(true);
    if opts.token_via_env {
        cmd.arg("--auth-token-env")
            .arg(TOKEN_ENV)
            .env(TOKEN_ENV, TOKEN);
    }
    let child = cmd.spawn().expect("spawn args0 serve");
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut d = Daemon {
        child,
        addr,
        preview,
        root,
        xdg: xdg.clone(),
        projects,
        token: TOKEN.to_string(),
    };
    let addr_file = xdg.join("args0/daemon.addr");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if addr_file.is_file() && TcpStream::connect(addr).await.is_ok() {
            break;
        }
        if let Ok(Some(status)) = d.child.try_wait() {
            let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
            panic!("args0 serve exited early: {status}\n{stderr}");
        }
        assert!(Instant::now() < deadline, "args0 serve did not start");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !opts.token_via_env {
        d.token = std::fs::read_to_string(xdg.join("args0/api.token"))
            .unwrap()
            .trim()
            .to_string();
    }
    d
}

impl Daemon {
    pub fn bearer(&self) -> String {
        format!("Bearer {}", self.token)
    }

    /// Authenticated (admin) request.
    pub async fn admin(&self, method: Method, path: &str, body: Option<Value>) -> HttpResp {
        let auth = self.bearer();
        http(
            self.addr,
            method,
            path,
            &[("authorization", auth.as_str())],
            body,
        )
        .await
    }

    pub async fn get(&self, path: &str, headers: &[(&str, &str)]) -> HttpResp {
        http(self.addr, Method::GET, path, headers, None).await
    }

    /// `(id, name)` of every loaded project, sorted by name.
    pub async fn project_ids(&self) -> Vec<(String, String)> {
        let r = self.admin(Method::GET, "/api/projects", None).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        r.json()
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p["id"].as_str().unwrap().to_string(),
                    p["name"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    /// Mints a pairing code (admin) and exchanges it; returns `(device_id, token)`.
    pub async fn pair_device(&self, name: &str) -> (String, String) {
        let r = self
            .admin(Method::POST, "/api/pair/start", Some(serde_json::json!({})))
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let code = r.json()["code"].as_str().unwrap().to_string();
        let r = http(
            self.addr,
            Method::POST,
            "/api/pair/exchange",
            &[],
            Some(serde_json::json!({ "code": code, "device_name": name })),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let v = r.json();
        (
            v["device_id"].as_str().unwrap().to_string(),
            v["token"].as_str().unwrap().to_string(),
        )
    }
}

pub struct HttpResp {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

impl HttpResp {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|e| panic!("non-JSON body ({e}): {}", self.body))
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

/// Raw HTTP/1.1 request; a default `Host: <addr>` is added unless `headers` sets one.
pub async fn http(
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
    let mut builder = axum::http::Request::builder().method(method).uri(path);
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        builder = builder.header("host", addr.to_string());
    }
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
    let bytes = axum::body::to_bytes(Body::new(body), 16 << 20)
        .await
        .unwrap();
    HttpResp {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

/// Minimal WebSocket client (server frames are unmasked; we never send data frames).
pub struct Ws {
    stream: TcpStream,
    buf: Vec<u8>,
}

pub enum Frame {
    Text(String),
    Close(Option<u16>, String),
    Other(u8),
}

/// Performs the upgrade; `Err(status)` when the server refuses it.
pub async fn ws_connect(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> Result<Ws, u16> {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut req = format!(
        "GET {path} HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
    );
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        req.push_str(&format!("Host: {addr}\r\n"));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let mut chunk = [0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut chunk))
            .await
            .expect("WS handshake timed out")
            .unwrap();
        assert!(n > 0, "connection closed during WS handshake");
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if status != 101 {
        return Err(status);
    }
    let rest = buf[head_end + 4..].to_vec();
    Ok(Ws { stream, buf: rest })
}

impl Ws {
    pub async fn send_json(&mut self, value: Value) {
        let payload = serde_json::to_vec(&value).unwrap();
        let mut frame = vec![0x81];
        if payload.len() < 126 {
            frame.push(0x80 | payload.len() as u8);
        } else {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_be_bytes());
        }
        let mask = [1, 2, 3, 4];
        frame.extend_from_slice(&mask);
        frame.extend(
            payload
                .into_iter()
                .enumerate()
                .map(|(i, byte)| byte ^ mask[i % 4]),
        );
        self.stream.write_all(&frame).await.unwrap();
    }

    async fn fill(&mut self, n: usize, deadline: Instant) -> bool {
        while self.buf.len() < n {
            let mut chunk = [0u8; 16384];
            let left = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, self.stream.read(&mut chunk)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return false,
                Ok(Ok(k)) => self.buf.extend_from_slice(&chunk[..k]),
            }
        }
        true
    }

    /// Next frame within `timeout`; `None` on timeout or EOF.
    pub async fn next(&mut self, timeout: Duration) -> Option<Frame> {
        let deadline = Instant::now() + timeout;
        if !self.fill(2, deadline).await {
            return None;
        }
        let opcode = self.buf[0] & 0x0f;
        let len7 = (self.buf[1] & 0x7f) as usize;
        let (len, hdr) = match len7 {
            126 => {
                if !self.fill(4, deadline).await {
                    return None;
                }
                (u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize, 4)
            }
            127 => {
                if !self.fill(10, deadline).await {
                    return None;
                }
                let mut b = [0u8; 8];
                b.copy_from_slice(&self.buf[2..10]);
                (u64::from_be_bytes(b) as usize, 10)
            }
            n => (n, 2),
        };
        if !self.fill(hdr + len, deadline).await {
            return None;
        }
        let payload: Vec<u8> = self.buf[hdr..hdr + len].to_vec();
        self.buf.drain(..hdr + len);
        Some(match opcode {
            1 => Frame::Text(String::from_utf8_lossy(&payload).into_owned()),
            8 => {
                let code =
                    (payload.len() >= 2).then(|| u16::from_be_bytes([payload[0], payload[1]]));
                let reason = String::from_utf8_lossy(payload.get(2..).unwrap_or(&[])).into_owned();
                Frame::Close(code, reason)
            }
            op => Frame::Other(op),
        })
    }

    /// First text frame (the `snapshot`) as JSON.
    pub async fn snapshot(&mut self) -> Value {
        match self.next(Duration::from_secs(20)).await {
            Some(Frame::Text(t)) => serde_json::from_str(&t).unwrap(),
            _ => panic!("expected snapshot text frame"),
        }
    }
}
