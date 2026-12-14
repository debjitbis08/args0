//! Origin-isolated HTTP + WebSocket preview reverse proxy (SEC-7).
//!
//! Served **only** on the dedicated preview listener (`--preview-bind`, default
//! `127.0.0.1:7422`), never on the workbench router, so previewed (untrusted) app code runs on a
//! different browser origin than the workbench and can't read its `localStorage` API token or
//! call `/api/*` / `/ws` with it.
//!
//! Routes: `/preview/{project_id}/{slug}/{service}/{*rest}` (plus the `.../{service}` root,
//! which redirects to the trailing-slash form). Targets are resolved through a
//! [`PreviewTargetResolver`], so a future multi-project daemon can swap the single-project
//! resolver for a `project_id -> AppState` map without touching the proxy.
//!
//! Hygiene applied to every proxied exchange:
//! * inbound `Cookie`, `Authorization`, `Proxy-Authorization` and `X-Args0-Token` are stripped
//!   (workbench credentials never reach previewed apps), as is the entire client-supplied
//!   `Forwarded` / `X-Forwarded-*` / `X-Real-IP` family; trusted `X-Forwarded-Host` /
//!   `-Proto` values come only from the daemon's configured preview origin;
//! * upstream `Set-Cookie` is dropped (cookies ignore ports, so a preview app could otherwise
//!   plant cookies on the workbench host);
//! * responses carry `Cross-Origin-Opener-Policy: same-origin`, `X-Content-Type-Options:
//!   nosniff` and `Referrer-Policy: no-referrer`;
//! * upstream targets must be loopback addresses (SEC-5).

use crate::http_security::preview_headers_layer;
use args0_core::config::is_valid_project_id;
use args0_core::services::PREVIEW_ROUTE_PREFIX;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode, Version};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use hyper_util::rt::TokioIo;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// Upper bound for connecting to an upstream service.
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound for the upstream to send response headers.
const UPSTREAM_HEADERS_TIMEOUT: Duration = Duration::from_secs(120);

/// Resolves `(project_id, worktree slug, service name)` to a supervised service's loopback
/// address. Returns `None` for unknown projects, worktrees, services, or stopped instances.
pub trait PreviewTargetResolver: Send + Sync + 'static {
    fn resolve(&self, project_id: &str, slug: &str, service: &str) -> Option<SocketAddr>;
}

/// Trusted forwarding metadata derived from the configured preview origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicOrigin {
    pub proto: String,
    pub host: String,
}

impl PublicOrigin {
    /// Parses `scheme://host[:port]` (as validated by `args0 serve`); `None` otherwise.
    pub fn parse(origin: &str) -> Option<Self> {
        let parsed = crate::http_security::parse_http_origin_config(origin)?;
        let host = parsed.host_with_port();
        Some(Self {
            proto: parsed.scheme,
            host,
        })
    }
}

#[derive(Clone)]
struct ProxyState {
    resolver: Arc<dyn PreviewTargetResolver>,
    public: Option<PublicOrigin>,
}

/// Builds the preview listener's router. Mount this on its own listener only.
/// `public_origin` (the advertised preview origin) is the only source of the
/// `X-Forwarded-Host` / `X-Forwarded-Proto` values sent upstream.
pub fn preview_router(
    resolver: Arc<dyn PreviewTargetResolver>,
    public_origin: Option<String>,
) -> Router {
    let public = public_origin.as_deref().and_then(PublicOrigin::parse);
    Router::new()
        .route(
            "/preview/{project_id}/{slug}/{service}",
            any(redirect_to_root),
        )
        .route("/preview/{project_id}/{slug}/{service}/", any(proxy))
        .route("/preview/{project_id}/{slug}/{service}/{*rest}", any(proxy))
        .fallback(not_found)
        .with_state(ProxyState { resolver, public })
        .layer(axum::middleware::from_fn(preview_headers_layer))
}

async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "preview not found").into_response()
}

fn valid_segment(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains(['/', '\\', '\0'])
        && s.len() <= 128
}

fn resolve_target(
    st: &ProxyState,
    project_id: &str,
    slug: &str,
    service: &str,
) -> Option<SocketAddr> {
    if !is_valid_project_id(project_id) || !valid_segment(slug) || !valid_segment(service) {
        return None;
    }
    st.resolver
        .resolve(project_id, slug, service)
        .filter(|addr| addr.ip().is_loopback())
}

