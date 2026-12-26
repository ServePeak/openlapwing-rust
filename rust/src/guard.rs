//! Admin-API security guards.
//!
//! Go reference behavior (`internal/server/server.go`):
//! - Loopback peer restriction for dashboard/admin routes: `isLocalRequest`
//!   (server.go:2276) + outer middleware (server.go:547) -> 403
//!   "dashboard and admin API are restricted to localhost".
//! - DNS-rebinding `Host` check (server.go:592-596) -> 403
//!   "forbidden host header (DNS rebinding protection)".
//!   Go `isAllowedHostHeader` (server.go:215) is name-based (any loopback IP,
//!   `example.com`, any/no port). This module enforces the
//!   stricter exact-match allowlist, so Rust uses exact string match on
//!   `127.0.0.1:<port>` / `localhost:<port>` / `[::1]:<port>` instead
//!   (documented deviation; a Go-mirror helper is kept only for the
//!   internal Origin comparison, below).
//! - Origin guard (server.go:558-582, `isAllowedAdminOrigin` :239): applied
//!   when an `Origin` header is present, for every method. Rust mirrors it.
//! - GET /api/config from loopback needs NO token in Go (handleAPIConfig GET
//!   has no `authenticate()` call; only the outer peer/host/origin guards).
//!   Rust keeps that: a loopback peer with an exact-match Host (and browsers
//!   passing the Origin guard) may read admin endpoints without a token.
//!   The per-boot token is an *additional* credential for non-browser
//!   clients (OpenLapwingUI): presenting a valid `X-Lapwing-Token` suffices
//!   without the loopback/Host checks, but the browser write guard
//!   (Origin + Sec-Fetch-Site) still applies. Presenting an *invalid*
//!   token is a hard 403 (credentials were offered and rejected).
//! - Sec-Fetch-Site: Go does not consult it; DESIGN/task require it for
//!   write methods, so Rust rejects `Sec-Fetch-Site: cross-site` writes
//!   (stricter than Go; documented in GOAL_CHECKLIST.md).

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;

use rand::{rngs::OsRng, RngCore};

/// Generate a fresh 256-bit per-boot admin token (hex, 64 chars).
pub fn generate_admin_token() -> String {
    let mut buf = [0u8; 32];
    OsRng.fill_bytes(&mut buf);
    let mut out = String::with_capacity(64);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Write `token` to `path` with mode 0600 (created or truncated; a
/// pre-existing file is re-tightened to 0600). Overwritten every boot.
pub fn write_admin_token(path: &Path, token: &str) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        use std::io::Write;
        f.write_all(token.as_bytes())?;
        f.write_all(b"\n")?;
        let _ = crate::paths::chmod_0600(path);
        Ok(())
    }
    #[cfg(not(unix))]
    {
        use std::io::Write;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)?;
        f.write_all(token.as_bytes())?;
        f.write_all(b"\n")?;
        Ok(())
    }
}

/// Constant-time equality (lengths are folded into the accumulator).
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u32;
    // Iterate over the longer input; missing bytes read as 0.
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = if i < a.len() { a[i] } else { 0 };
        let y = if i < b.len() { b[i] } else { 0 };
        diff |= (x ^ y) as u32;
    }
    diff == 0
}

/// Exact-match Host allowlist for admin routes (DESIGN §3.4):
/// `127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>` (hostname
/// case-insensitive, port must be the canonical decimal listen port).
pub fn is_exact_allowed_host(host_header: &str, port: u16) -> bool {
    let h = host_header.trim().to_lowercase();
    h == format!("127.0.0.1:{port}")
        || h == format!("localhost:{port}")
        || h == format!("[::1]:{port}")
}

/// Go `net.SplitHostPort`-shaped split for host headers (best effort):
/// `[v6]:port` -> (`v6`, `port`); single-colon `host:port`; otherwise the
/// whole string is the host with no port. Mirrors the cases Go's
/// `isAllowedHostHeader` depends on.
fn split_host_port_go(host_header: &str) -> (String, Option<String>) {
    let h = host_header.trim();
    if let Some(rest) = h.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let host = &rest[..end];
            let after = &rest[end + 1..];
            if let Some(port) = after.strip_prefix(':') {
                return (host.to_string(), Some(port.to_string()));
            }
            return (h.to_string(), None);
        }
        return (h.to_string(), None);
    }
    let colons = h.matches(':').count();
    if colons == 1 {
        let (host, port) = h.split_once(':').unwrap();
        (host.to_string(), Some(port.to_string()))
    } else {
        (h.to_string(), None)
    }
}

