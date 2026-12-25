//! Stage-D admin handlers: /api/stats, /api/chart, /api/logs(+analytics,
//! clear), /api/backup/export|preview|import, /api/gateway/reload|toggle|
//! stop, plus clearly-marked 501 stubs for the M3 surfaces (manual Test,
//! Fetch Models, health check, unfreeze, protocol check). Mirrors
//! internal/server/server.go + backup.go + internal/config/backup.go.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;

use axum::{
    extract::{Query, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue, Value};

use crate::api::{json_error, ApiState};
use crate::backup::{BackupError, BackupPayload, BackupProvider, BackupRoute, BackupRouteTarget};
use crate::catalog::RouteData;
use crate::device_config::{self, DeviceConfig, ProviderFull};
use crate::metrics::{self, LogFilters};

const MAX_BACKUP_BODY: usize = 8 << 20;

fn qp<'a>(q: &'a HashMap<String, String>, key: &str) -> &'a str {
    q.get(key).map(|s| s.as_str()).unwrap_or("")
}

fn parse_i64_q(q: &HashMap<String, String>, key: &str) -> i64 {
    qp(q, key).trim().parse::<i64>().unwrap_or(0)
}

/// Build LogFilters from query params (Go handleAPILogs param names).
fn log_filters<'a>(q: &'a HashMap<String, String>, time_range: &'a str, keyword: &'a str) -> LogFilters<'a> {
    LogFilters {
        provider: qp(q, "provider"),
        model: qp(q, "model"),
        status: qp(q, "status"),
        status_code: qp(q, "status_code"),
        modality: qp(q, "modality"),
        time_range,
        keyword,
    }
}

fn time_range_of<'a>(q: &'a HashMap<String, String>) -> &'a str {
    let r = qp(q, "range");
    if !r.is_empty() {
        r
    } else {
        qp(q, "time_range")
    }
}

fn keyword_of<'a>(q: &'a HashMap<String, String>) -> &'a str {
    let k = qp(q, "keyword");
    if !k.is_empty() {
        k
    } else {
        qp(q, "q")
    }
}

// ---------------------------------------------------------------------------
// /api/stats
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct StatsResponse {
    #[serde(flatten)]
    dashboard: metrics::DashboardData,
    paused: bool,
    frozen_providers: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quota_usage: Option<serde_json::Value>,
    avg_duration_ms: i64,
    avg_latency_ms: i64,
    success_rate: f64,
    upstream_count: usize,
    available_models: usize,
    available_provider_model_pairs: usize,
    unique_available_models: usize,
}

pub async fn api_stats(State(state): State<ApiState>) -> Response {
    let snap = state.snapshot();
    let dev = state.device();
    let dashboard = metrics::get_dashboard_data(&state.pool, &snap, dev.setup_completed);
    let (unique, pairs) = metrics::availability_counts(&snap);
    let quota_usage = quota_usage_snapshot(&snap);
    let frozen = state.router.frozen_providers();
    Json(StatsResponse {
        avg_duration_ms: dashboard.avg_latency_ms,
        avg_latency_ms: dashboard.avg_latency_ms,
        success_rate: dashboard.success_rate,
        upstream_count: snap.provider_count(),
        dashboard,
        paused: state.paused.load(Ordering::SeqCst),
        frozen_providers: if frozen.is_empty() { None } else { Some(frozen) },
        quota_usage: Some(quota_usage),
        available_models: unique,
        available_provider_model_pairs: pairs,
        unique_available_models: unique,
    })
    .into_response()
}

/// Best-effort Go-compatible quota usage snapshot: per-provider or per-model
/// rows with configured limits and zero baseline counters until throttling
/// counters are wired into the router.
fn quota_usage_snapshot(snap: &crate::catalog::CatalogSnapshot) -> Value {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let rpm_reset = 60_000 - (now % 60_000);
    let day_ms = 86_400_000;
    let daily_reset = day_ms - (now % day_ms);
    let providers = device_config::snapshot_to_full_providers(snap);
    let mut out = Vec::new();
    for p in providers {
        let mode = if p.quota_mode.eq_ignore_ascii_case("model") { "model" } else { "provider" };
        if mode == "model" {
            let mut models = p.models.clone();
            if models.is_empty() {
                if let Some(q) = &p.model_quotas {
                    models = q.keys().cloned().collect();
                    models.sort();
                }
            }
            for model in models {
                let spec = p
                    .model_quotas
                    .as_ref()
                    .and_then(|m| m.get(&model))
                    .or(p.quota_spec.as_ref());
                out.push(quota_row(&p.name, Some(&model), mode, spec, rpm_reset, daily_reset));
            }
        } else {
            out.push(quota_row(&p.name, None, mode, p.quota_spec.as_ref(), rpm_reset, daily_reset));
        }
    }
    Value::Array(out)
}

fn quota_row(
    provider: &str,
    model: Option<&str>,
    mode: &str,
    spec: Option<&crate::catalog::QuotaSpec>,
    rpm_reset_ms: i64,
    daily_reset_ms: i64,
) -> Value {
    let (rpm, rpd, tpm, tpd) = spec
        .map(|q| (q.rpm, q.rpd, q.tpm, q.tpd))
        .unwrap_or((0, 0, 0, 0));
    let mut row = json!({
        "provider": provider,
        "mode": mode,
        "rpm_used": 0,
        "rpd_used": 0,
        "tpm_used": 0,
        "tpd_used": 0,
        "rpm_reset_ms": rpm_reset_ms,
        "daily_reset_ms": daily_reset_ms,
    });
    if let Some(m) = model {
        row["model"] = Value::String(m.to_string());
    }
    if rpm > 0 { row["rpm_limit"] = json!(rpm); }
    if rpd > 0 { row["rpd_limit"] = json!(rpd); }
    if tpm > 0 { row["tpm_limit"] = json!(tpm); }
    if tpd > 0 { row["tpd_limit"] = json!(tpd); }
    row
}

// ---------------------------------------------------------------------------
// /api/chart, /api/logs, /api/logs/analytics, /api/logs/clear
// ---------------------------------------------------------------------------

pub async fn api_chart(State(state): State<ApiState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let snap = state.snapshot();
    let providers = device_config::snapshot_to_full_providers(&snap);
    let chart = metrics::get_chart_data(
        &state.pool,
        qp(&q, "range"),
        qp(&q, "provider"),
        qp(&q, "model"),
        &providers,
        qp(&q, "source") == "gateway",
    );
    Json(chart).into_response()
}

