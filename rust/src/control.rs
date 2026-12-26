//! Local control IPC channel + client.
//! - Unix (macOS / Linux): Unix domain socket (`$DATA/control.sock`, mode 0600).
//! - Windows: Named Pipe (`\\.\pipe\openlapwing-<sha256-16>` derived from `data_dir`).
//!
//! Tiny line/JSON protocol, one request per connection:
//!   `{"cmd":"ping"}` / `ping\n`      -> health/status/version/counts
//!   `{"cmd":"health"}`               -> same as ping
//!   `{"cmd":"reload"}`               -> reload CatalogSnapshot from DB
//!   `{"cmd":"shutdown"}`             -> reply ok, then graceful shutdown
//! Responses are single-line JSON: `{"ok":true,...}` /
//! `{"ok":false,"error":"..."}`. Used by the native tray app and `lapwingd ctl`
//! exercises it today (and tests use both).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;

use crate::catalog::{self, CatalogSnapshot};
use crate::storage::StoragePool;

/// Derive a deterministic Windows Named Pipe path from a control socket path
/// (or data directory) so multiple isolated `GATEWAY_DATA_DIR` instances never collide.
pub fn control_pipe_name(sock_path: &Path) -> String {
    use sha2::{Digest, Sha256};
    let dir = sock_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(sock_path);
    let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let norm = canonical
        .to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase();
    let digest = Sha256::digest(norm.as_bytes());
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        hex.push_str(&format!("{b:02x}"));
    }
    format!(r"\\.\pipe\openlapwing-{hex}")
}

/// Human-readable control endpoint label for logs and CLI errors.
pub fn control_endpoint_display(sock_path: &Path) -> String {
    #[cfg(unix)]
    {
        sock_path.display().to_string()
    }
    #[cfg(windows)]
    {
        control_pipe_name(sock_path)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlRequest {
    pub cmd: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub providers: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub models: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub routes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
}

impl ControlResponse {
    fn error(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            status: None,
            version: None,
            port: None,
            providers: None,
            models: None,
            routes: None,
            error: Some(msg.into()),
        }
    }
}

/// Parse one request line: JSON object when it looks like JSON, otherwise
/// the trimmed line itself is the command (plain-text convenience).
pub fn parse_request_line(line: &str) -> ControlRequest {
    let trimmed = line.trim();
    if trimmed.starts_with('{') {
        if let Ok(req) = serde_json::from_str::<ControlRequest>(trimmed) {
            return req;
        }
    }
    ControlRequest {
        cmd: trimmed.to_string(),
    }
}

#[derive(Clone)]
pub struct ControlState {
    pub catalog: Arc<ArcSwap<CatalogSnapshot>>,
    pub pool: Arc<StoragePool>,
    pub data_dir: std::path::PathBuf,
    pub port: u16,
    pub version: String,
    pub shutdown_tx: watch::Sender<bool>,
    pub device: Arc<std::sync::RwLock<crate::device_config::DeviceConfig>>,
    pub master_key: Arc<std::sync::RwLock<String>>,
}

impl ControlState {
    fn counts_response(&self, status: &str) -> ControlResponse {
        let snap = self.catalog.load();
        ControlResponse {
            ok: true,
            status: Some(status.to_string()),
            version: Some(self.version.clone()),
            port: Some(self.port),
            providers: Some(snap.provider_count()),
            models: Some(snap.model_count()),
            routes: Some(snap.route_count()),
            error: None,
        }
    }

    async fn handle_cmd(&self, cmd: &str) -> ControlResponse {
        match cmd.trim().to_lowercase().as_str() {
            "ping" | "health" => self.counts_response("ok"),
            "reload" => {
                let pool = Arc::clone(&self.pool);
                let data_dir = self.data_dir.clone();
                match tokio::task::spawn_blocking(move || catalog::load_from_pool(&pool, &data_dir)).await {
                    Ok(Ok(snapshot)) => {
                        // Refresh device prefs + master key alongside the
                        // catalog so HTTP handlers observe the same state.
                        if let Ok(dev) =
                            crate::device_config::load_device_config(&self.pool, &self.data_dir, &snapshot)
                        {
                            match self.device.write() {
                                Ok(mut g) => *g = dev,
                                Err(e) => *e.into_inner() = dev,
                            }
                            let mk = crate::api::load_master_key(&self.pool);
                            match self.master_key.write() {
                                Ok(mut g) => *g = mk,
                                Err(e) => *e.into_inner() = mk,
                            }
                        }
                        self.catalog.store(snapshot);
                        self.counts_response("reloaded")
                    }
                    Ok(Err(e)) => ControlResponse::error(format!("reload failed: {e}")),
                    Err(e) => ControlResponse::error(format!("reload task failed: {e}")),
                }
            }
            // `shutdown` is handled by the connection handler after the
            // reply is flushed; reaching here means respond ok.
            "shutdown" => self.counts_response("shutting_down"),
            other => ControlResponse::error(format!("unknown command {other:?} (expected ping|health|reload|shutdown)")),
        }
    }
}

async fn handle_connection<S>(stream: S, state: ControlState)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    // Bounded read: one short line per connection.
    let read = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await;
    let req = match read {
        Ok(Ok(_)) if !line.trim().is_empty() => parse_request_line(&line),
        _ => ControlRequest {
            cmd: String::new(),
        },
    };
    let is_shutdown = req.cmd.trim().eq_ignore_ascii_case("shutdown");
    let resp = if req.cmd.trim().is_empty() {
        ControlResponse::error("empty request (expected {\"cmd\":\"ping|health|reload|shutdown\"})")
    } else {
        state.handle_cmd(&req.cmd).await
    };
    if let Ok(mut json) = serde_json::to_string(&resp) {
        json.push('\n');
        let _ = write_half.write_all(json.as_bytes()).await;
        let _ = write_half.flush().await;
    }
    if is_shutdown {
        let _ = state.shutdown_tx.send(true);
    }
}