fn trim_brackets_lower(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .trim_matches(|c| c == '[' || c == ']')
        .to_string()
}

/// Go-mirror of `isAllowedHostHeader` (server.go:215), used only inside the
/// Origin comparison where Go itself calls it. NOT used for the outer
/// admin Host check (exact-match above is stricter).
pub fn is_go_allowed_host_header(host_header: &str, allow_lan: bool) -> bool {
    if host_header.is_empty() {
        return true;
    }
    let (raw_host, _) = split_host_port_go(host_header);
    let host = trim_brackets_lower(&raw_host);
    if host == "127.0.0.1" || host == "localhost" || host == "::1" || host == "example.com" {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if ip.is_loopback() {
            return true;
        }
        if allow_lan && ip_is_private(ip) {
            return true;
        }
    }
    false
}

fn ip_is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => {
            // fc00::/7 unique-local, mirroring Go `IP.IsPrivate`.
            let seg = v6.segments()[0];
            (seg & 0xfe00) == 0xfc00
        }
    }
}

/// Go `isLoopback` (server.go:621) applied to a host[:port] string.
pub fn is_loopback_host_str(s: &str) -> bool {
    let (raw_host, _) = split_host_port_go(s);
    let host = trim_brackets_lower(&raw_host).trim_end_matches('.').to_string();
    if host == "localhost" || host.ends_with(".localhost") || host == "127.0.0.1" || host == "::1" {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => false,
    }
}

/// Parse an Origin header into (lowercased host[:port], port string).
/// Only http/https origins yield a host (Go `isAllowedAdminOrigin`).
fn parse_origin(origin: &str) -> Option<(String, String, String)> {
    let lower = origin.trim().to_lowercase();
    let (scheme, rest) = lower.split_once("://")?;
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let hostport = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if hostport.is_empty() {
        return None;
    }
    let (_, port) = split_host_port_go(&hostport);
    Some((hostport, String::new(), port.unwrap_or_default()))
}

/// Go `isAllowedAdminOrigin` (server.go:239) mirror (allowLAN=false path,
/// plus the Go host helper). Empty Origin => allowed (non-browser client).
pub fn is_allowed_admin_origin(origin: &str, host_header: &str) -> bool {
    if origin.trim().is_empty() {
        return true;
    }
    let lower = origin.trim().to_lowercase();
    if lower == "null" {
        return false;
    }
    if lower.starts_with("wails://") || lower.starts_with("app://") {
        return true;
    }
    let Some((origin_host, _, origin_port)) = parse_origin(&lower) else {
        return false;
    };
    let host_lower = host_header.trim().to_lowercase();
    if !host_lower.is_empty() {
        if !is_go_allowed_host_header(host_header, false) {
            return false;
        }
        if origin_host == host_lower {
            return true;
        }
        let (_, host_port) = split_host_port_go(&host_lower);
        if let Some(host_port) = host_port {
            if !origin_port.is_empty()
                && origin_port == host_port
                && is_loopback_host_str(&origin_host)
                && is_loopback_host_str(&host_lower)
            {
                return true;
            }
        }
        return false;
    }
    false
}

/// Go `isAllowedProxyOrigin` (server.go:274) mirror for catalog/proxy paths.
pub fn is_allowed_proxy_origin(origin: &str, host_header: &str) -> bool {
    if is_allowed_admin_origin(origin, host_header) {
        return true;
    }
    let lower = origin.trim().to_lowercase();
    lower.starts_with("http://127.0.0.1:")
        || lower == "http://127.0.0.1"
        || lower.starts_with("http://localhost:")
        || lower == "http://localhost"
        || lower.starts_with("http://[::1]:")
        || lower == "http://[::1]"
}

/// Browser write guard: Origin (all methods, Go parity) + Sec-Fetch-Site
/// (write methods only, DESIGN/task). Returns Err(message) to echo in the
/// Go-style `{"error": message}` body with status 403.
pub fn check_admin_browser_guard(
    method: &str,
    origin: Option<&str>,
    sec_fetch_site: Option<&str>,
    host_header: &str,
) -> Result<(), &'static str> {
    if let Some(origin) = origin {
        if !origin.trim().is_empty() && !is_allowed_admin_origin(origin, host_header) {
            return Err("forbidden cross-origin admin request");
        }
    }
    let m = method.trim().to_ascii_uppercase();
    if m != "GET" && m != "HEAD" && m != "OPTIONS" {
        if let Some(site) = sec_fetch_site {
            if site.trim().eq_ignore_ascii_case("cross-site") {
                return Err("forbidden cross-origin admin request");
            }
        }
    }
    Ok(())
}

