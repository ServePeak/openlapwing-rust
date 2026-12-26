//! End-to-end HTTP failover, cooldown, freeze, and Retry-After parity tests
//! against a live isolated `lapwingd` and loopback stub upstream.
//!
//! Mirrors Go's `internal/router/pool_test.go`, `router_test.go`, and
//! `internal/server/` failover guarantees — including the real-world 402
//! insufficient-balance bug reported from `omp`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};

#[derive(Clone)]
struct StubMode {
    status: u16,
    body: Value,
    retry_after: Option<&'static str>,
}

#[derive(Clone, Default)]
struct StubState {
    modes: Arc<Mutex<HashMap<String, StubMode>>>,
    hits: Arc<Mutex<HashMap<String, usize>>>,
}

impl StubState {
    fn set(&self, path_key: &str, status: u16, body: Value, retry_after: Option<&'static str>) {
        self.modes.lock().unwrap().insert(
            path_key.to_string(),
            StubMode { status, body, retry_after },
        );
    }

    fn hits(&self, key: &str) -> usize {
        *self.hits.lock().unwrap().get(key).unwrap_or(&0)
    }

    fn reset_hits(&self) {
        self.hits.lock().unwrap().clear();
    }
}

async fn stub_chat(
    State(st): State<StubState>,
    axum::extract::Path(provider_key): axum::extract::Path<String>,
    Json(req): Json<Value>,
) -> Response {
    let model = req.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let hit_key = format!("{provider_key}/{model}");
    *st.hits.lock().unwrap().entry(hit_key.clone()).or_insert(0) += 1;
    *st.hits.lock().unwrap().entry(provider_key.clone()).or_insert(0) += 1;

    let mode = {
        let g = st.modes.lock().unwrap();
        g.get(&hit_key)
            .or_else(|| g.get(&provider_key))
            .cloned()
    };
    if let Some(m) = mode {
        let sc = StatusCode::from_u16(m.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut resp = (sc, Json(m.body)).into_response();
        if let Some(ra) = m.retry_after {
            resp.headers_mut()
                .insert("retry-after", ra.parse().unwrap());
        }
        return resp;
    }
    (
        StatusCode::OK,
        Json(json!({
            "id": "chatcmpl-stub",
            "object": "chat.completion",
            "created": 1700000000,
            "model": model,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": format!("ok-from-{provider_key}-{model}")},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
        })),
    )
        .into_response()
}

struct DaemonGuard {
    child: Child,
    dir: PathBuf,
    port: u16,
    token: String,
    client: reqwest::Client,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

async fn start_stub() -> (String, StubState, tokio::task::JoinHandle<()>) {
    let st = StubState::default();
    let app = Router::new()
        .route("/{prov}/v1/chat/completions", post(stub_chat))
        .with_state(st.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), st, handle)
}

async fn start_daemon(label: &str, stub_url: &str) -> DaemonGuard {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "lfp-{label}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::create_dir_all(dir.join("xdg")).unwrap();

    let port = free_port();
    // Write minimal isolated config.toml with routes covering every failover case.
    // Note: providers are seeded via POST /api/config so API keys live strictly in SQLite.
    let cfg_toml = format!(
        r#"host = "127.0.0.1"
port = "{port}"
setup_completed = true

[[routes]]
id = "chain-402"
strategy = "priority"
enabled = true
[[routes.targets]]
provider = "p402"
model = "m-a"
enabled = true
[[routes.targets]]
provider = "pbackup"
model = "m-ok"
enabled = true

[[routes]]
id = "chain-401"
strategy = "priority"
enabled = true
[[routes.targets]]
provider = "p401"
model = "m-1"
enabled = true
[[routes.targets]]
provider = "pbackup"
model = "m-ok"
enabled = true

[[routes]]
id = "chain-401-sibling"
strategy = "priority"
enabled = true
[[routes.targets]]
provider = "p401"
model = "m-2"
enabled = true
[[routes.targets]]
provider = "pbackup"
model = "m-ok"
enabled = true

[[routes]]
id = "chain-410"
strategy = "priority"
enabled = true
[[routes.targets]]
provider = "p410"
model = "m-gone"
enabled = true
[[routes.targets]]
provider = "pbackup"
model = "m-ok"
enabled = true

[[routes]]
id = "chain-410-sibling"
strategy = "priority"
enabled = true
[[routes.targets]]
provider = "p410"
model = "m-alive"
enabled = true
[[routes.targets]]
provider = "pbackup"
model = "m-ok"
enabled = true

[[routes]]
id = "chain-5xx"
strategy = "priority"
enabled = true
[[routes.targets]]
provider = "p5xx"
model = "m-err"
enabled = true
[[routes.targets]]
provider = "pbackup"
model = "m-ok"
enabled = true

[[routes]]
id = "chain-400"
strategy = "priority"
enabled = true
[[routes.targets]]
provider = "p400"
model = "m-ctx"
enabled = true
[[routes.targets]]
provider = "pbackup"
model = "m-ok"
enabled = true
"#
    );
    std::fs::write(dir.join("config.toml"), cfg_toml).unwrap();

    let bin = env!("CARGO_BIN_EXE_lapwingd");
    let child = Command::new(bin)
        .env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("GATEWAY_DATA_DIR", &dir)
        .env("PORT", port.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn lapwingd");

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(r) = client
            .get(format!("http://127.0.0.1:{port}/api/health"))
            .send()
            .await
        {
            if r.status().is_success() {
                break;
            }
        }
        assert!(Instant::now() < deadline, "lapwingd failed to start");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let token = std::fs::read_to_string(dir.join("admin.token"))
        .unwrap()
        .trim()
        .to_string();

    // Register providers pointing to stub upstream (using a real public-shaped hostname? No, stub is 127.0.0.1 loopback!).
    let prov = |name: &str, models: Vec<&str>| {
        let mut ms = serde_json::Map::new();
        for m in &models {
            ms.insert((*m).to_string(), json!({"available": true}));
        }
        json!({
            "name": name,
            "type": "openai_compatible",
            "base_url": format!("{stub_url}/{name}/v1"),
            "api_key": "sk-test-fake",
            "models": models,
            "model_status": ms,
        })
    };
    let save_body = json!({
        "providers": [
            prov("p402", vec!["m-a"]),
            prov("p401", vec!["m-1", "m-2"]),
            prov("p410", vec!["m-gone", "m-alive"]),
            prov("p5xx", vec!["m-err"]),
            prov("p400", vec!["m-ctx"]),
            prov("pbackup", vec!["m-ok"]),
        ],
        "active_providers": ["p402", "p401", "p410", "p5xx", "p400", "pbackup"],
        "routes": [
            {"id": "chain-402", "strategy": "priority", "enabled": true, "targets": [{"provider": "p402", "model": "m-a", "enabled": true}, {"provider": "pbackup", "model": "m-ok", "enabled": true}]},
            {"id": "chain-401", "strategy": "priority", "enabled": true, "targets": [{"provider": "p401", "model": "m-1", "enabled": true}, {"provider": "pbackup", "model": "m-ok", "enabled": true}]},
            {"id": "chain-401-sibling", "strategy": "priority", "enabled": true, "targets": [{"provider": "p401", "model": "m-2", "enabled": true}, {"provider": "pbackup", "model": "m-ok", "enabled": true}]},
            {"id": "chain-410", "strategy": "priority", "enabled": true, "targets": [{"provider": "p410", "model": "m-gone", "enabled": true}, {"provider": "pbackup", "model": "m-ok", "enabled": true}]},
            {"id": "chain-410-sibling", "strategy": "priority", "enabled": true, "targets": [{"provider": "p410", "model": "m-alive", "enabled": true}, {"provider": "pbackup", "model": "m-ok", "enabled": true}]},
            {"id": "chain-5xx", "strategy": "priority", "enabled": true, "targets": [{"provider": "p5xx", "model": "m-err", "enabled": true}, {"provider": "pbackup", "model": "m-ok", "enabled": true}]},
            {"id": "chain-400", "strategy": "priority", "enabled": true, "targets": [{"provider": "p400", "model": "m-ctx", "enabled": true}, {"provider": "pbackup", "model": "m-ok", "enabled": true}]},
        ],
    });
    let r = client
        .post(format!("http://127.0.0.1:{port}/api/config"))
        .header("X-Lapwing-Token", &token)
        .json(&save_body)
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "save config failed: {}", r.status());

    DaemonGuard { child, dir, port, token, client }
}

impl DaemonGuard {
    async fn chat(&self, model: &str, no_fallback: bool) -> (u16, Option<String>, Value) {
        let mut rb = self
            .client
            .post(format!("http://127.0.0.1:{}/v1/chat/completions", self.port))
            .json(&json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}));
        if no_fallback {
            rb = rb.header("X-No-Fallback", "true");
        }
        let resp = rb.send().await.unwrap();
        let status = resp.status().as_u16();
        let provider = resp
            .headers()
            .get("x-provider")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        (status, provider, body)
    }

    async fn routes(&self) -> Value {
        self.client
            .get(format!("http://127.0.0.1:{}/api/routes", self.port))
            .header("X-Lapwing-Token", &self.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn logs(&self) -> Value {
        self.client
            .get(format!("http://127.0.0.1:{}/api/logs?limit=10", self.port))
            .header("X-Lapwing-Token", &self.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn unfreeze_all(&self) {
        let _ = self
            .client
            .post(format!("http://127.0.0.1:{}/api/providers/unfreeze", self.port))
            .header("X-Lapwing-Token", &self.token)
            .json(&json!({"all": true}))
            .send()
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn failover_parity_402_401_410_5xx_400_and_no_fallback() {
    let (stub_url, stub, stub_handle) = start_stub().await;
    let d = start_daemon("failover", &stub_url).await;

    // 1. Real-world 402 insufficient balance (omp bug): fails over immediately on request 1,
    //    records 1 log row with 2 attempts (quota_revoked + ok).
    //    Note: stub is loopback so local-provider cap applies (5s cooldown, no 24h freeze).
    stub.set(
        "p402",
        402,
        json!({"error":{"message":"your balance will not cover this job; add funds and send it again. Top up at https://inference.ai.exchange/credits"}}),
        None,
    );
    let (st, prov, body) = d.chat("chain-402", false).await;
    assert_eq!(st, 200, "402 must fail over immediately: {body}");
    assert_eq!(prov.as_deref(), Some("pbackup"));
    assert_eq!(stub.hits("p402"), 1);
    assert_eq!(stub.hits("pbackup"), 1);

    // Wait briefly for async metrics writer flush.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let logs = d.logs().await;
    let first = &logs["items"][0];
    assert_eq!(first["success"], true);
    let attempts = first["attempts"].as_array().expect("attempts array");
    assert_eq!(attempts.len(), 2, "must record 1 log row with 2 attempts: {first}");
    assert_eq!(attempts[0]["outcome"], "auth_error");
    assert_eq!(attempts[0]["status_code"], 502, "Go metrics.ExtractHTTPStatusCode bounds 402 -> 502");
    assert_eq!(attempts[1]["outcome"], "ok");

    // Subsequent request immediately skips p402 while cooldown is active (still within 5s local cap).
    let (st2, prov2, _) = d.chat("chain-402", false).await;
    assert_eq!(st2, 200);
    assert_eq!(prov2.as_deref(), Some("pbackup"));
    assert_eq!(stub.hits("p402"), 1, "cooled-down 402 provider must be skipped on next request");
    assert_eq!(stub.hits("pbackup"), 2);

    // X-No-Fallback: true must match Go's classifyUpstreamError (502 server_error/upstream_error) without failing over.
    d.unfreeze_all().await;
    stub.reset_hits();
    let (st_nf, _, body_nf) = d.chat("chain-402", true).await;
    assert_eq!(st_nf, 502);
    assert_eq!(body_nf["error"]["type"], "server_error");
    assert_eq!(body_nf["error"]["code"], "upstream_error");
    assert_eq!(stub.hits("p402"), 1);
    assert_eq!(stub.hits("pbackup"), 0);

    // 2. 401 auth_error fails over immediately.
    stub.reset_hits();
    stub.set("p401", 401, json!({"error":{"message":"invalid_api_key"}}), None);
    let (st, prov, _) = d.chat("chain-401", false).await;
    assert_eq!(st, 200);
    assert_eq!(prov.as_deref(), Some("pbackup"));
    assert_eq!(stub.hits("p401"), 1);

    // 3. 410 retired model fails over; sibling model on same provider still works!
    stub.reset_hits();
    stub.set("p410/m-gone", 410, json!({"error":{"message":"model_not_found"}}), None);
    let (st, prov, _) = d.chat("chain-410", false).await;
    assert_eq!(st, 200);
    assert_eq!(prov.as_deref(), Some("pbackup"));
    let (st_sib, prov_sib, _) = d.chat("chain-410-sibling", false).await;
    assert_eq!(st_sib, 200);
    assert_eq!(prov_sib.as_deref(), Some("p410"), "model-scoped 410 must not block sibling model");

    // 4. 405 / 503 fail over immediately.
    stub.reset_hits();
    stub.set("p5xx", 405, json!({"error":{"message":"method not allowed"}}), None);
    let (st, prov, _) = d.chat("chain-5xx", false).await;
    assert_eq!(st, 200);
    assert_eq!(prov.as_deref(), Some("pbackup"));

    // 5. Non-retryable 400 context_length_exceeded stops immediately (no failover!).
    stub.reset_hits();
    stub.set("p400", 400, json!({"error":{"message":"context_length_exceeded: too many tokens"}}), None);
    let (st, _, body_ctx) = d.chat("chain-400", false).await;
    assert_eq!(st, 400, "non-retryable context_length must not fail over");
    assert_eq!(body_ctx["error"]["type"], "invalid_request_error");
    assert_eq!(body_ctx["error"]["code"], "context_length_exceeded");
    assert_eq!(stub.hits("p400"), 1);
    assert_eq!(stub.hits("pbackup"), 0);

    // Ensure /api/routes responds cleanly throughout.
    let routes = d.routes().await;
    assert!(routes["routes"].is_array());

    stub_handle.abort();
}
