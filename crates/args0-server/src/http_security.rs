//! Security response headers for the two HTTP origins the daemon serves.
//!
//! * **Workbench origin** (`--bind`, UI + `/api` + `/ws`): strict CSP without `unsafe-eval`
//!   that still runs the bundled SolidJS PWA (module scripts from `'self'` only; inline
//!   styles are allowed because Solid templates, KaTeX and CodeMirror emit them).
//! * **Preview origin** (`--preview-bind`): isolation headers so previewed apps can't reach
//!   into workbench windows or leak URLs (SEC-7).

use axum::extract::Request;
use axum::http::{header, HeaderName, HeaderValue};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::net::{Ipv4Addr, Ipv6Addr};

/// Content-Security-Policy for every workbench response.
pub const WORKBENCH_CSP: &str = "default-src 'self'; script-src 'self'; object-src 'none'; \
base-uri 'self'; frame-ancestors 'none'; form-action 'self'; connect-src 'self'; \
img-src 'self' data: blob:; font-src 'self' data:; style-src 'self' 'unsafe-inline'; \
worker-src 'self'; manifest-src 'self'";

pub const COOP_SAME_ORIGIN: &str = "same-origin";
pub const NOSNIFF: &str = "nosniff";
pub const NO_REFERRER: &str = "no-referrer";

fn set(resp: &mut Response, name: HeaderName, value: &'static str) {
    resp.headers_mut()
        .insert(name, HeaderValue::from_static(value));
}

/// Applies the workbench CSP and companion hardening headers to `resp`.
pub fn apply_workbench_headers(resp: &mut Response) {
    set(resp, header::CONTENT_SECURITY_POLICY, WORKBENCH_CSP);
    set(resp, header::X_CONTENT_TYPE_OPTIONS, NOSNIFF);
    set(resp, header::X_FRAME_OPTIONS, "DENY");
    set(resp, header::REFERRER_POLICY, NO_REFERRER);
}

/// Applies preview-origin isolation headers to `resp`, overriding whatever the upstream sent.
pub fn apply_preview_headers(resp: &mut Response) {
    set(
        resp,
        HeaderName::from_static("cross-origin-opener-policy"),
        COOP_SAME_ORIGIN,
    );
    set(resp, header::X_CONTENT_TYPE_OPTIONS, NOSNIFF);
    set(resp, header::REFERRER_POLICY, NO_REFERRER);
}

/// True for paths that belong to the preview origin only (`/preview`, `/preview/...`).
pub fn is_preview_path(path: &str) -> bool {
    let p = path.trim_start_matches('/');
    let first = p.split('/').next().unwrap_or("");
    first.eq_ignore_ascii_case("preview")
}

/// `axum::middleware::from_fn` layer for the workbench origin: adds security headers and
/// guarantees `/preview/...` is never served there (not even as the SPA fallback), so
/// previewed apps can only ever run on the separate preview origin (SEC-7).
pub async fn workbench_headers_layer(req: Request, next: Next) -> Response {
    let mut resp = if is_preview_path(req.uri().path()) {
        (
            axum::http::StatusCode::NOT_FOUND,
            "previews are served on the separate preview origin",
        )
            .into_response()
    } else {
        next.run(req).await
    };
    apply_workbench_headers(&mut resp);
    resp
}

/// `axum::middleware::from_fn` layer adding preview isolation headers.
pub async fn preview_headers_layer(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    apply_preview_headers(&mut resp);
    resp
}

/// Browser-canonicalized HTTP(S) origin (`scheme://host[:port]`, default ports explicit).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanonicalOrigin {
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

impl CanonicalOrigin {
    /// Default port for `self.scheme` (`443` for `https`, `80` for `http`).
    pub fn default_port(&self) -> u16 {
        if self.scheme == "https" {
            443
        } else {
            80
        }
    }