/// Inputs for the admin check, kept header-map-free for unit testing.
pub struct AdminRequest<'a> {
    pub method: &'a str,
    pub host: Option<&'a str>,
    pub origin: Option<&'a str>,
    pub sec_fetch_site: Option<&'a str>,
    pub lapwing_token: Option<&'a str>,
    pub peer: SocketAddr,
}

/// Full admin-route decision. Err carries (status, Go-style message).
pub fn check_admin_request(
    req: &AdminRequest<'_>,
    port: u16,
    admin_token: &str,
) -> Result<(), (u16, &'static str)> {
    let host = req.host.unwrap_or("");
    // A presented-but-invalid token is a hard failure (403), even from
    // loopback: credentials were offered and rejected.
    if let Some(tok) = req.lapwing_token {
        if !constant_time_eq(tok.trim(), admin_token) {
            return Err((403, "invalid admin token"));
        }
        // Valid token: suffices without loopback/Host checks, but the
        // browser write guard still applies.
        check_admin_browser_guard(req.method, req.origin, req.sec_fetch_site, host)
            .map_err(|e| (403, e))?;
        return Ok(());
    }
    if !req.peer.ip().is_loopback() {
        return Err((403, "dashboard and admin API are restricted to localhost"));
    }
    if !is_exact_allowed_host(host, port) {
        return Err((403, "forbidden host header (DNS rebinding protection)"));
    }
    check_admin_browser_guard(req.method, req.origin, req.sec_fetch_site, host)
        .map_err(|e| (403, e))?;
    Ok(())
}

/// Token check helper for catalog/proxy paths (valid token also satisfies
/// master-key auth there; see api.rs).
pub fn lapwing_token_valid(presented: Option<&str>, admin_token: &str) -> bool {
    match presented {
        Some(t) => constant_time_eq(t.trim(), admin_token),
        None => false,
    }
}