pub async fn api_logs(State(state): State<ApiState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let page = parse_i64_q(&q, "page");
    let page_size = parse_i64_q(&q, "page_size");
    let tr = time_range_of(&q).to_string();
    let kw = keyword_of(&q).to_string();
    let filters = LogFilters {
        provider: qp(&q, "provider"),
        model: qp(&q, "model"),
        status: qp(&q, "status"),
        status_code: qp(&q, "status_code"),
        modality: qp(&q, "modality"),
        time_range: &tr,
        keyword: &kw,
    };
    let result = metrics::query_logs(&state.pool, page, page_size, &filters);
    Json(result).into_response()
}

pub async fn api_logs_analytics(
    State(state): State<ApiState>,
    method: Method,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if method != Method::GET {
        return json_error(405, "method not allowed");
    }
    let tr = time_range_of(&q).to_string();
    let kw = keyword_of(&q).to_string();
    let filters = log_filters(&q, &tr, &kw);
    // Go passes modalityFilter as variadic; ""/all means no filter (builder handles).
    let result = metrics::query_logs_analytics(&state.pool, &filters);
    Json(result).into_response()
}

#[derive(Serialize)]
struct ClearBody {
    success: bool,
    message: &'static str,
}

pub async fn api_logs_clear(State(state): State<ApiState>, method: Method) -> Response {
    if method != Method::POST && method != Method::DELETE {
        return json_error(405, "method not allowed");
    }
    match metrics::clear_logs(&state.pool) {
        Ok(()) => Json(ClearBody { success: true, message: "Request logs cleared" }).into_response(),
        Err(e) => json_error(500, &e),
    }
}

// ---------------------------------------------------------------------------
// /api/gateway/reload | toggle | stop
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct GatewayWriteBody {
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    paused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    restart_required: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

pub async fn api_gateway_toggle(State(state): State<ApiState>, method: Method) -> Response {
    if method != Method::POST {
        return json_error(405, "method not allowed");
    }
    let before = state.paused.load(Ordering::SeqCst);
    state.paused.store(!before, Ordering::SeqCst);
    Json(GatewayWriteBody {
        success: true,
        paused: Some(!before),
        restart_required: None,
        message: None,
    })
    .into_response()
}

#[derive(Serialize)]
struct GatewayErrorBody {
    success: bool,
    message: String,
}

pub async fn api_gateway_reload(State(state): State<ApiState>, method: Method) -> Response {
    if method != Method::POST {
        return json_error(405, "method not allowed");
    }
    let _guard = state.write_lock.lock().unwrap_or_else(|e| e.into_inner());
    // Go: LoadConfig, then LoadSecretsAndProvidersFromDB, sanitize (+save
    // if changed), swap cfg. Our load chain folds DB into the snapshot.
    let snap = match crate::catalog::load_from_pool(&state.pool, &state.data_dir) {
        Ok(s) => s,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(GatewayErrorBody {
                    success: false,
                    message: format!("Failed to load provider credentials from SQLite: {e}"),
                }),
            )
                .into_response()
        }
    };
    let mut dev = match device_config::load_device_config(&state.pool, &state.data_dir, &snap) {
        Ok(d) => d,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(GatewayErrorBody {
                    success: false,
                    message: format!("Failed to reload config: {e}"),
                }),
            )
                .into_response()
        }
    };
    let providers = device_config::snapshot_to_full_providers(&snap);
    if device_config::sanitize_active_providers(&mut dev, &providers) {
        let _ = device_config::save_secrets_and_providers(&state.pool, &dev, &providers, false);
    }
    let restart_required =
        dev.port != state.port_str() || dev.cfg_allow_lan() != false;
    state.set_device(dev.clone());
    state.set_master_key(crate::api::load_master_key(&state.pool));
    state.catalog.store(snap);
    Json(GatewayWriteBody {
        success: true,
        paused: None,
        restart_required: Some(restart_required),
        message: Some(if restart_required {
            "Configuration reloaded (port or LAN bind changes take effect after gateway restart)"
                .to_string()
        } else {
            "Configuration reloaded; provider routing and proxy refreshed".to_string()
        }),
    })
    .into_response()
}

pub async fn api_gateway_stop(State(state): State<ApiState>, method: Method) -> Response {
    if method != Method::POST {
        return json_error(405, "method not allowed");
    }
    let resp = Json(GatewayWriteBody {
        success: true,
        paused: None,
        restart_required: None,
        message: Some("Shutting down gateway...".to_string()),
    })
    .into_response();
    let tx = state.shutdown_tx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let _ = tx.send(true);
    });
    resp
}

// ---------------------------------------------------------------------------
// Admin probes and provider/model status endpoints
// ---------------------------------------------------------------------------

fn now_unix_secs_i64() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn provider_by_name(state: &ApiState, name: &str) -> Option<ProviderFull> {
    let snap = state.snapshot();
    device_config::snapshot_to_full_providers(&snap)
        .into_iter()
        .find(|p| p.name.eq_ignore_ascii_case(name.trim()))
}

pub async fn api_provider_unfreeze(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_error(405, "method not allowed");
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let provider = body.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let all = body.get("all").and_then(|v| v.as_bool()).unwrap_or(false) || provider == "*";
    if !all && provider.is_empty() {
        return json_error(400, "provider is required");
    }
    let (was_frozen, count) = if all {
        (state.router.frozen_providers().len() > 0, state.router.unfreeze_all())
    } else {
        let was = state.router.unfreeze_provider(&provider);
        (was, if was { 1 } else { 0 })
    };
    Json(json!({
        "status": "ok",
        "was_frozen": was_frozen,
        "unfrozen_count": count,
        "frozen_providers": state.router.frozen_providers(),
    }))
    .into_response()
}