    /// Host plus `:port` only when non-default for `self.scheme`.
    pub fn host_with_port(&self) -> String {
        if self.port == self.default_port() {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Serializes the canonical WHATWG origin string (default port omitted).
    pub fn to_origin_string(&self) -> String {
        format!("{}://{}", self.scheme, self.host_with_port())
    }
}

/// Formats an IPv6 address per WHATWG URL §3.6 (lowercase hex, longest leftmost `::` run).
fn format_whatwg_ipv6(addr: Ipv6Addr) -> String {
    let pieces = addr.segments();
    let mut best_start = None;
    let mut best_len = 1usize;
    let mut cur_start = None;
    let mut cur_len = 0usize;

    for (i, &piece) in pieces.iter().enumerate() {
        if piece == 0 {
            if cur_start.is_none() {
                cur_start = Some(i);
                cur_len = 1;
            } else {
                cur_len += 1;
            }
            if cur_len > best_len {
                best_len = cur_len;
                best_start = cur_start;
            }
        } else {
            cur_start = None;
            cur_len = 0;
        }
    }

    let mut out = String::new();
    let mut ignore0 = false;
    for (i, &piece) in pieces.iter().enumerate() {
        if ignore0 && piece == 0 {
            continue;
        }
        ignore0 = false;
        if best_start == Some(i) {
            out.push_str(if i == 0 { "::" } else { ":" });
            ignore0 = true;
            continue;
        }
        use std::fmt::Write;
        let _ = write!(&mut out, "{piece:x}");
        if i != 7 {
            out.push(':');
        }
    }
    out
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_forbidden_domain_byte(b: u8) -> bool {
    matches!(
        b,
        b'#' | b'%' | b'/' | b':' | b'<' | b'>' | b'?' | b'@' | b'[' | b'\\' | b']' | b'^' | b'|'
    )
}

/// WHATWG URL §3.5.3 `ends in a number` check on a lowercased ASCII domain.
fn ends_in_a_number(domain: &str) -> bool {
    let mut parts: Vec<&str> = domain.split('.').collect();
    if parts.last() == Some(&"") {
        if parts.len() == 1 {
            return false;
        }
        parts.pop();
    }
    let Some(&last) = parts.last() else {
        return false;
    };
    if !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    last.strip_prefix("0x")
        .is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn parse_whatwg_ipv4_number(part: &str) -> Option<u64> {
    if part.is_empty() {
        return None;
    }
    if let Some(hex) = part.strip_prefix("0x") {
        if hex.is_empty() {
            return Some(0);
        }
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        return u64::from_str_radix(hex, 16).ok();
    }
    if part.len() >= 2 && part.starts_with('0') {
        let oct = &part[1..];
        if !oct.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
            return None;
        }
        return u64::from_str_radix(oct, 8).ok();
    }
    if !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse::<u64>().ok()
}

/// WHATWG URL §3.5.2 IPv4 parser (supports shorthand, octal, hex, decimal integer, single trailing dot).
fn parse_whatwg_ipv4(input: &str) -> Option<String> {
    let mut parts: Vec<&str> = input.split('.').collect();
    if parts.last() == Some(&"") {
        if parts.len() > 1 {
            parts.pop();
        } else {
            return None;
        }
    }
    if parts.len() > 4 {
        return None;
    }
    let mut numbers = Vec::with_capacity(parts.len());
    for part in parts {
        numbers.push(parse_whatwg_ipv4_number(part)?);
    }
    let n = numbers.len();
    let last = numbers.pop()?;
    let limit = 1u64 << (8 * (5 - n));
    if last >= limit {
        return None;
    }
    let mut ipv4 = last;
    for (i, item) in numbers.into_iter().enumerate() {
        if item > 255 {
            return None;
        }
        ipv4 += item << (8 * (3 - i));
    }
    Some(Ipv4Addr::from(ipv4 as u32).to_string())
}

/// Canonicalizes a non-bracketed ASCII host per WHATWG URL §3.5 (fail-closed on non-ASCII).
fn canonicalize_domain_or_ipv4(raw_host: &str) -> Option<String> {
    if raw_host.is_empty() {
        return None;
    }
    let bytes = raw_host.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            i += 3;
            (hi << 4) | lo
        } else {
            let b = bytes[i];
            i += 1;
            b
        };
        if !(0x21..=0x7E).contains(&b) || is_forbidden_domain_byte(b) {
            return None;
        }
        out.push(b.to_ascii_lowercase());
    }
    if out.is_empty() {
        return None;
    }
    let domain = String::from_utf8(out).ok()?;
    if ends_in_a_number(&domain) {
        parse_whatwg_ipv4(&domain)
    } else {
        Some(domain)
    }
}

fn parse_port(port_str: &str) -> Option<u16> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let parsed: u16 = port_str.parse().ok()?;
    (parsed != 0).then_some(parsed)
}

