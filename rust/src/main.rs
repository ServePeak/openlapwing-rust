//! lapwingd binary entrypoint.
//!
//! Startup (M1): parse args/env (`GATEWAY_DATA_DIR`, `PORT`), open the
//! SQLite split pool in place, load the `ArcSwap<CatalogSnapshot>`, build
//! the bounded tokio runtime (2 workers / 4 blocking / 10s keep-alive,
//! DESIGN §4; system libmalloc, no jemalloc), and serve `/api/health`.
//! flock / control.sock / ListenOrReclaim are wired in the next M1 commit;
//! the full HTTP API is M2.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use axum::{routing::get, Json, Router};
use serde::Serialize;

use lapwingd::catalog::{self, CatalogSnapshot};
use lapwingd::storage::StoragePool;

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

async fn health(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> Json<HealthResponse> {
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

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V" || a == "version") {
        println!("lapwingd {}", lapwingd::version::runtime_version());
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h" || a == "help") {
        println!("lapwingd — OpenLapwing gateway daemon (M1)\nUsage: lapwingd [--config <path>] [--version]");
        return;
    }

    let config_arg = parse_config_arg(&args);
    let data_dir = lapwingd::paths::resolve_data_dir(config_arg.as_deref());
    let port = lapwingd::paths::env_port();
    let version = lapwingd::version::runtime_version();

    let pool = StoragePool::open(&data_dir).expect("open storage pool");
    let snapshot = catalog::load_from_pool(&pool, &data_dir).expect("load catalog snapshot");
    eprintln!(
        "[lapwingd] catalog: {} providers, {} models, {} routes (db {})",
        snapshot.provider_count(),
        snapshot.model_count(),
        snapshot.route_count(),
        pool.db_path().display()
    );
    let catalog = Arc::new(ArcSwap::new(snapshot));

    // Bounded runtime per DESIGN §4 (idle RAM).
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(4)
        .thread_keep_alive(Duration::from_secs(10))
        .enable_all()
        .build()
        .expect("build tokio runtime");

    rt.block_on(async move {
        let state = AppState {
            version,
            port: port.to_string(),
            catalog,
        };
        let app = Router::new()
            .route("/api/health", get(health))
            .with_state(state);
        let addr = format!("127.0.0.1:{port}");
        let listener = tokio::net::TcpListener::bind(&addr).await.expect("bind 127.0.0.1");
        eprintln!("[lapwingd] listening on {addr}");
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .await
            .expect("serve");
    });
}
