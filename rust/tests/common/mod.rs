//! Shared integration-test helpers. Everything runs under a fresh temp
//! dir: GATEWAY_DATA_DIR/HOME/XDG_CONFIG_HOME always point inside it, and
//! no test ever touches a real ~/.lapwing (enforced again by the Go
//! helpers' own guards).
#![allow(dead_code)]

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rust/ parent is repo root")
        .to_path_buf()
}

pub fn go_bin() -> PathBuf {
    if let Ok(v) = std::env::var("LAPWING_GO_BIN") {
        if !v.trim().is_empty() {
            return PathBuf::from(v);
        }
    }
    if let Some(v) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&v) {
            let candidate = dir.join(if cfg!(windows) { "go.exe" } else { "go" });
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    let fallback = PathBuf::from("/tmp/gosdk/go/bin/go");
    if fallback.is_file() {
        return fallback;
    }
    PathBuf::from("go")
}

fn tmp_seq() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::SeqCst)
}

pub struct TempArea {
    pub root: PathBuf,
    pub data: PathBuf,
    pub home: PathBuf,
    pub xdg: PathBuf,
}

impl TempArea {
    pub fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "lapwingd-it-{label}-{}-{}",
            std::process::id(),
            tmp_seq()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("data");
        let home = root.join("home");
        let xdg = root.join("xdg");
        for d in [&data, &home, &xdg] {
            std::fs::create_dir_all(d).expect("create temp area");
        }
        Self {
            root,
            data,
            home,
            xdg,
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.data.join("gateway.db")
    }
    pub fn config_path(&self) -> PathBuf {
        self.data.join("config.toml")
    }
    pub fn control_socket(&self) -> PathBuf {
        self.data.join("control.sock")
    }

    /// Env pairs isolating a child process in this temp area.
    pub fn child_env(&self) -> Vec<(String, String)> {
        vec![
            ("GATEWAY_DATA_DIR".into(), self.data.to_string_lossy().into_owned()),
            ("HOME".into(), self.home.to_string_lossy().into_owned()),
            ("USERPROFILE".into(), self.home.to_string_lossy().into_owned()),
            ("XDG_CONFIG_HOME".into(), self.xdg.to_string_lossy().into_owned()),
            ("NO_PROXY".into(), "127.0.0.1,localhost".into()),
            ("no_proxy".into(), "127.0.0.1,localhost".into()),
        ]
    }

    pub fn apply_env(&self, cmd: &mut Command) {
        for (k, v) in self.child_env() {
            cmd.env(k, v);
        }
        cmd.env_remove("GATEWAY_HOME");
        cmd.env_remove("GATEWAY_ENV");
        cmd.env_remove("LAPWINGD_VERSION");
    }
}

impl Drop for TempArea {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Shared Go build/module cache locations, queried once from the toolchain
/// with the *parent* env. The verify_contracts.sh oracle does the same
/// ("builds used the normal Go cache"): with HOME pointed at a fresh tmp
/// dir, `go run` would otherwise recompile modernc/sqlite and re-download
/// modules into the tmp HOME on every helper invocation (~40s). These are
/// toolchain caches only — no gateway runtime state or secrets live there.
fn go_cache_env() -> (String, String) {
    static CACHE: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            if let Ok(out) = Command::new(go_bin()).args(["env", "GOCACHE", "GOMODCACHE"]).output() {
                let text = String::from_utf8_lossy(&out.stdout);
                let mut lines = text.lines();
                let gocache = lines.next().unwrap_or("").trim().to_string();
                let gomodcache = lines.next().unwrap_or("").trim().to_string();
                if !gocache.is_empty() && !gomodcache.is_empty() {
                    return (gocache, gomodcache);
                }
            }
            (String::new(), String::new())
        })
        .clone()
}

/// Run a Go helper (`go run ./scripts/contract_oracle/<name> ...`) with the
/// isolated env. Panics with stdout/stderr on failure unless `expect_ok`.
pub fn run_go_helper(
    area: &TempArea,
    name: &str,
    args: &[&str],
    expect_ok: bool,
) -> (bool, String) {
    let mut cmd = Command::new(go_bin());
    // `go run` with a package path (not a .go file) so internal/ imports work.
    let mut full: Vec<String> = vec![
        "run".to_string(),
        format!("./scripts/contract_oracle/{name}"),
    ];
    full.extend(args.iter().map(|a| a.to_string()));
    cmd.args(&full).current_dir(repo_root());
    area.apply_env(&mut cmd);
    let (gocache, gomodcache) = go_cache_env();
    if !gocache.is_empty() {
        cmd.env("GOCACHE", gocache);
    }
    if !gomodcache.is_empty() {
        cmd.env("GOMODCACHE", gomodcache);
    }
    cmd.env("PORT", "18499");
    let out = cmd.output().expect("run go helper");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let ok = out.status.success();
    if expect_ok && !ok {
        panic!("go helper {name} {args:?} failed (status {:?}):\n{combined}", out.status);
    }
    (ok, combined)
}