/// Parses and canonicalizes an HTTP(S) `host[:port]` authority (such as a `Host` header).
pub fn parse_http_authority(raw: &str, default_port: u16) -> Option<(String, u16)> {
    let authority = raw.trim();
    if authority.is_empty()
        || authority.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || authority.contains(['/', '?', '#', '@', '\\'])
    {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (host_inner, after) = rest.split_once(']')?;
        let addr: Ipv6Addr = host_inner.parse().ok()?;
        let port = if after.is_empty() {
            default_port
        } else {
            let port_str = after.strip_prefix(':')?;
            parse_port(port_str)?
        };
        return Some((format!("[{}]", format_whatwg_ipv6(addr)), port));
    }

    let (host, port) = match authority.split_once(':') {
        Some((h, port_str)) => {
            if port_str.contains(':') {
                return None;
            }
            (h, parse_port(port_str)?)
        }
        None => (authority, default_port),
    };
    let canonical_host = canonicalize_domain_or_ipv4(host)?;
    Some((canonical_host, port))
}

/// Strictly parses and canonicalizes a bare `http(s)://host[:port]` origin (no trailing slash).
pub fn parse_http_origin(raw: &str) -> Option<CanonicalOrigin> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return None;
    }
    let (scheme_raw, authority) = trimmed.split_once("://")?;
    if authority.is_empty() || authority.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let scheme = scheme_raw.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let (host, port) = parse_http_authority(authority, default_port)?;
    Some(CanonicalOrigin { scheme, host, port })
}

/// Parses and canonicalizes a configured HTTP(S) origin, allowing at most one trailing `/`.
pub fn parse_http_origin_config(raw: &str) -> Option<CanonicalOrigin> {
    let trimmed = raw.trim();
    let without_slash = trimmed.strip_suffix('/').unwrap_or(trimmed);
    parse_http_origin(without_slash)
}

/// Returns the browser-canonical `scheme://host[:port]` string for a configured HTTP(S) origin.
pub fn canonical_http_origin(raw: &str) -> Option<String> {
    parse_http_origin_config(raw).map(|o| o.to_origin_string())
}