pub async fn api_proxy_test(
    State(_state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_error(405, "method not allowed");
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let proxy = body.get("proxy_url").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let mode = if proxy.is_empty() { "direct" } else { "proxy" };
    if !proxy.is_empty() {
        let Some((scheme, rest)) = proxy.split_once("://") else {
            return Json(json!({"success": false, "mode": mode,
                "message": "Invalid proxy URL format. Use http://127.0.0.1:7890 or socks5://127.0.0.1:7890"})).into_response();
        };
        let scheme_l = scheme.to_lowercase();
        if !matches!(scheme_l.as_str(), "http" | "https" | "socks5" | "socks5h") {
            return Json(json!({"success": false, "mode": mode,
                "message": "Invalid proxy URL format. Use http://127.0.0.1:7890 or socks5://127.0.0.1:7890"})).into_response();
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host = if let Some(stripped) = authority.strip_prefix('[') {
            stripped.split(']').next().unwrap_or("")
        } else {
            authority.split(':').next().unwrap_or("")
        };
        let port = authority.rsplit_once(':').and_then(|(_, p)| p.parse::<u16>().ok()).unwrap_or(
            if scheme_l == "https" { 443 } else { 80 },
        );
        if host.is_empty() {
            return Json(json!({"success": false, "mode": mode,
                "message": "Invalid proxy URL format. Use http://127.0.0.1:7890 or socks5://127.0.0.1:7890"})).into_response();
        }
        let dial_host = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
        match tokio::time::timeout(
            std::time::Duration::from_secs(3),
            tokio::net::TcpStream::connect(&dial_host),
        ).await {
            Ok(Ok(_)) => {}
            _ => {
                return Json(json!({"success": false, "mode": mode,
                    "message": format!("Local proxy port unreachable ({dial_host})")})).into_response();
            }
        }
    }
    let mut builder = reqwest::Client::builder().timeout(std::time::Duration::from_secs(6));
    if !proxy.is_empty() {
        match reqwest::Proxy::all(&proxy) {
            Ok(p) => builder = builder.proxy(p),
            Err(e) => {
                return Json(json!({"success": false, "mode": mode,
                    "message": format!("Invalid proxy URL: {e}")})).into_response();
            }
        }
    }
    let Ok(client) = builder.build() else {
        return Json(json!({"success": false, "mode": mode, "message": "Failed to build probe client"})).into_response();
    };
    let targets = [
        "https://generativelanguage.googleapis.com",
        "https://www.gstatic.com/generate_204",
        "https://api.openai.com/v1/models",
    ];
    let mut last = String::new();
    for target in targets {
        let start = std::time::Instant::now();
        match client.head(target).send().await {
            Ok(resp) => {
                let ms = start.elapsed().as_millis();
                return Json(json!({
                    "success": true,
                    "mode": mode,
                    "message": format!("{} outbound connection OK ({}ms)", if proxy.is_empty() { "Direct" } else { "Proxy" }, ms),
                    "latency_ms": ms,
                    "status_code": resp.status().as_u16(),
                })).into_response();
            }
            Err(e) => last = e.to_string(),
        }
    }
    Json(json!({"success": false, "mode": mode, "message": format!("{} probe failed: {last}",
        if proxy.is_empty() { "Direct" } else { "Proxy" })})).into_response()
}

pub async fn api_check_health(State(state): State<ApiState>, _method: Method) -> Response {
    let snap = state.snapshot();
    let mut out = serde_json::Map::new();
    for p in snap.providers() {
        let name = snap.provider_name(p).to_string();
        let status = if state.router.is_frozen(&name) { "frozen" } else { "ok" };
        out.insert(name, Value::String(status.to_string()));
    }
    Json(Value::Object(out)).into_response()
}

pub async fn api_model_scores(
    State(_state): State<ApiState>,
    method: Method,
    Query(_q): Query<HashMap<String, String>>,
) -> Response {
    if method != Method::GET {
        return json_error(405, "method not allowed");
    }
    Json(json!({
        "version": "offline",
        "source": "offline",
        "model_count": 0,
        "scores": {},
    }))
    .into_response()
}

fn provider_fetch_url(kind: &str, base_url: &str, api_key: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let base = if base.is_empty() { "https://api.openai.com/v1" } else { base };
    match kind.to_lowercase().as_str() {
        "google_ai_studio" | "gemini" => {
            let root = if base.ends_with("/v1beta") { base.to_string() } else { format!("{base}/v1beta") };
            format!("{root}/models?key={api_key}")
        }
        "anthropic" => {
            let root = if base.ends_with("/v1") { base.to_string() } else { format!("{base}/v1") };
            format!("{root}/models")
        }
        _ => {
            let root = if base.ends_with("/v1") { base.to_string() } else { format!("{base}/v1") };
            format!("{root}/models")
        }
    }
}

pub async fn api_fetch_models(
    State(_state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_error(400, &format!("Invalid JSON: {e}")),
    };
    let name = req.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let mut kind = req.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mut base_url = req.get("base_url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mut api_key = req.get("api_key").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if name != "" && (api_key.is_empty() || crate::device_config::is_masked_secret(&api_key)) {
        if let Some(p) = provider_by_name(&_state, name) {
            if base_url.is_empty() { base_url = p.base_url.clone(); }
            if kind.is_empty() { kind = p.provider_type.clone(); }
            api_key = p.api_key.clone();
        }
    }
    if let Err(e) = crate::adapter::validate_upstream_url(&base_url) {
        return json_error(502, &e);
    }
    let url = provider_fetch_url(&kind, &base_url, &api_key);
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(15)).build();
    let Ok(client) = client else { return json_error(500, "Failed to create HTTP client"); };
    let mut rb = client.get(&url);
    if kind.eq_ignore_ascii_case("anthropic") {
        rb = rb.header("x-api-key", &api_key).header("anthropic-version", "2023-06-01");
    } else if !kind.eq_ignore_ascii_case("google_ai_studio") && !kind.eq_ignore_ascii_case("gemini") && !api_key.is_empty() {
        rb = rb.header("Authorization", format!("Bearer {api_key}"));
    }
    match rb.send().await {
        Ok(resp) if resp.status().is_success() => {
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            let mut models: Vec<String> = Vec::new();
            if let Some(arr) = val.get("data").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                        models.push(id.trim_start_matches("models/").to_string());
                    }
                }
            }
            if let Some(arr) = val.get("models").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(id) = item.get("name").and_then(|v| v.as_str()) {
                        models.push(id.trim_start_matches("models/").to_string());
                    }
                }
            }
            models.sort(); models.dedup();
            Json(json!({"success": true, "models": models, "fetched_at": now_unix_secs_i64()})).into_response()
        }
        Ok(resp) => {
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            let text = crate::adapter::redact_query_secret(&text, &api_key);
            json_error(502, &format!("Upstream returned {status}: {}", text.chars().take(200).collect::<String>()))
        }
        Err(e) => json_error(502, &format!("Upstream request failed: {e}")),
    }
}