/// Bind the control endpoint (`control.sock` mode 0600 on Unix, Named Pipe on Windows)
/// and serve until the listener errors or the process exits.
#[cfg(unix)]
pub async fn serve_control_socket(path: &Path, state: ControlState) -> std::io::Result<()> {
    if path.exists() {
        match tokio::time::timeout(Duration::from_millis(300), UnixStream::connect(path)).await {
            Ok(Ok(_)) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    format!("control socket {} already has a live lapwingd peer", path.display()),
                ));
            }
            _ => {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    let listener = UnixListener::bind(path)?;
    crate::paths::chmod_0600(path).ok();
    loop {
        let (stream, _) = listener.accept().await?;
        let state2 = state.clone();
        tokio::spawn(handle_connection(stream, state2));
    }
}

#[cfg(windows)]
pub async fn serve_control_socket(path: &Path, state: ControlState) -> std::io::Result<()> {
    use tokio::net::windows::named_pipe::ServerOptions;
    let pipe_name = control_pipe_name(path);
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .create(&pipe_name)?;
    loop {
        server.connect().await?;
        let connected = server;
        server = ServerOptions::new()
            .reject_remote_clients(true)
            .create(&pipe_name)?;
        let state2 = state.clone();
        tokio::spawn(handle_connection(connected, state2));
    }
}

/// Async client used by `lapwingd ctl` and by ListenOrReclaim.
#[cfg(unix)]
pub async fn request_control(path: &Path, cmd: &str) -> Result<ControlResponse, Box<dyn std::error::Error + Send + Sync>> {
    let mut stream = tokio::time::timeout(Duration::from_secs(3), UnixStream::connect(path))
        .await
        .map_err(|_| "connect to control.sock timed out")??;
    let mut req = serde_json::to_string(&ControlRequest {
        cmd: cmd.to_string(),
    })?;
    req.push('\n');
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut line))
        .await
        .map_err(|_| "control.sock reply timed out")??;
    if line.trim().is_empty() {
        return Err("empty reply from control.sock".into());
    }
    Ok(serde_json::from_str(&line)?)
}

#[cfg(windows)]
pub async fn request_control(path: &Path, cmd: &str) -> Result<ControlResponse, Box<dyn std::error::Error + Send + Sync>> {
    use tokio::net::windows::named_pipe::ClientOptions;
    use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
    let pipe_name = control_pipe_name(path);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut stream = loop {
        match ClientOptions::new().open(&pipe_name) {
            Ok(client) => break client,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err("connect to control pipe timed out (busy)".into());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(e) => return Err(Box::new(e)),
        }
    };
    let mut req = serde_json::to_string(&ControlRequest {
        cmd: cmd.to_string(),
    })?;
    req.push('\n');
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut line))
        .await
        .map_err(|_| "control pipe reply timed out")??;
    if line.trim().is_empty() {
        return Err("empty reply from control pipe".into());
    }
    Ok(serde_json::from_str(&line)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_json_and_plain_lines() {
        assert_eq!(parse_request_line("{\"cmd\":\"ping\"}\n").cmd, "ping");
        assert_eq!(parse_request_line("reload\n").cmd, "reload");
        assert_eq!(parse_request_line("  shutdown  ").cmd, "shutdown");
        assert_eq!(parse_request_line("{\"bogus\":true}").cmd, "{\"bogus\":true}");
    }

    #[test]
    fn pipe_name_is_deterministic_and_isolated() {
        let p1 = control_pipe_name(Path::new("/tmp/lapwing-a/control.sock"));
        let p2 = control_pipe_name(Path::new("/tmp/lapwing-a/control.sock"));
        let p3 = control_pipe_name(Path::new("/tmp/lapwing-b/control.sock"));
        assert!(p1.starts_with(r"\\.\pipe\openlapwing-"));
        assert_eq!(p1, p2);
        assert_ne!(p1, p3);
    }
}