async fn redirect_to_root(
    State(st): State<ProxyState>,
    Path((project_id, slug, service)): Path<(String, String, String)>,
    req: Request,
) -> Response {
    if resolve_target(&st, &project_id, &slug, &service).is_none() {
        return not_found().await;
    }
    // Re-use the raw (still percent-encoded) path so the redirect can't be steered elsewhere.
    let mut location = format!("{}/", req.uri().path());
    if let Some(q) = req.uri().query() {
        location.push('?');
        location.push_str(q);
    }
    match HeaderValue::from_str(&location) {
        Ok(v) => (StatusCode::PERMANENT_REDIRECT, [(header::LOCATION, v)]).into_response(),
        Err(_) => not_found().await,
    }
}

/// Splits a raw request path `/preview/{pid}/{slug}/{svc}/{rest...}` into the encoded mount
/// prefix (no trailing slash) and the upstream path (always starting with `/`).
fn split_preview_path(raw_path: &str) -> Option<(String, String)> {
    let mut parts = raw_path.splitn(6, '/');
    let (Some(""), Some(prefix), Some(pid), Some(slug), Some(svc)) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return None;
    };
    if format!("/{prefix}") != PREVIEW_ROUTE_PREFIX {
        return None;
    }
    let rest = parts.next().unwrap_or("");
    Some((format!("/{prefix}/{pid}/{slug}/{svc}"), format!("/{rest}")))
}

/// Request headers that must never be forwarded to a previewed app (`name` is lowercase).
fn is_stripped_request_header(name: &str) -> bool {
    matches!(
        name,
        // Workbench / browser credentials (SEC-3, SEC-7).
        "cookie" | "authorization" | "proxy-authorization" | "x-args0-token"
        // Rewritten below; never trust client-supplied values.
        | "host" | "forwarded" | "x-real-ip" | "x-client-ip" | "true-client-ip"
    ) || name.starts_with("x-forwarded-")
}

/// Hop-by-hop headers (RFC 9110 §7.6.1) plus any listed in `Connection`.
fn hop_by_hop_names(headers: &HeaderMap) -> Vec<String> {
    let mut names: Vec<String> = [
        "connection",
        "keep-alive",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for v in headers.get_all(header::CONNECTION) {
        if let Ok(s) = v.to_str() {
            names.extend(
                s.split(',')
                    .map(|p| p.trim().to_ascii_lowercase())
                    .filter(|p| !p.is_empty()),
            );
        }
    }
    names
}

fn is_upgrade_request(headers: &HeaderMap) -> bool {
    headers.contains_key(header::UPGRADE)
        && headers
            .get_all(header::CONNECTION)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|p| p.trim().eq_ignore_ascii_case("upgrade"))
}

