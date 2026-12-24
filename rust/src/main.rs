//! lapwingd binary entrypoint.
//!
//! M1 scaffold: parse args/env, build the bounded tokio runtime
//! (2 workers / 4 blocking / 10s keep-alive, per DESIGN §4), and serve a
//! minimal `/api/health`. Storage, catalog, flock, control.sock and
//! ListenOrReclaim are wired in the following M1 commits; the full HTTP
//! API is M2.

use std::time::Duration;

use axum::{routing::get, Json, Router};
use serde::Serialize;

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: String,
    channel: &'static str,
    port: String,
    listen_port: String,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V" || a == "version") {
        println!("lapwingd {}", lapwingd::version::runtime_version());
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h" || a == "help") {
        println!("lapwingd — OpenLapwing gateway daemon (M1 scaffold)\nUsage: lapwingd [--config <path>] [--version]");
        return;
    }

    let port = lapwingd::paths::env_port();
    let version = lapwingd::version::runtime_version();
    let channel = lapwingd::version::version_channel(&version);

    // Bounded runtime per DESIGN §4 (idle RAM): 2 workers, 4 blocking,
    // 10s thread keep-alive. NO jemalloc: default system libmalloc.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(4)
        .thread_keep_alive(Duration::from_secs(10))
        .enable_all()
        .build()
        .expect("build tokio runtime");

    rt.block_on(async move {
        let port_s = port.to_string();
        let app = Router::new().route(
            "/api/health",
            get(move || {
                let version = version.clone();
                let channel = channel;
                let port_s = port_s.clone();
                async move {
                    Json(HealthResponse {
                        status: "ok",
                        version,
                        channel,
                        port: port_s.clone(),
                        listen_port: port_s,
                    })
                }
            }),
        );
        let addr = format!("127.0.0.1:{port}");
        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .expect("bind 127.0.0.1");
        eprintln!("[lapwingd] listening on {addr} (M1 scaffold)");
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .await
            .expect("serve");
    });
}