/// True when two HTTP(S) origin strings represent the same browser origin after canonicalization.
pub fn origins_equivalent(a: &str, b: &str) -> bool {
    match (parse_http_origin_config(a), parse_http_origin_config(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// Effective port of an HTTP(S) origin (default ports applied), if it parses.
pub fn origin_port(raw: &str) -> Option<u16> {
    parse_http_origin_config(raw).map(|o| o.port)
}

/// `Host` header allowlist (SEC-2 DNS-rebinding defense). Entries are exact hosts/IPs
/// (ports ignored) or `*.suffix` wildcards such as `*.ts.net`.
#[derive(Clone, Debug, Default)]
pub struct HostAllowlist {
    exact: Vec<String>,
    suffixes: Vec<String>,
}

impl HostAllowlist {
    /// Builds an allowlist from raw entries; invalid entries are returned in the error list.
    pub fn new<I, S>(entries: I) -> (Self, Vec<String>)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut out = Self::default();
        let mut invalid = Vec::new();
        for raw in entries {
            let raw = raw.as_ref().trim();
            if raw.is_empty() {
                continue;
            }
            if !out.add(raw) {
                invalid.push(raw.to_string());
            }
        }
        (out, invalid)
    }

    /// Adds one entry; `false` if it doesn't parse.
    pub fn add(&mut self, raw: &str) -> bool {
        let raw = raw.trim();
        if let Some(suffix) = raw.strip_prefix("*.") {
            let Some((host, _)) = parse_http_authority(suffix, 80) else {
                return false;
            };
            if host.starts_with('[') || host.is_empty() {
                return false;
            }
            let entry = format!(".{host}");
            if !self.suffixes.contains(&entry) {
                self.suffixes.push(entry);
            }
            return true;
        }
        // Accept bare hosts, `host:port`, and full origins (`https://host`).
        let host = parse_http_origin_config(raw)
            .map(|o| o.host)
            .or_else(|| parse_http_authority(raw, 80).map(|(h, _)| h))
            .or_else(|| {
                raw.parse::<Ipv6Addr>()
                    .ok()
                    .map(|a| format!("[{}]", format_whatwg_ipv6(a)))
            });
        match host {
            Some(h) => {
                if !self.exact.contains(&h) {
                    self.exact.push(h);
                }
                true
            }
            None => false,
        }
    }

    /// True when the raw `Host` header value names an allowed host.
    pub fn allows(&self, host_header: &str) -> bool {
        let Some((host, _)) = parse_http_authority(host_header, 80) else {
            return false;
        };
        let host = host.strip_suffix('.').map(str::to_string).unwrap_or(host);
        self.exact.iter().any(|h| *h == host)
            || self
                .suffixes
                .iter()
                .any(|s| host.len() > s.len() && host.ends_with(s.as_str()))
    }

    pub fn entries(&self) -> Vec<String> {
        self.exact
            .iter()
            .cloned()
            .chain(self.suffixes.iter().map(|s| format!("*{s}")))
            .collect()
    }
}

/// True for loopback host names / addresses (`localhost`, `127.0.0.0/8`, `[::1]`).
pub fn is_loopback_host(host_header: &str) -> bool {
    let Some((host, _)) = parse_http_authority(host_header, 80) else {
        return false;
    };
    if host == "localhost" || host == "[::1]" {
        return true;
    }
    host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
}

/// Proxy forwarding headers whose presence marks a request as remote (SEC-1).
const FORWARDING_HEADERS: &[&str] = &["forwarded", "x-forwarded-for", "x-forwarded-host"];

/// True when a request did not come straight from a loopback client: non-loopback `Host`, a
/// missing `Host`, or any proxy forwarding header.
pub fn request_looks_remote(headers: &axum::http::HeaderMap) -> bool {
    if FORWARDING_HEADERS.iter().any(|h| headers.contains_key(*h)) {
        return true;
    }
    match headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
        Some(h) => !is_loopback_host(h),
        None => true,
    }
}

/// `axum::middleware::from_fn_with_state` layer rejecting missing, duplicated or
/// non-allowlisted `Host` headers with `403` before any handler runs (SEC-2).
pub async fn enforce_allowed_host(
    axum::extract::State(allow): axum::extract::State<std::sync::Arc<HostAllowlist>>,
    req: Request,
    next: Next,
) -> Response {
    let mut vals = req.headers().get_all(header::HOST).iter();
    let ok = match (vals.next(), vals.next()) {
        (Some(v), None) => v.to_str().is_ok_and(|h| allow.allows(h)),
        _ => false,
    };
    if !ok {
        return (axum::http::StatusCode::FORBIDDEN, "host not allowed").into_response();
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workbench_csp_is_strict_and_has_no_eval() {
        assert!(!WORKBENCH_CSP.contains("unsafe-eval"));
        assert!(!WORKBENCH_CSP.contains("script-src 'self' 'unsafe-inline'"));
        for directive in [
            "default-src 'self'",
            "script-src 'self'",
            "object-src 'none'",
            "base-uri 'self'",
            "frame-ancestors 'none'",
        ] {
            assert!(WORKBENCH_CSP.contains(directive), "{directive}");
        }
        assert!(HeaderValue::from_str(WORKBENCH_CSP).is_ok());
    }

    #[test]
    fn preview_paths_are_recognized() {
        for p in ["/preview", "/preview/", "/preview/p/t/web/", "/PREVIEW/x", "//preview/x"] {
            assert!(is_preview_path(p), "{p}");
        }
        for p in ["/", "/api/health", "/previews", "/assets/preview.js"] {
            assert!(!is_preview_path(p), "{p}");
        }
    }

    #[test]
    fn canonicalizes_ipv6_ipv4_and_domain_origins_like_browsers() {
        // Expanded and compressed IPv6 + IPv4-mapped IPv6
        assert_eq!(
            canonical_http_origin("http://[0:0:0:0:0:0:0:1]:9443").as_deref(),
            Some("http://[::1]:9443")
        );
        assert!(origins_equivalent(
            "http://[0:0:0:0:0:0:0:1]:9443",
            "http://[::1]:9443"
        ));
        assert_eq!(
            canonical_http_origin("http://[0:0:0:0:0:0:0:0]").as_deref(),
            Some("http://[::]")
        );
        assert_eq!(
            canonical_http_origin("http://[1:0:0:0:0:0:0:0]").as_deref(),
            Some("http://[1::]")
        );
        assert_eq!(
            canonical_http_origin("http://[::1:2:3:4:5:6:7]").as_deref(),
            Some("http://[0:1:2:3:4:5:6:7]")
        );
        assert_eq!(
            canonical_http_origin("http://[2001:0db8:0:0:1:0:0:1]:9443").as_deref(),
            Some("http://[2001:db8::1:0:0:1]:9443")
        );
        assert_eq!(
            canonical_http_origin("http://[::ffff:127.0.0.1]:9443").as_deref(),
            Some("http://[::ffff:7f00:1]:9443")
        );
        assert!(origins_equivalent(
            "http://[::ffff:127.0.0.1]:9443",
            "http://[0:0:0:0:0:ffff:7f00:0001]:9443"
        ));

        // IPv4 shorthand, octal, hex, decimal integer, trailing dot, percent-encoded digits
        for alias in [
            "http://127.1:9443",
            "http://0177.0.0.1:9443",
            "http://0x7f000001:9443",
            "http://2130706433:9443",
            "http://127.0.0.1.:9443",
            "http://%31%32%37.%31:9443",
            "http://127.0x0.0.1:9443",
        ] {
            assert_eq!(
                canonical_http_origin(alias).as_deref(),
                Some("http://127.0.0.1:9443"),
                "{alias}"
            );
            assert!(origins_equivalent(alias, "http://127.0.0.1:9443"), "{alias}");
        }
        assert_eq!(
            canonical_http_origin("http://0x").as_deref(),
            Some("http://0.0.0.0")
        );
        assert_eq!(
            canonical_http_origin("http://127.65535:9443").as_deref(),
            Some("http://127.0.255.255:9443")
        );

        // Domains and default/leading-zero ports
        assert_eq!(
            canonical_http_origin("http://%65xample.com:0080").as_deref(),
            Some("http://example.com")
        );
        assert_eq!(
            canonical_http_origin("HTTPS://Example.COM:443/").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            canonical_http_origin("http://[::1]:09443").as_deref(),
            Some("http://[::1]:9443")
        );
        assert!(!origins_equivalent(
            "http://example.com.:9443",
            "http://example.com:9443"
        ));

        // Strict origin header parsing vs config single-trailing-slash parsing
        assert!(parse_http_origin("https://example.com/").is_none());
        assert!(parse_http_origin_config("https://example.com/").is_some());
        assert!(parse_http_origin_config("https://example.com//").is_none());
    }

    #[test]
    fn invalid_and_non_ascii_origins_fail_closed() {
        for bad in [
            "",
            "null",
            "NULL",
            "ftp://example.com",
            "javascript:alert(1)",
            "http:// 127.0.0.1",
            "http://[not-ip]",
            "http://[127.0.0.1]",
            "http://[1:2:3:4:5:6:7::8]",
            "http://[fe80::1%eth0]",
            "http://127.0.0.256",
            "http://08",
            "http://09.0.0.1",
            "http://foo.123",
            "http://127..1",
            "http://0x100000000",
            "http://127.0.0.1.0",
            "http://127.16777216",
            "http://example%25.com",
            "http://example.com\\foo",
            "http://bücher.example",
            "http://b%c3%bccher.example",
            "http://127.0.0.1:0",
            "http://127.0.0.1:+80",
            "http://[::1]:",
            "http://127.0.0.1:80/",
            "http://127.0.0.1:80/path",
            "http://127.0.0.1:80?q=1",
            "http://user@127.0.0.1:80",
        ] {
            assert!(parse_http_origin(bad).is_none(), "expected reject: {bad}");
        }
        assert!(parse_http_origin_config("http://example.com//").is_none());
    }

    #[test]
    fn host_allowlist_matches_exact_and_wildcards() {
        let (allow, invalid) = HostAllowlist::new([
            "127.0.0.1",
            "localhost",
            "[::1]",
            "*.ts.net",
            "https://work.example.com:8443/",
            "box.lan:7420",
            "::1",
            "bad host",
        ]);
        assert_eq!(invalid, vec!["bad host".to_string()]);
        for ok in [
            "127.0.0.1:7420",
            "LOCALHOST",
            "[::1]:7420",
            "laptop.tail1234.ts.net",
            "laptop.tail1234.ts.net.",
            "work.example.com",
            "box.lan",
        ] {
            assert!(allow.allows(ok), "{ok}");
        }
        for bad in ["evil.com", "ts.net", "evilts.net", "127.0.0.2", "", "work.example.com.evil.com"] {
            assert!(!allow.allows(bad), "{bad}");
        }
    }

    #[test]
    fn remote_detection() {
        let mut h = axum::http::HeaderMap::new();
        assert!(request_looks_remote(&h));
        h.insert(header::HOST, HeaderValue::from_static("127.0.0.1:7420"));
        assert!(!request_looks_remote(&h));
        h.insert("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));
        assert!(request_looks_remote(&h));
        let mut h = axum::http::HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("laptop.ts.net"));
        assert!(request_looks_remote(&h));
    }
}
