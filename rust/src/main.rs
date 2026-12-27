//! `lapwingd` binary entrypoint.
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
use tokio::sync::watch;

use lapwingd::catalog;
use lapwingd::control::{self, ControlState};
use lapwingd::paths;
use lapwingd::reclaim;
use lapwingd::storage::{self, ActivityTracker, StoragePool};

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
            #[cfg(unix)]
            let label = "control socket";
            #[cfg(windows)]
            let label = "control pipe";
            eprintln!(
                "lapwingd ctl {cmd_norm}: {label} {}: {e:#}",
                control::control_endpoint_display(&sock)
            );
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
            "lapwingd — OpenLapwing gateway daemon\n\
             Usage:\n  lapwingd [--config <path>] [--open]\n  lapwingd ctl <ping|health|reload|shutdown>\n  lapwingd --version"
        );
        return;
    }

    let open_dashboard = args.iter().any(|a| a == "--open");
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
    let device_cfg = match lapwingd::device_config::load_device_config(&pool, &data_dir, &snapshot) {
        Ok(d) => d,
        Err(e) => fatal("load device config", &e),
    };
    let listen_allow_lan = device_cfg.cfg_allow_lan();
    let device = Arc::new(std::sync::RwLock::new(device_cfg));
    let master_key = Arc::new(std::sync::RwLock::new(lapwingd::api::load_master_key(&pool)));
    let catalog = Arc::new(ArcSwap::new(snapshot));
    let client = reclaim::build_upstream_client();
    let bind_host = if listen_allow_lan { "0.0.0.0" } else { "127.0.0.1" };
    let addr: std::net::SocketAddr = match format!("{bind_host}:{port}").parse() {
        Ok(a) => a,
        Err(e) => fatal("parse listen addr", &e),
    };

    let rt = build_runtime();
    let exit_code = rt.block_on(async move {
        // 1) Port first (reclaim-aware): a same-data-dir older instance must
        //    be asked to shut down before we contend for its flock.
        let (listener, reclaimed) = match reclaim::listen_or_reclaim_with_status(addr, &data_dir, &version, &client).await {
            Ok(res) => res,
            Err(e) => {
                eprintln!("[lapwingd] fatal (listen): {e}");
                return 1;
            }
        };

        // 2) flock for the process lifetime (dropped at the end of this
        //    block, i.e. after serving stops and metrics flush). A second
        //    instance on a different port but the same data dir fails fast;
        //    after reclaiming a port from an older instance, wait briefly for
        //    the exiting instance's final flush to release lapwing.lock.
        let lock_path = paths::lock_path(&data_dir);
        let lock_deadline = std::time::Instant::now()
            + if reclaimed { Duration::from_secs(5) } else { Duration::ZERO };
        let _lock = loop {
            match lapwingd::flock::try_acquire(&lock_path) {
                Ok(l) => break l,
                Err(e) if reclaimed && e.kind() == std::io::ErrorKind::AlreadyExists && std::time::Instant::now() < lock_deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => {
                    eprintln!("[lapwingd] fatal (flock): {e}");
                    return 1;
                }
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
            shutdown_tx: shutdown_tx.clone(),
            device: Arc::clone(&device),
            master_key: Arc::clone(&master_key),
        };
        let sock_path = paths::control_socket_path(&data_dir);
        let control_handle = tokio::spawn(async move {
            if let Err(e) = control::serve_control_socket(&sock_path, control_state).await {
                eprintln!("[lapwingd] control.sock server ended: {e}");
            }
        });

        // 5) HTTP API (M2 admin + M3 inference/router/metrics).
        let router_state = Arc::new(lapwingd::router::RouterState::with_storage(Arc::clone(&pool)));
        let signatures = Arc::new(lapwingd::signatures::SignatureStore::new(Arc::clone(&pool)));
        let metrics_writer = Arc::new(lapwingd::metrics::MetricsWriter::spawn(Arc::clone(&pool)));
        let state = lapwingd::api::ApiState {
            version: version.clone(),
            port,
            listen_allow_lan,
            catalog: Arc::clone(&catalog),
            admin_token: admin_token.clone(),
            master_key: Arc::clone(&master_key),
            paused: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pool: Arc::clone(&pool),
            data_dir: data_dir.clone(),
            device: Arc::clone(&device),
            write_lock: Arc::new(std::sync::Mutex::new(())),
            upstream_client: client.clone(),
            router: router_state,
            signatures,
            metrics: Arc::clone(&metrics_writer),
            shutdown_tx,
        };
        let app = lapwingd::api::build_router(state, Arc::clone(&tracker));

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

        let control_display = control::control_endpoint_display(&paths::control_socket_path(&data_dir));
        eprintln!("[lapwingd] listening on {addr} (control {control_display})");
        if open_dashboard {
            let url = format!("http://{addr}/");
            if let Err(e) = lapwingd::misc_api::spawn_open_external(&url) {
                eprintln!("[lapwingd] warn: could not open dashboard {url}: {e}");
            }
        } else if lapwingd::web_ui::has_web_ui() {
            eprintln!("[lapwingd] dashboard available at http://{addr}/");
        }
        let serve_result = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(graceful)
        .await;
        control_handle.abort();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            metrics_writer.shutdown(),
        )
        .await;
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