/// Seed a Go-created fixture DB (17/3652/2500/1000 + config.toml routes)
/// into `area` using the Go helper. Returns combined stdout.
pub fn seed_go_fixture(area: &TempArea) -> String {
    let db = area.db_path().to_string_lossy().into_owned();
    let cfg = area.config_path().to_string_lossy().into_owned();
    let (_, out) = run_go_helper(area, "dbseed", &["-db", &db, "-config", &cfg], true);
    assert!(out.contains("DBSEED OK"), "dbseed output: {out}");
    assert!(out.contains("providers=17"), "dbseed output: {out}");
    assert!(out.contains("models=3652"), "dbseed output: {out}");
    out
}

/// Minimal blocking HTTP GET over a raw TCP socket (tests must not depend
/// on reqwest's blocking feature). Returns (status, body).
pub fn http_get(port: u16, path: &str) -> Option<(u32, String)> {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .ok();
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).ok()?;
    let status: u32 = raw
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    // De-chunk if needed (axum/hyper may use chunked for small JSON? usually
    // content-length; handle both best-effort).
    let body = if raw.to_lowercase().contains("transfer-encoding: chunked") {
        let mut decoded = String::new();
        for line in body.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
                continue;
            }
            decoded.push_str(line);
        }
        decoded
    } else {
        body
    };
    Some((status, body))
}

/// Raw HTTP request with caller-controlled headers (for Host/Origin/token
/// guard tests). Returns (status, decoded body, raw response headers).
/// Handles both content-length and chunked bodies (streaming catalog).
pub fn http_raw(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Option<(u32, String, String)> {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(15)))
        .ok();
    let has_host = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host"));
    let mut req = format!("{method} {path} HTTP/1.1\r\n");
    if !has_host {
        req.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("Connection: close\r\n\r\n");
    if let Some(b) = body {
        req.push_str(b);
    }
    stream.write_all(req.as_bytes()).ok()?;
    let mut raw: Vec<u8> = Vec::new();
    stream.read_to_end(&mut raw).ok()?;
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status: u32 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let payload = &raw[split + 4..];
    let body_bytes: Vec<u8> = if head.to_lowercase().contains("transfer-encoding: chunked") {
        let mut out: Vec<u8> = Vec::new();
        let mut pos = 0usize;
        loop {
            // Find end of chunk-size line.
            let mut eol = pos;
            while eol + 1 < payload.len() && !(payload[eol] == b'\r' && payload[eol + 1] == b'\n') {
                eol += 1;
            }
            if eol + 1 >= payload.len() {
                break;
            }
            let size_str = String::from_utf8_lossy(&payload[pos..eol]).into_owned();
            let size = usize::from_str_radix(size_str.trim().split(';').next().unwrap_or("0"), 16)
                .unwrap_or(0);
            pos = eol + 2;
            if size == 0 {
                break;
            }
            let end = (pos + size).min(payload.len());
            out.extend_from_slice(&payload[pos..end]);
            pos = end + 2; // skip trailing CRLF
            if pos > payload.len() {
                break;
            }
        }
        out
    } else {
        payload.to_vec()
    };
    Some((status, String::from_utf8_lossy(&body_bytes).into_owned(), head))
}

pub fn wait_health(port: u16, timeout: std::time::Duration) -> Option<(u32, String)> {
    let deadline = std::time::Instant::now() + timeout;
    let mut last = None;
    while std::time::Instant::now() < deadline {
        last = http_get(port, "/api/health");
        if let Some((200, _)) = last {
            return last;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    last
}

/// Spawn lapwingd with stdout+stderr appended to a log file inside the
/// temp area (returned path) so failing tests can show daemon output.
pub fn spawn_lapwingd(
    area: &TempArea,
    port: u16,
    version_override: Option<&str>,
) -> (Child, PathBuf) {
    static LOG_SEQ: AtomicU64 = AtomicU64::new(0);
    let bin = env!("CARGO_BIN_EXE_lapwingd");
    let log_path = area
        .root
        .join(format!("lapwingd-{port}-{}.log", LOG_SEQ.fetch_add(1, Ordering::SeqCst)));
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .expect("open daemon log");
    let log_err = log.try_clone().expect("clone daemon log");
    let mut cmd = Command::new(bin);
    area.apply_env(&mut cmd);
    cmd.env("PORT", port.to_string());
    if let Some(v) = version_override {
        cmd.env("LAPWINGD_VERSION", v);
    }
    cmd.stdout(Stdio::from(log)).stderr(Stdio::from(log_err));
    (cmd.spawn().expect("spawn lapwingd"), log_path)
}

/// Run `lapwingd ctl <cmd>` as a child with the isolated env.
pub fn run_ctl(area: &TempArea, cmd_name: &str) -> (bool, String) {
    let bin = env!("CARGO_BIN_EXE_lapwingd");
    let mut cmd = Command::new(bin);
    cmd.args(["ctl", cmd_name]);
    area.apply_env(&mut cmd);
    cmd.env_remove("PORT");
    let out = cmd.output().expect("run lapwingd ctl");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), combined)
}

/// Poll until the child exits (or timeout). Returns exit status if exited.
pub fn wait_exit(child: &mut Child, timeout: std::time::Duration) -> Option<std::process::ExitStatus> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

pub fn kill_quietly(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}