/// Builds the header map forwarded upstream.
pub fn upstream_request_headers(
    inbound: &HeaderMap,
    upstream: SocketAddr,
    mount_prefix: &str,
    public: Option<&PublicOrigin>,
) -> HeaderMap {
    let hop = hop_by_hop_names(inbound);
    let upgrade = is_upgrade_request(inbound);
    let mut out = HeaderMap::with_capacity(inbound.len() + 4);
    for (name, value) in inbound {
        let n = name.as_str();
        if is_stripped_request_header(n) || hop.iter().any(|h| h == n) {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    if upgrade {
        if let Some(up) = inbound.get(header::UPGRADE) {
            out.insert(header::UPGRADE, up.clone());
            out.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        }
    }
    if let Ok(v) = HeaderValue::from_str(&upstream.to_string()) {
        out.insert(header::HOST, v);
    }
    // Never derived from the (client-controlled) inbound Host header.
    if let Some(public) = public {
        if let (Ok(host), Ok(proto)) = (
            HeaderValue::from_str(&public.host),
            HeaderValue::from_str(&public.proto),
        ) {
            out.insert(HeaderName::from_static("x-forwarded-host"), host);
            out.insert(HeaderName::from_static("x-forwarded-proto"), proto);
        }
    }
    if let Ok(v) = HeaderValue::from_str(mount_prefix) {
        out.insert(HeaderName::from_static("x-forwarded-prefix"), v);
    }
    out
}

/// Rewrites upstream redirects that point at the service root (`/x` or
/// `http://127.0.0.1:<port>/x`) so they stay under the preview mount prefix.
fn rewrite_location(value: &HeaderValue, upstream: SocketAddr, mount_prefix: &str) -> HeaderValue {
    let Ok(raw) = value.to_str() else {
        return value.clone();
    };
    let upstream_base = format!("http://{upstream}");
    let rewritten = if let Some(rest) = raw.strip_prefix(&upstream_base) {
        if rest.is_empty() || rest.starts_with('/') {
            Some(format!("{mount_prefix}{}", if rest.is_empty() { "/" } else { rest }))
        } else {
            None
        }
    } else if raw.starts_with('/') && !raw.starts_with("//") && !raw.starts_with(mount_prefix) {
        Some(format!("{mount_prefix}{raw}"))
    } else {
        None
    };
    rewritten
        .and_then(|s| HeaderValue::from_str(&s).ok())
        .unwrap_or_else(|| value.clone())
}

/// Builds the header map returned to the browser.
pub fn downstream_response_headers(
    upstream_headers: &HeaderMap,
    switching_protocols: bool,
    upstream: SocketAddr,
    mount_prefix: &str,
) -> HeaderMap {
    let hop = hop_by_hop_names(upstream_headers);
    let mut out = HeaderMap::with_capacity(upstream_headers.len());
    for (name, value) in upstream_headers {
        let n = name.as_str();
        if n == "set-cookie" {
            continue;
        }
        let keep_for_upgrade = switching_protocols && (n == "connection" || n == "upgrade");
        if !keep_for_upgrade && hop.iter().any(|h| h == n) {
            continue;
        }
        if n == "location" {
            out.append(name.clone(), rewrite_location(value, upstream, mount_prefix));
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

fn bad_gateway(msg: &str) -> Response {
    (StatusCode::BAD_GATEWAY, format!("preview upstream unavailable: {msg}")).into_response()
}

async fn proxy(
    State(st): State<ProxyState>,
    Path(params): Path<Vec<(String, String)>>,
    mut req: Request,
) -> Response {
    let get = |k: &str| {
        params
            .iter()
            .find(|(name, _)| name == k)
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
    };
    let Some(target) = resolve_target(&st, get("project_id"), get("slug"), get("service")) else {
        return not_found().await;
    };
    let Some((mount_prefix, upstream_path)) = split_preview_path(req.uri().path()) else {
        return not_found().await;
    };
    let path_and_query = match req.uri().query() {
        Some(q) => format!("{upstream_path}?{q}"),
        None => upstream_path,
    };

    let upgrade = is_upgrade_request(req.headers());
    let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut req));
    let headers = upstream_request_headers(req.headers(), target, &mount_prefix, st.public.as_ref());
    let method = req.method().clone();

    let mut upstream_req = match axum::http::Request::builder()
        .method(method)
        .uri(path_and_query)
        .version(Version::HTTP_11)
        .body(req.into_body())
    {
        Ok(r) => r,
        Err(_) => return (StatusCode::BAD_REQUEST, "invalid preview request").into_response(),
    };
    *upstream_req.headers_mut() = headers;

    let stream = match tokio::time::timeout(
        UPSTREAM_CONNECT_TIMEOUT,
        tokio::net::TcpStream::connect(target),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(err)) => return bad_gateway(&err.to_string()),
        Err(_) => return bad_gateway("connect timed out"),
    };
    let (mut sender, conn) =
        match hyper::client::conn::http1::Builder::new()
            .handshake::<_, Body>(TokioIo::new(stream))
            .await
        {
            Ok(pair) => pair,
            Err(err) => return bad_gateway(&err.to_string()),
        };
    tokio::spawn(async move {
        if let Err(err) = conn.with_upgrades().await {
            tracing::debug!(error = %err, "preview upstream connection ended with error");
        }
    });

    let mut upstream_resp = match tokio::time::timeout(
        UPSTREAM_HEADERS_TIMEOUT,
        sender.send_request(upstream_req),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => return bad_gateway(&err.to_string()),
        Err(_) => return bad_gateway("timed out waiting for response headers"),
    };

    let status = upstream_resp.status();
    let switching = status == StatusCode::SWITCHING_PROTOCOLS;
    if switching {
        let Some(client_upgrade) = client_upgrade else {
            return bad_gateway("unexpected protocol switch");
        };
        let upstream_upgrade = hyper::upgrade::on(&mut upstream_resp);
        tokio::spawn(async move {
            let (client, upstream) = match tokio::join!(client_upgrade, upstream_upgrade) {
                (Ok(c), Ok(u)) => (c, u),
                _ => return,
            };
            let mut client = TokioIo::new(client);
            let mut upstream = TokioIo::new(upstream);
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        });
    }

    let headers =
        downstream_response_headers(upstream_resp.headers(), switching, target, &mount_prefix);
    let body = if switching {
        Body::empty()
    } else {
        Body::new(upstream_resp.into_body())
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    *resp.headers_mut() = headers;
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr() -> SocketAddr {
        "127.0.0.1:41000".parse().unwrap()
    }

    #[test]
    fn splits_mount_prefix_from_raw_upstream_path() {
        assert_eq!(
            split_preview_path("/preview/p-0123456789ab/thread-a/web/"),
            Some(("/preview/p-0123456789ab/thread-a/web".into(), "/".into()))
        );
        assert_eq!(
            split_preview_path("/preview/p/t/web/assets/a%20b.js"),
            Some(("/preview/p/t/web".into(), "/assets/a%20b.js".into()))
        );
        assert_eq!(split_preview_path("/api/health"), None);
        assert_eq!(split_preview_path("/preview/p/t"), None);
    }

    #[test]
    fn strips_credentials_hop_by_hop_and_spoofable_forwarding_headers() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, HeaderValue::from_static("sid=1"));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer t"));
        h.insert("x-args0-token", HeaderValue::from_static("t"));
        h.insert("x-forwarded-for", HeaderValue::from_static("6.6.6.6"));
        h.insert("x-forwarded-port", HeaderValue::from_static("1"));
        h.insert("x-forwarded-server", HeaderValue::from_static("evil"));
        h.insert("x-forwarded-host", HeaderValue::from_static("evil.example"));
        h.insert("x-real-ip", HeaderValue::from_static("6.6.6.6"));
        h.insert(header::HOST, HeaderValue::from_static("127.0.0.1:7422"));
        h.insert(header::CONNECTION, HeaderValue::from_static("keep-alive, x-custom"));
        h.insert("x-custom", HeaderValue::from_static("1"));
        h.insert(header::ACCEPT, HeaderValue::from_static("text/html"));
        let public = PublicOrigin::parse("https://Box.tailnet.ts.net:8443/").unwrap();
        let out = upstream_request_headers(&h, addr(), "/preview/p/t/web", Some(&public));
        for gone in [
            "cookie", "authorization", "x-args0-token", "x-forwarded-for", "x-forwarded-port",
            "x-forwarded-server", "x-real-ip", "x-custom", "connection",
        ] {
            assert!(!out.contains_key(gone), "{gone} should be stripped");
        }
        assert_eq!(out[header::HOST], "127.0.0.1:41000");
        assert_eq!(out["x-forwarded-host"], "box.tailnet.ts.net:8443");
        assert_eq!(out["x-forwarded-proto"], "https");
        // Without a configured origin nothing is derived from the inbound Host.
        let out = upstream_request_headers(&h, addr(), "/preview/p/t/web", None);
        assert!(!out.contains_key("x-forwarded-host"));
        assert!(!out.contains_key("x-forwarded-proto"));
        assert!(PublicOrigin::parse("javascript://x").is_none());
        assert!(PublicOrigin::parse("http://a/b").is_none());
        assert_eq!(out["x-forwarded-prefix"], "/preview/p/t/web");
        assert_eq!(out[header::ACCEPT], "text/html");

        let mut ws = HeaderMap::new();
        ws.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
        ws.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        ws.insert("sec-websocket-key", HeaderValue::from_static("k"));
        let out = upstream_request_headers(&ws, addr(), "/preview/p/t/web", None);
        assert_eq!(out[header::UPGRADE], "websocket");
        assert_eq!(out[header::CONNECTION], "upgrade");
        assert_eq!(out["sec-websocket-key"], "k");
    }

    #[test]
    fn drops_set_cookie_and_keeps_redirects_under_prefix() {
        let mut h = HeaderMap::new();
        h.insert(header::SET_COOKIE, HeaderValue::from_static("a=b"));
        h.insert(header::LOCATION, HeaderValue::from_static("/login?next=%2F"));
        h.insert(header::TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
        let out = downstream_response_headers(&h, false, addr(), "/preview/p/t/web");
        assert!(!out.contains_key(header::SET_COOKIE));
        assert!(!out.contains_key(header::TRANSFER_ENCODING));
        assert_eq!(out[header::LOCATION], "/preview/p/t/web/login?next=%2F");

        let mut abs = HeaderMap::new();
        abs.insert(header::LOCATION, HeaderValue::from_static("http://127.0.0.1:41000/x"));
        let out = downstream_response_headers(&abs, false, addr(), "/preview/p/t/web");
        assert_eq!(out[header::LOCATION], "/preview/p/t/web/x");

        let mut ext = HeaderMap::new();
        ext.insert(header::LOCATION, HeaderValue::from_static("https://example.com/"));
        let out = downstream_response_headers(&ext, false, addr(), "/preview/p/t/web");
        assert_eq!(out[header::LOCATION], "https://example.com/");
    }
}
