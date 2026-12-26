//! Single shared upstream HTTP client + `ListenOrReclaim` porting
//! `internal/gateway/reclaim.go`:
//! try bind 127.0.0.1:port; if occupied, probe `/api/health` (600ms), and
//! only when the running instance is a strictly older SemVer request its
//! shutdown — via our control socket first (Rust-to-Rust upgrade path),
//! then the Go-compatible `POST /api/gateway/stop` fallback — and retry
//! the bind for a bounded grace period. Same/newer (or unparseable)
//! versions fail closed with a clear error. Unlike Go, we
//! do NOT escalate to SIGTERM/SIGKILL on foreign listener PIDs (no lsof
//! PID discovery); a non-cooperative older instance yields a clear
//! "quit it manually" error instead of being killed.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;

use crate::{control, paths, version};

/// The one shared reqwest client (DESIGN §4): pool_max_idle_per_host(2),
/// pool_idle_timeout(30s), HTTP/2 initial stream window 256KiB /
/// connection window 512KiB. No jemalloc, no per-request clients.
pub fn build_upstream_client() -> reqwest::Client {
    reqwest::Client::builder()
        .pool_max_idle_per_host(2)
        .pool_idle_timeout(Duration::from_secs(30))
        .http2_initial_stream_window_size(256 * 1024)
        .http2_initial_connection_window_size(512 * 1024)
        .build()
        .expect("build shared reqwest client")
}

#[derive(Debug, Clone, PartialEq)]
pub struct LocalGatewayInfo {
    pub port: String,
    pub version: String,
    pub commit: String,
}

#[derive(Debug, Deserialize)]
struct HealthProbePayload {
    status: Option<String>,
    // Go emits port as a JSON string; tolerate numbers too.
    port: Option<serde_json::Value>,
    #[serde(default)]
    version: String,
    #[serde(default)]
    commit: String,
}

/// Parse a `/api/health` body the way Go `probeLocalGatewayInfo` does:
/// requires `status=="ok"` and a `port` field.
pub fn parse_health_payload(body: &[u8]) -> Option<LocalGatewayInfo> {
    let payload: HealthProbePayload = serde_json::from_slice(body).ok()?;
    if payload.status.as_deref() != Some("ok") {
        return None;
    }
    let port = match payload.port? {
        serde_json::Value::String(s) => s,
        serde_json::Value::Number(n) => n.to_string(),
        _ => return None,
    };
    Some(LocalGatewayInfo {
        port,
        version: payload.version.trim().to_string(),
        commit: payload.commit.trim().to_string(),
    })
}

pub async fn probe_local_gateway_info(
    client: &reqwest::Client,
    port: u16,
) -> Option<LocalGatewayInfo> {
    let url = format!("http://127.0.0.1:{port}/api/health");
    let resp = client.get(&url).timeout(Duration::from_millis(600)).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.bytes().await.ok()?;
    parse_health_payload(&body)
}

fn addr_in_use(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::AddrInUse
}

/// Bind `addr`, reclaiming from a strictly-older lapwingd when present.
/// See module docs for the exact rules (Go parity + control.sock first).
pub async fn listen_or_reclaim(
    addr: std::net::SocketAddr,
    data_dir: &Path,
    current_version: &str,
    client: &reqwest::Client,
) -> std::io::Result<tokio::net::TcpListener> {
    listen_or_reclaim_with_status(addr, data_dir, current_version, client)
        .await
        .map(|(listener, _)| listener)
}

/// Same as [`listen_or_reclaim`], also returning `true` when the port was
/// reclaimed from a strictly-older running instance (so the caller can wait
/// briefly for the exiting instance's final metrics flush to release `lapwing.lock`).
pub async fn listen_or_reclaim_with_status(
    addr: std::net::SocketAddr,
    data_dir: &Path,
    current_version: &str,
    client: &reqwest::Client,
) -> std::io::Result<(tokio::net::TcpListener, bool)> {
    match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => return Ok((listener, false)),
        Err(e) if !addr_in_use(&e) => return Err(e),
        Err(e) => {
            eprintln!("[lapwingd] port {addr} is already in use, inspecting listener: {e}");
        }
    }

    let Some(info) = probe_local_gateway_info(client, addr.port()).await else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            format!(
                "port {addr} is already in use by another (non-lapwingd) process; close it or change the gateway port"
            ),
        ));
    };

    if !version::is_newer_version(current_version, &info.version) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "lapwingd {} is already running on {addr} (current version {current_version}); a same-or-newer instance owns the port — exiting",
                if info.version.is_empty() { "<unknown>" } else { &info.version }
            ),
        ));
    }

    eprintln!(
        "[lapwingd] newer lapwingd ({current_version}) detected older running instance ({}) on {}, requesting shutdown",
        info.version, addr
    );

    // 1) Rust control socket (the M1 upgrade path; tray-less, same data dir).
    let sock = paths::control_socket_path(data_dir);
    let _ = tokio::time::timeout(
        Duration::from_millis(1500),
        control::request_control(&sock, "shutdown"),
    )
    .await;

    // 2) Go-compatible fallback: POST /api/gateway/stop (1.2s), like Go.
    let stop_url = format!("http://127.0.0.1:{}/api/gateway/stop", addr.port());
    let _ = client
        .post(&stop_url)
        .timeout(Duration::from_millis(1200))
        .send()
        .await;

    // Graceful wait (Go: 4.5s), retrying the bind every 100ms.
    let deadline = std::time::Instant::now() + Duration::from_millis(4500);
    loop {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => {
                eprintln!("[lapwingd] older lapwingd ({}) exited cleanly, reclaimed {addr}", info.version);
                return Ok((listener, true));
            }
            Err(e) if !addr_in_use(&e) => return Err(e),
            Err(_) => {}
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::AddrInUse,
        format!(
            "failed to reclaim port {addr}: older lapwingd ({}) did not exit after shutdown request via control.sock / /api/gateway/stop; quit it manually and retry",
            info.version
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_payload_parsing_mirrors_go_probe() {
        let ok = br#"{"status":"ok","port":"18499","version":"0.0.1","commit":"abc"}"#;
        let info = parse_health_payload(ok).unwrap();
        assert_eq!(info.port, "18499");
        assert_eq!(info.version, "0.0.1");

        let numeric_port = br#"{"status":"ok","port":8399,"version":"0.1.0"}"#;
        assert_eq!(parse_health_payload(numeric_port).unwrap().port, "8399");

        // Missing port -> not a lapwingd health payload (Go requires it).
        assert!(parse_health_payload(br#"{"status":"ok","version":"0.1.0"}"#).is_none());
        assert!(parse_health_payload(br#"{"status":"nope","port":"1"}"#).is_none());
        assert!(parse_health_payload(b"not json").is_none());
    }

    #[test]
    fn shared_client_builds() {
        let _client = build_upstream_client();
    }
}
