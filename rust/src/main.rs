//! lapwingd binary entrypoint (M1 complete wiring).
//!
//! Modes:
//!   `lapwingd`                      daemon: ListenOrReclaim bind ->
//!                                   flock -> storage/catalog -> HTTP +
//!                                   control.sock + idle quiescence task
//!   `lapwingd ctl <ping|reload|shutdown>`  (or `--ctl <cmd>`)
//!                                   one-shot control.sock client
//!   `lapwingd --version|--help`
//!
//! Env: `GATEWAY_DATA_DIR` (or `GATEWAY_HOME`), `PORT` (default 8399),
//! `HOME`-based `~/.lapwing` only when the env overrides are absent.
//! Runtime: tokio multi-thread, 2 workers / 4 blocking / 10s keep-alive,
//! system libmalloc (no jemalloc), per DESIGN §4.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use axum::{
    extract::{ConnectInfo, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::Serialize;
use tokio::sync::watch;

use lapwingd::catalog::{self, CatalogSnapshot};
use lapwingd::control::{self, ControlState};
use lapwingd::paths;
use lapwingd::reclaim;
use lapwingd::storage::{self, ActivityTracker, StoragePool};

#[derive(Clone)]
struct AppState {
    version: String,
    port: String,
    catalog: Arc<ArcSwap<CatalogSnapshot>>,
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: String,
    channel: &'static str,
    port: String,
    listen_port: String,
    providers: usize,
    models: usize,
    routes: usize,
}

async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    let snap = state.catalog.load();
    Json(HealthResponse {
        status: "ok",
        version: state.version.clone(),
        channel: lapwingd::version::version_channel(&state.version),
        port: state.port.clone(),
        listen_port: state.port.clone(),
        providers: snap.provider_count(),
        models: snap.model_count(),
        routes: snap.route_count(),
    })
}

#[derive(Clone)]
struct GuardState {
    port: u16,
    admin_token: String,
}

fn header_str<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers().get(name).and_then(|v| v.to_str().ok())
}

/// Admin guard middleware (M2 stage A; full API in api.rs): /api/* requires
/// a valid X-Lapwing-Token or loopback peer + exact-match Host, plus the
/// Origin/Sec-Fetch write guard. See lapwingd::guard for Go parity notes.
async fn admin_guard(
    State(g): State<GuardState>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    if path == "/api/health" || path.starts_with("/api/") {
        let decision = lapwingd::guard::check_admin_request(
            &lapwingd::guard::AdminRequest {
                method: req.method().as_str(),
                host: header_str(&req, "host"),
                origin: header_str(&req, "origin"),
                sec_fetch_site: header_str(&req, "sec-fetch-site"),
                lapwing_token: header_str(&req, "x-lapwing-token"),
                peer,
            },
            g.port,
            &g.admin_token,
        );
        if let Err((status, message)) = decision {
            let code = StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN);
            return (code, Json(serde_json::json!({ "error": message }))).into_response();
        }
    }
    next.run(req).await.into_response()
}

/// In-flight tracking middleware: the idle-quiescence task only fires
/// after this count has been zero for the full idle window.
async fn track_inflight(
    State(tracker): State<Arc<ActivityTracker>>,
    req: Request,
    next: Next,
) -> Response {
    let _guard = tracker.track();
    next.run(req).await.into_response()
}

fn build_runtime() -> tokio::runtime::Runtime {
    // Bounded runtime per DESIGN §4 (idle RAM).
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(4)
        .thread_keep_alive(Duration::from_secs(10))
        .enable_all()
        .build()
        .expect("build tokio runtime")
}

fn parse_config_arg(args: &[String]) -> Option<PathBuf> {
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-c" | "--config" if i + 1 < args.len() => return Some(PathBuf::from(&args[i + 1])),
            s if s.starts_with("--config=") => return Some(PathBuf::from(&s["--config=".len()..])),
            _ => {}
        }
        i += 1;
    }
    None
}

/// Recognize `ctl <cmd>` and `--ctl <cmd>` / `--ctl=<cmd>`.
fn parse_ctl_arg(args: &[String]) -> Option<String> {
    let mut i = 1;
    while i < args.len() {
        let a = &args[i];
        if a == "ctl" {
            if i + 1 < args.len() {
                return Some(args[i + 1].clone());
            }
            return Some(String::new());
        }
        if a == "--ctl" {
            if i + 1 < args.len() {
                return Some(args[i + 1].clone());
            }
            return Some(String::new());
        }
        if let Some(v) = a.strip_prefix("--ctl=") {
            return Some(v.to_string());
        }
        i += 1;
    }
    None
}

fn run_ctl(cmd: &str, data_dir: &std::path::Path) -> ! {
    let cmd_norm = cmd.trim().to_lowercase();
    if !["ping", "health", "reload", "shutdown"].contains(&cmd_norm.as_str()) {
        eprintln!("lapwingd ctl: unknown or missing command {cmd:?} (expected ping|health|reload|shutdown)");
        std::process::exit(2);
    }
    let sock = paths::control_socket_path(data_dir);
    let rt = build_runtime();
    let result = rt.block_on(control::request_control(&sock, &cmd_norm));
    match result {
        Ok(resp) => {
            // Human + machine readable: one JSON line on stdout.
            match serde_json::to_string(&resp) {
                Ok(line) => println!("{line}"),
                Err(_) => println!("ok={} status={:?}", resp.ok, resp.status),
            }
            std::process::exit(if resp.ok { 0 } else { 1 });
        }
        Err(e) => {
            eprintln!("lapwingd ctl {cmd_norm}: control socket {}: {e:#}", sock.display());
            std::process::exit(1);
        }
    }
}