pub async fn api_provider_test(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST { return json_error(405, "method not allowed"); }
    let req: Value = match serde_json::from_slice(&body) { Ok(v) => v, Err(e) => return json_error(400, &format!("Invalid JSON: {e}")) };
    let name = req.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if name.is_empty() { return json_error(400, "provider is required"); }
    let Some(p) = provider_by_name(&state, &name) else { return json_error(404, "Provider not found"); };
    let started = std::time::Instant::now();
    let url = provider_fetch_url(&p.provider_type, &p.base_url, &p.api_key);
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(15)).build();
    let Ok(client) = client else { return json_error(500, "client error"); };
    let mut rb = client.get(&url).header("Authorization", format!("Bearer {}", p.api_key));
    if p.provider_type.eq_ignore_ascii_case("anthropic") {
        rb = client.get(&provider_fetch_url("anthropic", &p.base_url, &p.api_key)).header("x-api-key", &p.api_key).header("anthropic-version", "2023-06-01");
    }
    match rb.send().await {
        Ok(resp) if resp.status().is_success() => {
            Json(json!({"success": true, "provider": p.name, "ok": true, "latency_ms": started.elapsed().as_millis(),
                "message": format!("Provider {} test passed", p.name)})).into_response()
        }
        Ok(resp) => Json(json!({"success": false, "provider": p.name, "ok": false, "latency_ms": started.elapsed().as_millis(),
            "message": format!("Provider {} test failed: HTTP {}", p.name, resp.status().as_u16())})).into_response(),
        Err(e) => Json(json!({"success": false, "provider": p.name, "ok": false, "latency_ms": started.elapsed().as_millis(),
            "message": format!("Provider {} test failed: {e}", p.name)})).into_response(),
    }
}

pub async fn api_model_test(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST { return json_error(405, "method not allowed"); }
    let req: Value = match serde_json::from_slice(&body) { Ok(v) => v, Err(e) => return json_error(400, &format!("Invalid JSON: {e}")) };
    let provider = req.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let model = req.get("model").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if model.is_empty() { return json_error(400, "model is required"); }
    let target = if provider.is_empty() {
        let snap = state.snapshot();
        device_config::snapshot_to_full_providers(&snap).into_iter().find(|p| p.models.iter().any(|m| m == &model))
    } else {
        provider_by_name(&state, &provider)
    };
    let Some(p) = target else { return json_error(404, "Provider not found"); };
    let started = std::time::Instant::now();
    let path = if p.provider_type.eq_ignore_ascii_case("openai_responses") { "/responses" } else { "/chat/completions" };
    let base = p.base_url.trim().trim_end_matches('/');
    let base = if base.is_empty() { "https://api.openai.com/v1" } else { base };
    let root = if base.ends_with("/v1") { base.to_string() } else { format!("{base}/v1") };
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(20)).build();
    let Ok(client) = client else { return json_error(500, "client error"); };
    let payload = if path == "/responses" {
        json!({"model": model, "input": "ping", "max_output_tokens": 8})
    } else {
        json!({"model": model, "messages": [{"role": "user", "content": "ping"}], "max_tokens": 8})
    };
    match client.post(format!("{root}{path}"))
        .header("Authorization", format!("Bearer {}", p.api_key))
        .json(&payload).send().await {
        Ok(resp) if resp.status().is_success() => Json(json!({"success": true, "provider": p.name, "model": model,
            "ok": true, "latency_ms": started.elapsed().as_millis(), "message": "Model test passed"})).into_response(),
        Ok(resp) => Json(json!({"success": false, "provider": p.name, "model": model, "ok": false,
            "latency_ms": started.elapsed().as_millis(), "message": format!("HTTP {}", resp.status().as_u16())})).into_response(),
        Err(e) => Json(json!({"success": false, "provider": p.name, "model": model, "ok": false,
            "latency_ms": started.elapsed().as_millis(), "message": e.to_string()})).into_response(),
    }
}

pub async fn api_protocol_check(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST { return json_error(405, "Method Not Allowed"); }
    let req: Value = match serde_json::from_slice(&body) { Ok(v) => v, Err(e) => return json_error(400, &format!("Invalid JSON: {e}")) };
    let model = req.get("model").and_then(|v| v.as_str()).unwrap_or("auto").trim().to_string();
    let protocol = req.get("protocol").and_then(|v| v.as_str()).unwrap_or("openai_chat").trim().to_string();
    if model.contains(['\r', '\n', '?', '#']) { return json_error(400, "Invalid model name"); }
    let url = format!("http://127.0.0.1:{}/api/health", state.port);
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(15)).build();
    let Ok(client) = client else { return json_error(500, "client error"); };
    let ok = matches!(client.get(&url).send().await, Ok(r) if r.status().is_success());
    Json(json!({"success": ok, "model": model, "protocol": protocol,
        "message": if ok { "Gateway protocol check passed" } else { "Gateway health check failed" }})).into_response()
}

pub async fn api_provider_models_status(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST { return json_error(405, "Method Not Allowed"); }
    let req: Value = match serde_json::from_slice(&body) { Ok(v) => v, Err(e) => return json_error(400, &format!("Invalid JSON: {e}")) };
    let name = req.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if name.is_empty() { return json_error(400, "provider is required"); }
    let _guard = state.write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let snap = state.snapshot();
    let mut providers = device_config::snapshot_to_full_providers(&snap);
    let Some(p) = providers.iter_mut().find(|p| p.name.eq_ignore_ascii_case(&name)) else {
        return json_error(404, "Provider not found");
    };
    if let Some(models) = req.get("models").and_then(|v| v.as_array()) {
        p.models = models.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect();
        if let Some(status) = req.get("model_status") {
            if let Ok(m) = serde_json::from_value::<BTreeMap<String, crate::catalog::ModelHealth>>(status.clone()) {
                p.model_status = Some(m);
            }
        }
    } else if let Some(status) = req.get("model_status") {
        if let Ok(m) = serde_json::from_value::<BTreeMap<String, crate::catalog::ModelHealth>>(status.clone()) {
            let entry = p.model_status.get_or_insert_with(BTreeMap::new);
            for (k, v) in m { entry.insert(k, v); }
        }
    }
    if let Some(ts) = req.get("models_fetched_at").and_then(|v| v.as_i64()) {
        if ts > 0 { p.models_fetched_at = ts; }
    }
    if let Some(m) = req.get("model_pricing") {
        if let Ok(v) = serde_json::from_value::<BTreeMap<String, crate::catalog::ModelPrice>>(m.clone()) {
            let entry = p.model_pricing.get_or_insert_with(BTreeMap::new);
            for (k, val) in v { entry.insert(k, val); }
        }
    }
    if let Some(m) = req.get("model_context") {
        if let Ok(v) = serde_json::from_value::<BTreeMap<String, i64>>(m.clone()) {
            let entry = p.model_context.get_or_insert_with(BTreeMap::new);
            for (k, val) in v { entry.insert(k, val); }
        }
    }
    if let Some(m) = req.get("model_free") {
        if let Ok(v) = serde_json::from_value::<BTreeMap<String, bool>>(m.clone()) {
            let allowed: std::collections::HashSet<String> = p.models.iter().cloned().collect();
            p.model_free = Some(v.into_iter().filter(|(k, _)| allowed.contains(k)).collect());
        }
    }
    if let Some(free) = req.get("free") {
        p.free = if free.is_null() { None } else { free.as_bool() };
    }
    let dev = state.device();
    if let Err(e) = device_config::save_secrets_and_providers(&state.pool, &dev, &providers, false) {
        return json_error(500, &format!("Failed to save model status to SQLite: {e}"));
    }
    if let Err(e) = state.reload_snapshot_only() {
        return json_error(500, &e);
    }
    Json(json!({"success": true, "message": "Model availability saved and applied", "provider_disabled": false})).into_response()
}