/// Go `authenticate()` (server.go:708) mirror for catalog endpoints:
/// empty master key allows loopback callers only; otherwise Bearer /
/// x-api-key / x-goog-api-key / ?key= must equal the master key.
pub fn master_key_allows(
    master_key: &str,
    peer_is_loopback: bool,
    authorization: Option<&str>,
    x_api_key: Option<&str>,
    x_goog_api_key: Option<&str>,
    query_key: Option<&str>,
) -> bool {
    if master_key.is_empty() {
        return peer_is_loopback;
    }
    if let Some(auth) = authorization {
        if let Some(bearer) = auth.strip_prefix("Bearer ") {
            if bearer == master_key {
                return true;
            }
        }
    }
    if x_api_key == Some(master_key) || x_goog_api_key == Some(master_key) {
        return true;
    }
    if query_key == Some(master_key) {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    fn peer(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn exact_host_allowlist() {
        for ok in ["127.0.0.1:18499", "localhost:18499", "[::1]:18499", "LOCALHOST:18499"] {
            assert!(is_exact_allowed_host(ok, 18499), "{ok}");
        }
        for bad in [
            "localhost.evil.example:18499",
            "0.0.0.0:18499",
            "evil.localhost:18499",
            "127.0.0.1@evil:18499",
            "127.0.0.1@evil",
            "example.com:18499",
            "127.0.0.2:18499",
            "127.0.0.1:9999",
            "127.0.0.1",
            "localhost",
            "",
            "127.0.0.1:18499.evil.example",
            "localhost.:18499",
        ] {
            assert!(!is_exact_allowed_host(bad, 18499), "{bad}");
        }
    }

    #[test]
    fn admin_request_decisions() {
        let tok = generate_admin_token();
        assert_eq!(tok.len(), 64);
        let base = |host: &'static str, token: Option<&'static str>| AdminRequest {
            method: "GET",
            host: Some(host),
            origin: None,
            sec_fetch_site: None,
            lapwing_token: token,
            peer: peer("127.0.0.1:54321"),
        };
        // Loopback + exact host, no token (Go dashboard behavior).
        assert!(check_admin_request(&base("127.0.0.1:18499", None), 18499, &tok).is_ok());
        // DNS-rebinding hosts.
        for evil in ["localhost.evil.example:18499", "0.0.0.0:18499", "evil.localhost:18499"] {
            let err = check_admin_request(&base(evil, None), 18499, &tok).unwrap_err();
            assert_eq!(err.0, 403, "{evil}");
            assert!(err.1.contains("forbidden host"), "{evil}: {err:?}");
        }
        // Wrong token -> 403 even with a good host.
        let err = check_admin_request(&base("127.0.0.1:18499", Some("deadbeef")), 18499, &tok).unwrap_err();
        assert_eq!(err.0, 403);
        // Non-loopback peer without token -> localhost restriction.
        let mut remote = base("127.0.0.1:18499", None);
        remote.peer = peer("192.168.1.9:54321");
        let err = check_admin_request(&remote, 18499, &tok).unwrap_err();
        assert_eq!(err.0, 403);
        assert!(err.1.contains("restricted to localhost"), "{err:?}");

        // Valid token bypasses host/peer, but not the write guard.
        let good = AdminRequest {
            method: "POST",
            host: Some("whatever.internal:1234"),
            origin: Some("https://evil.example.com"),
            sec_fetch_site: None,
            lapwing_token: Some(Box::leak(tok.clone().into_boxed_str()) as &str),
            peer: peer("10.0.0.9:54321"),
        };
        let err = check_admin_request(&good, 18499, &tok).unwrap_err();
        assert_eq!(err.0, 403, "evil origin must fail even with token");
        let mut cross = AdminRequest { origin: None, sec_fetch_site: Some("cross-site"), ..good };
        cross.lapwing_token = good.lapwing_token;
        let err = check_admin_request(&cross, 18499, &tok).unwrap_err();
        assert_eq!(err.0, 403, "cross-site write must fail even with token");
        let mut ok_req = AdminRequest { origin: None, sec_fetch_site: Some("same-origin"), ..good };
        ok_req.lapwing_token = good.lapwing_token;
        assert!(check_admin_request(&ok_req, 18499, &tok).is_ok());
    }

    #[test]
    fn origin_rules_mirror_go() {
        // Admin: same-host origin allowed, cross-port dev origin rejected.
        assert!(is_allowed_admin_origin("http://127.0.0.1:18499", "127.0.0.1:18499"));
        assert!(is_allowed_admin_origin("http://localhost:18499", "127.0.0.1:18499"));
        assert!(!is_allowed_admin_origin("http://localhost:5173", "127.0.0.1:18499"));
        assert!(!is_allowed_admin_origin("https://evil.example.com", "127.0.0.1:18499"));
        assert!(!is_allowed_admin_origin("null", "127.0.0.1:18499"));
        assert!(is_allowed_admin_origin("app://dashboard", "127.0.0.1:18499"));
        assert!(is_allowed_admin_origin("wails://wails.localhost", "127.0.0.1:18499"));
        assert!(is_allowed_admin_origin("", "127.0.0.1:18499"));
        // Proxy: local dev origins allowed.
        assert!(is_allowed_proxy_origin("http://localhost:5173", "127.0.0.1:18499"));
        assert!(is_allowed_proxy_origin("http://127.0.0.1:5173", "127.0.0.1:18499"));
        assert!(!is_allowed_proxy_origin("https://evil.example.com", "127.0.0.1:18499"));
        assert!(!is_allowed_proxy_origin("null", "127.0.0.1:18499"));
    }

    #[test]
    fn token_file_mode_and_master_auth() {
        // Constant-time compare basics.
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "abcd"));
        assert!(!constant_time_eq("", "x"));

        // Master-key auth mirror (empty key => loopback only).
        assert!(master_key_allows("", true, None, None, None, None));
        assert!(!master_key_allows("", false, None, None, None, None));
        assert!(master_key_allows("sekrit", false, Some("Bearer sekrit"), None, None, None));
        assert!(master_key_allows("sekrit", false, None, Some("sekrit"), None, None));
        assert!(master_key_allows("sekrit", false, None, None, Some("sekrit"), None));
        assert!(master_key_allows("sekrit", false, None, None, None, Some("sekrit")));
        assert!(!master_key_allows("sekrit", true, Some("Bearer nope"), None, None, None));
    }

    #[test]
    fn token_written_0600_in_tmp() {
        let dir = std::env::temp_dir().join(format!("lapwingd-token-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("admin.token");
        // Pre-create with loose mode: writer must tighten to 0600 + overwrite.
        std::fs::write(&path, "stale").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        write_admin_token(&path, "abc123").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), "abc123");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
