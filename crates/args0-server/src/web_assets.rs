use axum::body::Body;
use axum::http::{header, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};

mod generated {
    include!(concat!(env!("OUT_DIR"), "/embedded_web.rs"));
}

/// Returns true when the compiled binary embeds a built `web/dist/index.html`.
pub fn has_embedded_web() -> bool {
    generated::get("index.html").is_some()
}

/// Number of embedded frontend files bundled at compile time.
pub fn embedded_file_count() -> usize {
    generated::FILE_COUNT
}

/// Maps a relative web asset path to its HTTP Content-Type header value.
pub fn mime_for_path(path: &str) -> &'static str {
    let ext = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase());

    match ext.as_deref() {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("webmanifest") => "application/manifest+json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("wasm") => "application/wasm",
        Some("txt" | "map") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Returns Cache-Control header value: immutable for Vite hashed assets, no-cache for app shell/SW.
pub fn cache_control_for_path(path: &str) -> &'static str {
    if path.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    }
}

fn asset_response(is_head: bool, path: &str, bytes: &'static [u8]) -> Response {
    let body = if is_head {
        Body::empty()
    } else {
        Body::from(bytes)
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime_for_path(path))
        .header(header::CACHE_CONTROL, cache_control_for_path(path))
        .header(header::CONTENT_LENGTH, bytes.len().to_string())
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Axum fallback handler serving embedded `web/dist` assets and SPA routes.
pub async fn serve_embedded(method: Method, uri: Uri) -> Response {
    let is_head = match method {
        Method::GET => false,
        Method::HEAD => true,
        _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
    };

    let raw = uri.path().trim_start_matches('/');
    if raw == "api"
        || raw.starts_with("api/")
        || raw == "ws"
        || raw.starts_with("ws/")
        || args0_server::http_security::is_preview_path(raw)
    {
        return StatusCode::NOT_FOUND.into_response();
    }

    let target = if raw.is_empty() { "index.html" } else { raw };
    if let Some(bytes) = generated::get(target) {
        return asset_response(is_head, target, bytes);
    }

    let looks_like_static_file = !target.starts_with("p/")
        && (target.starts_with("assets/")
            || target
                .rsplit('/')
                .next()
                .is_some_and(|segment| segment.contains('.')));
    if looks_like_static_file {
        return StatusCode::NOT_FOUND.into_response();
    }

    if let Some(index) = generated::get("index.html") {
        return asset_response(is_head, "index.html", index);
    }

    StatusCode::NOT_FOUND.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_types_cover_pwa_and_assets() {
        assert_eq!(mime_for_path("index.html"), "text/html; charset=utf-8");
        assert_eq!(
            mime_for_path("assets/index-Abc.js"),
            "application/javascript; charset=utf-8"
        );
        assert_eq!(mime_for_path("assets/style.CSS"), "text/css; charset=utf-8");
        assert_eq!(
            mime_for_path("manifest.webmanifest"),
            "application/manifest+json; charset=utf-8"
        );
        assert_eq!(mime_for_path("icon.svg"), "image/svg+xml");
        assert_eq!(mime_for_path("favicon.ico"), "image/x-icon");
        assert_eq!(mime_for_path("KaTeX_Main-Regular.woff2"), "font/woff2");
        assert_eq!(mime_for_path("KaTeX_Main-Regular.ttf"), "font/ttf");
        assert_eq!(mime_for_path("unknown.bin"), "application/octet-stream");
    }

    #[test]
    fn cache_control_distinguishes_hashed_assets_and_shell() {
        assert_eq!(
            cache_control_for_path("assets/index-123.js"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(cache_control_for_path("index.html"), "no-cache");
        assert_eq!(cache_control_for_path("sw.js"), "no-cache");
        assert_eq!(cache_control_for_path("manifest.webmanifest"), "no-cache");
    }
}
