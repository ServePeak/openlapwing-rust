//! Static asset & SPA fallback serving for the React 19 dashboard (`web/dist`).
//!
//! Mirrors `internal/server/server.go:461-525`:
//! - Never masks `/api/`, `/v1/`, `/v1beta/`, `/models`, `/chat/`, `/responses`,
//!   `/messages`, or `/mcp`.
//! - Restricted to loopback peers with an exact `Host` allowlist (DNS-rebinding
//!   protection), matching the admin guard.
//! - Prefers an on-disk `web/dist` (`LAPWING_WEB_DIST`, `./web/dist`, or
//!   `<exe_dir>/web/dist`) for dev/live-reload, then falls back to compiled-in
//!   assets when built with `--features embed-ui` (used by portable Linux and
//!   Windows builds).

use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};

use axum::extract::{ConnectInfo, Request};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};

#[cfg(feature = "embed-ui")]
include!(concat!(env!("OUT_DIR"), "/embedded_ui.rs"));

fn is_reserved_api_path(path: &str) -> bool {
    path == "/api"
        || path.starts_with("/api/")
        || path == "/v1"
        || path.starts_with("/v1/")
        || path == "/v1beta"
        || path.starts_with("/v1beta/")
        || path == "/models"
        || path.starts_with("/models/")
        || path == "/chat"
        || path.starts_with("/chat/")
        || path == "/responses"
        || path.starts_with("/responses/")
        || path == "/messages"
        || path.starts_with("/messages/")
        || path == "/mcp"
        || path.starts_with("/mcp/")
}

fn clean_rel_path(raw_path: &str) -> Option<String> {
    if raw_path.contains('\0') || raw_path.contains('\\') {
        return None;
    }
    let trimmed = raw_path.trim_start_matches('/');
    if trimmed.is_empty() {
        return Some("index.html".to_string());
    }
    let mut parts = Vec::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        Some("index.html".to_string())
    } else {
        Some(parts.join("/"))
    }
}

pub fn content_type_for(rel: &str) -> &'static str {
    match Path::new(rel)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("txt") => "text/plain; charset=utf-8",
        Some("map") => "application/json; charset=utf-8",
        Some("webmanifest") => "application/manifest+json; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn cache_control_for(rel: &str) -> &'static str {
    if rel == "index.html" {
        "no-cache"
    } else if rel.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=3600"
    }
}

fn build_asset_response(head_only: bool, rel: &str, mime: &'static str, data: Vec<u8>) -> Response {
    let mut resp = if head_only {
        (StatusCode::OK, ()).into_response()
    } else {
        (StatusCode::OK, data).into_response()
    };
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control_for(rel)),
    );
    resp
}

fn disk_dist_candidates() -> Vec<PathBuf> {
    let mut list = Vec::new();
    if let Ok(custom) = std::env::var("LAPWING_WEB_DIST") {
        let t = custom.trim();
        if !t.is_empty() {
            list.push(PathBuf::from(t));
        }
    }
    list.push(PathBuf::from("web").join("dist"));
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            list.push(dir.join("web").join("dist"));
        }
    }
    list
}

fn try_read_disk(rel: &str) -> Option<(&'static str, Vec<u8>, String)> {
    for dir in disk_dist_candidates() {
        if !dir.is_dir() {
            continue;
        }
        let target = dir.join(rel);
        if target.is_file() {
            if let Ok(data) = std::fs::read(&target) {
                return Some((content_type_for(rel), data, rel.to_string()));
            }
        }
        // Only fall back to SPA index.html for extensionless navigation routes
        // so missing .js/.css/.png files return real 404s.
        let looks_like_asset = Path::new(rel).extension().is_some();
        if !looks_like_asset {
            let idx = dir.join("index.html");
            if idx.is_file() {
                if let Ok(data) = std::fs::read(&idx) {
                    return Some(("text/html; charset=utf-8", data, "index.html".to_string()));
                }
            }
        }
    }
    None
}

#[cfg(feature = "embed-ui")]
fn try_read_embedded(rel: &str) -> Option<(&'static str, Vec<u8>, String)> {
    if let Ok(idx) = EMBEDDED_UI_FILES.binary_search_by_key(&rel, |&(k, _, _)| k) {
        let (_, mime, bytes) = EMBEDDED_UI_FILES[idx];
        return Some((mime, bytes.to_vec(), rel.to_string()));
    }
    let looks_like_asset = Path::new(rel).extension().is_some();
    if !looks_like_asset {
        if let Ok(idx) = EMBEDDED_UI_FILES.binary_search_by_key(&"index.html", |&(k, _, _)| k) {
            let (_, mime, bytes) = EMBEDDED_UI_FILES[idx];
            return Some((mime, bytes.to_vec(), "index.html".to_string()));
        }
    }
    None
}

#[cfg(not(feature = "embed-ui"))]
fn try_read_embedded(_rel: &str) -> Option<(&'static str, Vec<u8>, String)> {
    None
}

/// Returns `true` when this binary has compiled-in dashboard assets.
pub fn has_embedded_ui() -> bool {
    cfg!(feature = "embed-ui")
}

/// Returns `true` when either compiled-in or on-disk `web/dist` assets exist.
pub fn has_web_ui() -> bool {
    if has_embedded_ui() {
        return true;
    }
    disk_dist_candidates()
        .iter()
        .any(|d| d.join("index.html").is_file())
}

/// Attempt to serve a static asset or SPA `index.html` for a non-API request.
/// Returns `None` when the path is reserved for API/proxy endpoints or no UI
/// assets are present.
pub fn try_serve(req: &Request, port: u16) -> Option<Response> {
    let method = req.method();
    if method != Method::GET && method != Method::HEAD {
        return None;
    }
    let path = req.uri().path();
    if is_reserved_api_path(path) {
        return None;
    }
    let rel = clean_rel_path(path)?;

    let (mime, data, served_rel) = try_read_disk(&rel).or_else(|| try_read_embedded(&rel))?;

    // Apply the same localhost + exact Host DNS-rebinding guard as admin routes.
    let peer_ok = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip().is_loopback())
        .unwrap_or(false);
    if !peer_ok {
        return Some(crate::api::json_error(
            403,
            "dashboard and admin API are restricted to localhost",
        ));
    }
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !crate::guard::is_exact_allowed_host(host, port) {
        return Some(crate::api::json_error(
            403,
            "forbidden host header (DNS rebinding protection)",
        ));
    }

    Some(build_asset_response(method == Method::HEAD, &served_rel, mime, data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_rel_path_blocks_traversal() {
        assert_eq!(clean_rel_path("/"), Some("index.html".to_string()));
        assert_eq!(clean_rel_path(""), Some("index.html".to_string()));
        assert_eq!(clean_rel_path("/assets/app.js"), Some("assets/app.js".to_string()));
        assert_eq!(clean_rel_path("/../etc/passwd"), None);
        assert_eq!(clean_rel_path("/assets/../../secret"), None);
        assert_eq!(clean_rel_path("/a\\b"), None);
    }

    #[test]
    fn reserved_api_paths_never_masked() {
        assert!(is_reserved_api_path("/api/health"));
        assert!(is_reserved_api_path("/api/missing"));
        assert!(is_reserved_api_path("/v1/chat/completions"));
        assert!(is_reserved_api_path("/v1beta/models"));
        assert!(is_reserved_api_path("/mcp/hub"));
        assert!(!is_reserved_api_path("/"));
        assert!(!is_reserved_api_path("/models-page"));
        assert!(!is_reserved_api_path("/assets/index.js"));
        assert!(!is_reserved_api_path("/settings"));
    }
}