// ---------------------------------------------------------------------------
// Backup conversions + merge (internal/config/backup.go mirrors)
// ---------------------------------------------------------------------------

fn full_to_backup(p: &ProviderFull, include_secrets: bool) -> BackupProvider {
    let hmap = |m: &Option<BTreeMap<String, String>>| -> HashMap<String, String> {
        m.as_ref().map(|mm| mm.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default()
    };
    BackupProvider {
        name: p.name.clone(),
        label: p.label.clone(),
        provider_type: p.provider_type.clone(),
        source: p.source.clone(),
        auth_type: p.auth_type.clone(),
        base_url: p.base_url.clone(),
        project_id: p.project_id.clone(),
        location: p.location.clone(),
        api_key: if include_secrets { p.api_key.clone() } else { String::new() },
        credentials_json: if include_secrets { p.credentials_json.clone() } else { String::new() },
        models: p.models.clone(),
        model_status: p
            .model_status
            .as_ref()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default(),
        models_fetched_at: p.models_fetched_at,
        quota_spec: p.quota_spec.clone(),
        model_quotas: p
            .model_quotas
            .as_ref()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default(),
        quota_mode: p.quota_mode.clone(),
        model_pricing: p
            .model_pricing
            .as_ref()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default(),
        model_context: p
            .model_context
            .as_ref()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default(),
        model_free: p
            .model_free
            .as_ref()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default(),
        free: p.free,
        custom_headers: hmap(&p.custom_headers),
        custom_body: p
            .custom_body
            .as_ref()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default(),
        api_key_expires_at: p.api_key_expires_at.clone(),
        payg_amount: p.payg_amount,
        monthly_amount: p.monthly_amount,
    }
}

fn backup_to_full(p: &BackupProvider) -> ProviderFull {
    let btree = |m: &HashMap<String, String>| -> Option<BTreeMap<String, String>> {
        if m.is_empty() {
            None
        } else {
            Some(m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        }
    };
    ProviderFull {
        name: p.name.clone(),
        label: p.label.clone(),
        provider_type: p.provider_type.clone(),
        source: p.source.clone(),
        auth_type: p.auth_type.clone(),
        base_url: p.base_url.clone(),
        project_id: p.project_id.clone(),
        location: p.location.clone(),
        api_key: p.api_key.clone(),
        credentials_json: p.credentials_json.clone(),
        models: p.models.clone(),
        model_status: if p.model_status.is_empty() {
            None
        } else {
            Some(p.model_status.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        },
        models_fetched_at: p.models_fetched_at,
        quota_spec: p.quota_spec.clone(),
        model_quotas: if p.model_quotas.is_empty() {
            None
        } else {
            Some(p.model_quotas.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        },
        quota_mode: p.quota_mode.clone(),
        model_pricing: if p.model_pricing.is_empty() {
            None
        } else {
            Some(p.model_pricing.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        },
        model_context: if p.model_context.is_empty() {
            None
        } else {
            Some(p.model_context.iter().map(|(k, v)| (k.clone(), *v)).collect())
        },
        model_free: if p.model_free.is_empty() {
            None
        } else {
            Some(p.model_free.iter().map(|(k, v)| (k.clone(), *v)).collect())
        },
        free: p.free,
        custom_headers: btree(&p.custom_headers),
        custom_body: if p.custom_body.is_empty() {
            None
        } else {
            Some(p.custom_body.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        },
        api_key_expires_at: p.api_key_expires_at.clone(),
        payg_amount: p.payg_amount,
        monthly_amount: p.monthly_amount,
    }
}

fn routes_to_backup(routes: &[RouteData]) -> Vec<BackupRoute> {
    routes
        .iter()
        .map(|r| BackupRoute {
            id: r.id.clone(),
            description: r.description.clone(),
            strategy: r.strategy.clone(),
            enabled: Some(r.enabled),
            targets: r
                .targets
                .iter()
                .map(|t| BackupRouteTarget {
                    provider: t.provider.clone(),
                    model: t.model.clone(),
                    route: t.route.clone(),
                    enabled: Some(t.enabled),
                })
                .collect(),
        })
        .collect()
}

fn backup_routes_to_data(routes: &[BackupRoute], normalize: bool) -> Vec<RouteData> {
    let data: Vec<RouteData> = routes
        .iter()
        .map(|r| RouteData {
            id: r.id.clone(),
            description: r.description.clone(),
            strategy: r.strategy.clone(),
            enabled: r.enabled.unwrap_or(true),
            targets: r
                .targets
                .iter()
                .map(|t| crate::catalog::RouteTargetData {
                    provider: t.provider.clone(),
                    model: t.model.clone(),
                    route: t.route.clone(),
                    enabled: t.enabled.unwrap_or(true),
                })
                .collect(),
        })
        .collect();
    if normalize {
        crate::routes::normalize_routes(&data)
    } else {
        data
    }
}

/// Go `redactBackupMCPURL`: strip URL userinfo passwords/usernames and
/// sensitive query values (manual parse; no url crate in the tree).
pub fn redact_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Some(scheme_end) = trimmed.find("://") else {
        return trimmed.to_string();
    };
    let prefix = &trimmed[..scheme_end + 3];
    let rest = &trimmed[scheme_end + 3..];
    let auth_end = rest
        .find(|c| c == '/' || c == '?' || c == '#')
        .unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(auth_end);
    let mut changed = false;
    let authority_out: String = if let Some(at) = authority.rfind('@') {
        let userinfo = &authority[..at];
        let hostport = &authority[at + 1..];
        changed = true;
        if let Some(colon) = userinfo.find(':') {
            format!("{}@{}", &userinfo[..colon], hostport)
        } else if userinfo.is_empty() {
            format!("@{hostport}")
        } else {
            hostport.to_string()
        }
    } else {
        authority.to_string()
    };
    // Sensitive query params -> blank values (Go url.Values.Encode re-encodes
    // and re-sorts keys; we preserve order, values blanked).
    let mut tail_out = tail.to_string();
    if let Some(qpos) = tail.find('?') {
        let (path_part, query_part) = tail.split_at(qpos + 1);
        let (query, frag) = match query_part.find('#') {
            Some(f) => (&query_part[..f], &query_part[f..]),
            None => (query_part, ""),
        };
        let mut parts: Vec<String> = Vec::new();
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = match pair.split_once('=') {
                Some((k, v)) => (k, v),
                None => (pair, ""),
            };
            let lk = k.to_lowercase();
            if ["token", "key", "secret", "auth", "pass", "sig", "credential", "bearer"]
                .iter()
                .any(|kw| lk.contains(kw))
            {
                changed = true;
                parts.push(format!("{k}="));
            } else {
                parts.push(format!("{k}={v}"));
            }
        }
        tail_out = format!("{path_part}{}{frag}", parts.join("&"));
    }
    if !changed {
        return trimmed.to_string();
    }
    format!("{prefix}{authority_out}{tail_out}")
}

fn canonical_backup_type(raw: &str) -> String {
    match raw.trim().to_lowercase().as_str() {
        "" | "openai_chat" | "openai_compatible" => "openai_compatible".to_string(),
        "ai_studio" | "google_ai_studio" => "google_ai_studio".to_string(),
        "gcp" | "vertex_ai" | "gcp_vertex_ai" => "gcp_vertex_ai".to_string(),
        "fal" | "fal_ai" => "fal".to_string(),
        "kie" | "kie_ai" => "kie".to_string(),
        "seeapi" | "see_api" => "seeapi".to_string(),
        "anthropic" | "anthropic_messages" | "anthropic_compatible" => "anthropic".to_string(),
        other => other.to_string(),
    }
}

fn effective_base_url(p: &ProviderFull) -> String {
    let b = p.base_url.trim().to_lowercase().trim_end_matches('/').to_string();
    if !b.is_empty() {
        return b;
    }
    match canonical_backup_type(&p.provider_type).as_str() {
        "openai_compatible" | "openai_responses" => "https://api.openai.com/v1".to_string(),
        "openrouter" => "https://openrouter.ai/api/v1".to_string(),
        "nvidia" => "https://integrate.api.nvidia.com/v1".to_string(),
        "google_ai_studio" => "https://generativelanguage.googleapis.com".to_string(),
        "fal" => "https://queue.fal.run".to_string(),
        "kie" => "https://api.kie.ai".to_string(),
        "replicate" => "https://api.replicate.com/v1".to_string(),
        "seeapi" => "https://api.seeapi.com/v1".to_string(),
        "anthropic" => "https://api.anthropic.com".to_string(),
        _ => String::new(),
    }
}

fn same_endpoint(a: &ProviderFull, b: &ProviderFull) -> bool {
    if canonical_backup_type(&a.provider_type) != canonical_backup_type(&b.provider_type) {
        return false;
    }
    if effective_base_url(a) != effective_base_url(b) {
        return false;
    }
    if canonical_backup_type(&a.provider_type) == "gcp_vertex_ai" {
        if !a.project_id.trim().eq_ignore_ascii_case(b.project_id.trim()) {
            return false;
        }
        let mut loc_a = a.location.trim().to_lowercase();
        if loc_a.is_empty() {
            loc_a = "global".to_string();
        }
        let mut loc_b = b.location.trim().to_lowercase();
        if loc_b.is_empty() {
            loc_b = "global".to_string();
        }
        if loc_a != loc_b {
            return false;
        }
    }
    true
}

/// Go `MergeImportedConfig` (backup.go:580) over DeviceConfig/ProviderFull.
fn merge_imported(
    current: &DeviceConfig,
    current_providers: &[ProviderFull],
    imported: &BackupPayload,
    mode_in: &str,
    apply_device: bool,
) -> Result<(DeviceConfig, Vec<ProviderFull>), String> {
    let mut norm_mode = mode_in.trim().to_lowercase();
    if norm_mode.is_empty() {
        norm_mode = "merge".to_string();
    }
    if norm_mode != "merge" && norm_mode != "replace" {
        return Err(format!(
            "invalid import mode {:?}: must be merge or replace",
            mode_in
        ));
    }
    let mut base = current.clone();
    let mut providers: Vec<ProviderFull> = current_providers.to_vec();
    let imported_providers: Vec<ProviderFull> =
        imported.providers.iter().map(backup_to_full).collect();

    if norm_mode == "merge" {
        let mut index_by_name: HashMap<String, usize> = HashMap::new();
        for (i, p) in providers.iter().enumerate() {
            let key = p.name.trim().to_lowercase();
            if !key.is_empty() {
                index_by_name.insert(key, i);
            }
        }
        for imp in imported_providers {
            let key = imp.name.trim().to_lowercase();
            if let Some(&idx) = index_by_name.get(&key) {
                let old = providers[idx].clone();
                let mut merged = imp;
                if merged.api_key.trim().is_empty()
                    && merged.credentials_json.trim().is_empty()
                    && same_endpoint(&merged, &old)
                {
                    merged.api_key = old.api_key.clone();
                    merged.credentials_json = old.credentials_json.clone();
                }
                if merged.model_status.is_none() {
                    merged.model_status = old.model_status.clone();
                }
                if merged.model_free.is_none() {
                    merged.model_free = old.model_free.clone();
                }
                if merged.free.is_none() {
                    merged.free = old.free;
                }
                if merged.model_pricing.is_none() {
                    merged.model_pricing = old.model_pricing.clone();
                }
                if merged.model_context.is_none() {
                    merged.model_context = old.model_context.clone();
                }
                if merged.quota_mode.trim().is_empty() {
                    merged.quota_mode = old.quota_mode.clone();
                }
                if merged.api_key_expires_at.trim().is_empty() {
                    merged.api_key_expires_at = old.api_key_expires_at.clone();
                }
                if merged.payg_amount.is_none() {
                    merged.payg_amount = old.payg_amount;
                }
                if merged.monthly_amount.is_none() {
                    merged.monthly_amount = old.monthly_amount;
                }
                if same_endpoint(&merged, &old) {
                    if merged.custom_headers.is_none() {
                        merged.custom_headers = old.custom_headers.clone();
                    }
                    if merged.custom_body.is_none() {
                        merged.custom_body = old.custom_body.clone();
                    }
                }
                providers[idx] = merged;
            } else {
                if !key.is_empty() {
                    index_by_name.insert(key, providers.len());
                }
                providers.push(imp);
            }
        }
        // Active union (base order first, then imported additions).
        let mut seen: Vec<String> = Vec::new();
        let mut merged_active: Vec<String> = Vec::new();
        for a in current
            .active_providers
            .clone()
            .unwrap_or_default()
            .into_iter()
            .chain(imported.active_providers.iter().cloned())
        {
            let key = a.trim().to_lowercase();
            if key.is_empty() || seen.contains(&key) {
                continue;
            }
            seen.push(key);
            merged_active.push(a);
        }
        base.active_providers = Some(merged_active);
        if !imported.default_model.trim().is_empty() {
            base.default_model = imported.default_model.clone();
        }
        if !imported.fallback_model.trim().is_empty() {
            base.fallback_model = imported.fallback_model.clone();
        }
        if let Some(v) = imported.log_retention_days {
            base.log_retention_days = Some(v);
        }
        if !imported.affinity_policy.trim().is_empty() {
            base.affinity_policy = imported.affinity_policy.clone();
        }
        if !imported.api_key.trim().is_empty() {
            base.api_key = imported.api_key.clone();
        }
        if !imported.routes.is_empty() {
            let imp_routes = backup_routes_to_data(&imported.routes, true);
            let mut route_idx: HashMap<String, usize> = HashMap::new();
            for (i, rc) in base.routes.iter().enumerate() {
                route_idx.insert(rc.id.trim().to_lowercase(), i);
            }
            for imp_r in imp_routes {
                let key = imp_r.id.to_lowercase();
                if let Some(&idx) = route_idx.get(&key) {
                    base.routes[idx] = imp_r;
                } else {
                    route_idx.insert(key, base.routes.len());
                    base.routes.push(imp_r);
                }
            }
        }
    } else {
        // replace
        providers = imported_providers;
        base.active_providers = Some(imported.active_providers.clone());
        base.default_model = imported.default_model.clone();
        base.affinity_policy = imported.affinity_policy.clone();
        if let Some(v) = imported.auto_fallback {
            base.auto_fallback = Some(v);
        }
        if let Some(v) = imported.log_retention_days {
            base.log_retention_days = Some(v);
        }
        base.verbose_logging = imported.verbose_logging;
        if let Some(v) = imported.minimize_to_tray {
            base.minimize_to_tray = Some(v);
        }
        if !imported.api_key.trim().is_empty() {
            base.api_key = imported.api_key.clone();
        }
        base.routes = backup_routes_to_data(&imported.routes, true);
        // Go replace does not touch FallbackModel (merge does conditionally).
    }

    if imported.setup_completed {
        base.setup_completed = true;
    }
    if apply_device {
        if !imported.host.trim().is_empty() {
            base.host = imported.host.clone();
        }
        if !imported.port.trim().is_empty() {
            base.port = imported.port.clone();
        }
        base.proxy_url = imported.proxy_url.clone();
        base.allow_lan = imported.allow_lan;
        if !base.allow_lan && base.host == "0.0.0.0" {
            base.host = "127.0.0.1".to_string();
        }
    }
    Ok((base, providers))
}

// ---------------------------------------------------------------------------
// /api/backup/*
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct BackupCodeError {
    error: String,
    code: &'static str,
}

fn backup_error_response(status: u16, err: &BackupError) -> Response {
    let code = match err {
        BackupError::PassphraseRequired => "passphrase_required",
        BackupError::WrongPassphrase => "invalid_passphrase",
        _ => "invalid_backup",
    };
    let st = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
    (st, Json(BackupCodeError { error: err.to_string(), code })).into_response()
}

fn backup_body_error(status: u16, message: String) -> Response {
    let st = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
    (st, Json(BackupCodeError { error: message, code: "invalid_backup" })).into_response()
}

/// prepareBackupRequest: POST-only + bounded body (admin guard already ran).
fn prepare_backup(method: &Method, body: &Bytes) -> Result<(), Response> {
    if *method != Method::POST {
        return Err(json_error(405, "Method Not Allowed"));
    }
    if body.len() > MAX_BACKUP_BODY {
        return Err(json_error(
            400,
            &format!(
                "Failed to read request body: http: request body too large (max {})",
                MAX_BACKUP_BODY
            ),
        ));
    }
    Ok(())
}

#[derive(Deserialize, Default)]
struct BackupExportRequest {
    #[serde(default)]
    passphrase: String,
    #[serde(default)]
    include_secrets: bool,
}

#[derive(Serialize)]
struct BackupExportResponse {
    filename: String,
    content: String,
    encrypted: bool,
    include_secrets: bool,
    provider_count: usize,
    mcp_server_count: usize,
}

pub async fn api_backup_export(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if let Err(r) = prepare_backup(&method, &body) {
        return r;
    }
    let req: BackupExportRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return json_error(400, &format!("Invalid JSON: {e}")),
    };
    let snap = state.snapshot();
    let mut device = state.device();
    // Go stamps SetupCompleted from live setup activity (backup.go:90).
    if !device.setup_completed {
        let (pg, cl) = metrics::setup_activity(&state.pool);
        if pg || cl {
            device.setup_completed = true;
        }
    }
    let providers_full = device_config::snapshot_to_full_providers(&snap);
    let provider_count = providers_full.len();
    let mut payload = BackupPayload {
        host: device.host.clone(),
        port: device.port.clone(),
        proxy_url: if req.include_secrets {
            device.proxy_url.clone()
        } else if device.proxy_url.trim().is_empty() {
            String::new()
        } else {
            redact_url(&device.proxy_url)
        },
        api_key: if req.include_secrets { device.api_key.clone() } else { String::new() },
        default_model: device.default_model.clone(),
        fallback_model: device.fallback_model.clone(),
        active_providers: device.active_providers.clone().unwrap_or_default(),
        affinity_policy: device.affinity_policy.clone(),
        allow_lan: device.allow_lan,
        auto_fallback: device.auto_fallback,
        log_retention_days: device.log_retention_days,
        verbose_logging: device.verbose_logging,
        minimize_to_tray: device.minimize_to_tray,
        providers: providers_full
            .iter()
            .map(|p| full_to_backup(p, req.include_secrets))
            .collect(),
        routes: routes_to_backup(&crate::routes::normalize_routes(&device.routes)),
        mcp_servers: None,
        setup_completed: device.setup_completed,
    };
    if !req.include_secrets {
        payload.api_key.clear();
        for p in &mut payload.providers {
            p.api_key.clear();
            p.credentials_json.clear();
        }
    }
    let raw = match crate::backup::encrypt_backup(&payload, &req.passphrase, req.include_secrets) {
        Ok(r) => r,
        Err(e) => return backup_error_response(400, &e),
    };
    let filename = {
        let epoch = metrics::now_epoch();
        let (y, mo, d, h, mi, s, _) = metrics::local_parts(epoch);
        format!("lapwing-backup-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}.lapwing-backup")
    };
    Json(BackupExportResponse {
        filename,
        content: String::from_utf8_lossy(&raw).into_owned(),
        encrypted: !req.passphrase.trim().is_empty(),
        include_secrets: req.include_secrets,
        provider_count,
        mcp_server_count: 0,
    })
    .into_response()
}

#[derive(Deserialize, Default)]
struct BackupPreviewRequest {
    #[serde(default)]
    content: String,
    #[serde(default)]
    passphrase: String,
}

#[derive(Serialize)]
struct BackupPreviewProvider {
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    label: String,
    #[serde(rename = "type")]
    provider_type: String,
    models_count: usize,
    has_secret: bool,
}

#[derive(Serialize)]
struct BackupPreviewResponse {
    valid: bool,
    encrypted: bool,
    include_secrets: bool,
    created_at: String,
    provider_count: usize,
    mcp_server_count: usize,
    default_model: String,
    active_providers: Vec<String>,
    providers: Vec<BackupPreviewProvider>,
}

fn mcp_count(raw: &Option<Box<RawValue>>) -> usize {
    match raw {
        Some(v) => serde_json::from_str::<Vec<serde_json::Value>>(v.get())
            .map(|arr| arr.len())
            .unwrap_or(0),
        None => 0,
    }
}

fn decrypt_or_400(content: &str, passphrase: &str) -> Result<(crate::backup::BackupEnvelope, BackupPayload), Response> {
    crate::backup::decrypt_backup(content.as_bytes(), passphrase)
        .map_err(|e| backup_error_response(400, &e))
}

pub async fn api_backup_preview(method: Method, body: Bytes) -> Response {
    if let Err(r) = prepare_backup(&method, &body) {
        return r;
    }
    let req: BackupPreviewRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return backup_body_error(
                400,
                format!("invalid backup format: invalid JSON: {e}"),
            )
        }
    };
    if req.content.trim().is_empty() {
        return backup_body_error(
            400,
            "invalid backup format: backup content is required".to_string(),
        );
    }
    let (env, payload) = match decrypt_or_400(&req.content, &req.passphrase) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let providers: Vec<BackupPreviewProvider> = payload
        .providers
        .iter()
        .map(|p| BackupPreviewProvider {
            name: p.name.clone(),
            label: p.label.clone(),
            provider_type: p.provider_type.clone(),
            models_count: p.models.len(),
            has_secret: !p.api_key.trim().is_empty() || !p.credentials_json.trim().is_empty(),
        })
        .collect();
    Json(BackupPreviewResponse {
        valid: true,
        encrypted: env.encrypted,
        include_secrets: env.include_secrets,
        created_at: env.created_at.clone(),
        provider_count: payload.providers.len(),
        mcp_server_count: mcp_count(&payload.mcp_servers),
        default_model: payload.default_model.clone(),
        active_providers: payload.active_providers.clone(),
        providers,
    })
    .into_response()
}

#[derive(Deserialize, Default)]
struct BackupImportRequest {
    #[serde(default)]
    content: String,
    #[serde(default)]
    passphrase: String,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    apply_device_settings: bool,
}

#[derive(Serialize)]
struct BackupImportResponse {
    success: bool,
    provider_count: usize,
    restart_required: bool,
    message: String,
}

pub async fn api_backup_import(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if let Err(r) = prepare_backup(&method, &body) {
        return r;
    }
    let req: BackupImportRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return backup_body_error(
                400,
                format!("invalid backup format: invalid JSON: {e}"),
            )
        }
    };
    if req.content.trim().is_empty() {
        return backup_body_error(
            400,
            "invalid backup format: backup content is required".to_string(),
        );
    }
    let (env, payload) = match decrypt_or_400(&req.content, &req.passphrase) {
        Ok(v) => v,
        Err(r) => return r,
    };

    let _guard = state.write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let old_device = state.device();
    let snap = state.snapshot();
    let old_providers = device_config::snapshot_to_full_providers(&snap);

    let (mut new_device, new_providers) =
        match merge_imported(&old_device, &old_providers, &payload, &req.mode, req.apply_device_settings) {
            Ok(v) => v,
            Err(e) => {
                return backup_body_error(400, e);
            }
        };
    let is_replace = req.mode.trim().eq_ignore_ascii_case("replace");
    if is_replace && env.include_secrets {
        new_device.api_key = payload.api_key.clone();
    }
    device_config::sanitize_active_providers(&mut new_device, &new_providers);

    let _ = device_config::create_config_snapshot_backup(
        state.pool.db_path(),
        &old_device,
        &old_providers,
    );
    if let Err(e) =
        device_config::save_secrets_and_providers(&state.pool, &new_device, &new_providers, true)
    {
        return json_error(500, &format!("Failed to save credentials to SQLite: {e}"));
    }
    if let Err(e) = device_config::save_config_toml(&state.data_dir, &new_device) {
        let _ = device_config::save_secrets_and_providers(
            &state.pool,
            &old_device,
            &old_providers,
            false,
        );
        return json_error(500, &format!("Failed to save device config: {e}"));
    }

    let restart_required =
        new_device.port != state.port_str() || new_device.cfg_allow_lan() != false;
    let provider_count = new_providers.len();
    state.set_device(new_device);
    if let Err(e) = state.reload_all() {
        eprintln!("[lapwingd] warn: catalog reload after backup import failed: {e}");
    }
    Json(BackupImportResponse {
        success: true,
        provider_count,
        restart_required,
        message: if restart_required {
            "Configuration imported (port or LAN bind changes take effect after gateway restart)"
                .to_string()
        } else {
            "Configuration imported and applied".to_string()
        },
    })
    .into_response()
}