fn fatal(context: &str, e: &dyn std::fmt::Display) -> ! {
    eprintln!("[lapwingd] fatal ({context}): {e}");
    std::process::exit(1);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V" || a == "version") {
        println!("lapwingd {}", lapwingd::version::runtime_version());
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h" || a == "help") {
        println!(
            "lapwingd — OpenLapwing gateway daemon (M1)\n\
             Usage:\n  lapwingd [--config <path>]\n  lapwingd ctl <ping|health|reload|shutdown>\n  lapwingd --version"
        );
        return;
    }

    let config_arg = parse_config_arg(&args);
    let data_dir = paths::resolve_data_dir(config_arg.as_deref());

    if let Some(cmd) = parse_ctl_arg(&args) {
        run_ctl(&cmd, &data_dir);
    }

    let port = paths::env_port();
    let version = lapwingd::version::runtime_version();

    let pool = match StoragePool::open(&data_dir) {
        Ok(p) => p,
        Err(e) => fatal("open storage pool", &e),
    };
    // Per-boot 256-bit admin token (0600 file, overwritten every boot).
    let admin_token = lapwingd::guard::generate_admin_token();
    let token_path = paths::admin_token_path(&data_dir);
    if let Err(e) = lapwingd::guard::write_admin_token(&token_path, &admin_token) {
        eprintln!("[lapwingd] warn: cannot write admin token {}: {e}", token_path.display());
    }
    let snapshot = match catalog::load_from_pool(&pool, &data_dir) {
        Ok(s) => s,
        Err(e) => fatal("load catalog snapshot", &e),
    };
    eprintln!(
        "[lapwingd] catalog: {} providers, {} models, {} routes (db {})",
        snapshot.provider_count(),
        snapshot.model_count(),
        snapshot.route_count(),
        pool.db_path().display()
    );
    let catalog = Arc::new(ArcSwap::new(snapshot));
    let client = reclaim::build_upstream_client();
    let addr: std::net::SocketAddr = match format!("127.0.0.1:{port}").parse() {
        Ok(a) => a,
        Err(e) => fatal("parse listen addr", &e),
    };

    let rt = build_runtime();
    let exit_code = rt.block_on(async move {
        // 1) Port first (reclaim-aware): a same-data-dir older instance must
        //    be asked to shut down before we contend for its flock.
        let listener = match reclaim::listen_or_reclaim(addr, &data_dir, &version, &client).await {
            Ok(l) => l,
            Err(e) => {
                eprintln!("[lapwingd] fatal (listen): {e}");
                return 1;
            }
        };

        // 2) flock for the process lifetime (dropped at the end of this
        //    block, i.e. after serving stops). A second instance on a
        //    different port but the same data dir dies here.
        let _lock = match lapwingd::flock::try_acquire(&paths::lock_path(&data_dir)) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("[lapwingd] fatal (flock): {e}");
                return 1;
            }
        };

        // 3) Event-driven passive idle quiescence (single 60s timer armed
        //    when in-flight drops to zero; no poll timers).
        let tracker = Arc::new(ActivityTracker::new());
        let _idle_handle = storage::spawn_idle_quiescence(
            Arc::clone(&pool),
            Arc::clone(&tracker),
            storage::IDLE_QUIESCE_AFTER,
        );

        // 4) control.sock server + shutdown signal plumbing.
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let control_state = ControlState {
            catalog: Arc::clone(&catalog),
            pool: Arc::clone(&pool),
            data_dir: data_dir.clone(),
            port,
            version: version.clone(),
            shutdown_tx,
        };
        let sock_path = paths::control_socket_path(&data_dir);
        let control_handle = tokio::spawn(async move {
            if let Err(e) = control::serve_control_socket(&sock_path, control_state).await {
                eprintln!("[lapwingd] control.sock server ended: {e}");
            }
        });

        // 5) HTTP (M1: health only; full API is M2).
        let state = AppState {
            version: version.clone(),
            port: port.to_string(),
            catalog: Arc::clone(&catalog),
        };
        let app = Router::new()
            .route("/api/health", get(health))
            .with_state(state)
            .layer(middleware::from_fn_with_state(
                GuardState {
                    port,
                    admin_token: admin_token.clone(),
                },
                admin_guard,
            ))
            .layer(middleware::from_fn_with_state(
                Arc::clone(&tracker),
                track_inflight,
            ));

        let shutdown_rx2 = shutdown_rx.clone();
        let graceful = async move {
            let mut rx = shutdown_rx2;
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = rx.wait_for(|v| *v) => {}
                _ = async {
                    #[cfg(unix)]
                    {
                        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                            Ok(mut s) => { s.recv().await; }
                            Err(_) => std::future::pending::<()>().await,
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        std::future::pending::<()>().await
                    }
                } => {}
            }
        };

        eprintln!("[lapwingd] listening on {addr} (control.sock {})", paths::control_socket_path(&data_dir).display());
        let serve_result = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(graceful)
        .await;
        control_handle.abort();
        match serve_result {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("[lapwingd] serve error: {e}");
                1
            }
        }
    });
    std::process::exit(exit_code);
}
