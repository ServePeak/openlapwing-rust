//! HTTP API: guard middleware, streaming catalog, admin, media, MCP, skills,
//! and multi-protocol inference endpoints. Catalog listing streams per-entry
//! JSON chunks from the precomputed `CatalogSnapshot` aggregation and typed
//! entry structs (no `serde_json::Value` trees or per-request HashMap grouping).

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use arc_swap::ArcSwap;
use axum::{
    body::Body,
    extract::{ConnectInfo, Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::any,
    Json, Router,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::catalog::{
    AggregatedModel, AggContrib, CatalogSnapshot, ModelEntry, ProviderEntry, RouteData,
};
use crate::modality::{
    detect_model_modality, is_chat_capable_model_name, is_media_only_provider_type,
    is_supported_multimodal_model_name, normalize_model_id,
};
use crate::routes as route_cfg;
use crate::storage::{ActivityTracker, StoragePool};

pub const CORS_ALLOW_METHODS: &str = "GET, POST, PUT, DELETE, OPTIONS";
// Go allow-headers list (server.go:584) + X-Lapwing-Token for the native UI.
pub const CORS_ALLOW_HEADERS: &str = "Content-Type, Authorization, x-api-key, x-goog-api-key, anthropic-version, anthropic-beta, x-opencode-session, X-Target-Provider, X-Provider, X-Gateway-Provider, X-Codex-Version, X-No-Fallback, X-Test, Mcp-Session-Id, MCP-Protocol-Version, Accept, X-Lapwing-Token";
pub const CORS_EXPOSE_HEADERS: &str = "X-Provider, X-Gateway-Upstream, X-Gateway-Model, X-Request-ID, Retry-After, Mcp-Session-Id";

#[derive(Clone)]
pub struct ApiState {
    pub version: String,
    pub port: u16,
    pub listen_allow_lan: bool,
    pub catalog: Arc<ArcSwap<CatalogSnapshot>>,
    pub admin_token: String,
    /// Gateway master API key (authorization for catalog endpoints).
    pub master_key: Arc<RwLock<String>>,
    pub paused: Arc<AtomicBool>,
    pub pool: Arc<StoragePool>,
    pub data_dir: PathBuf,
    pub device: Arc<RwLock<crate::device_config::DeviceConfig>>,
    /// Serializes config/routes writes (Go configWriteMu).
    pub write_lock: Arc<Mutex<()>>,
    pub upstream_client: reqwest::Client,
    pub router: Arc<crate::router::RouterState>,
    pub signatures: Arc<crate::signatures::SignatureStore>,
    pub metrics: Arc<crate::metrics::MetricsWriter>,
    pub shutdown_tx: watch::Sender<bool>,
}

impl ApiState {
    pub fn port_str(&self) -> String {
        self.port.to_string()
    }
    pub fn master_key(&self) -> String {
        self.master_key
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }
    pub fn snapshot(&self) -> Arc<CatalogSnapshot> {
        self.catalog.load_full()
    }
    pub fn device(&self) -> crate::device_config::DeviceConfig {
        self.device
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }
    pub fn set_device(&self, d: crate::device_config::DeviceConfig) {
        match self.device.write() {
            Ok(mut g) => *g = d,
            Err(e) => *e.into_inner() = d,
        }
    }
    pub fn set_master_key(&self, k: String) {
        match self.master_key.write() {
            Ok(mut g) => *g = k,
            Err(e) => *e.into_inner() = k,
        }
    }
    /// Reload snapshot (+ device + master key) from SQLite/config.toml.
    pub fn reload_all(&self) -> Result<(), String> {
        let snap = crate::catalog::load_from_pool(&self.pool, &self.data_dir)
            .map_err(|e| e.to_string())?;
        let dev = crate::device_config::load_device_config(&self.pool, &self.data_dir, &snap)
            .map_err(|e| e.to_string())?;
        let master = load_master_key(&self.pool);
        self.catalog.store(snap);
        self.set_device(dev);
        self.set_master_key(master);
        Ok(())
    }
    pub(crate) fn reload_snapshot_only(&self) -> Result<(), String> {
        let snap = crate::catalog::load_from_pool(&self.pool, &self.data_dir)
            .map_err(|e| e.to_string())?;
        self.catalog.store(snap);
        Ok(())
    }
}

/// Master key bootstrap: `$GATEWAY_API_KEY` wins when set (Go LoadSecrets
/// behavior), otherwise the `gateway_api_key` SQLite secret.
pub fn load_master_key(pool: &StoragePool) -> String {
    if let Ok(v) = std::env::var("GATEWAY_API_KEY") {
        if !v.is_empty() {
            return v;
        }
    }
    pool.with_reader(|conn| {
        conn.query_row(
            "SELECT value FROM gateway_secrets WHERE key = 'gateway_api_key'",
            [],
            |row| row.get::<_, String>(0),
        )
    })
    .ok()
    .unwrap_or_default()
}

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

#[derive(Serialize)]
struct ApiErrorObject {
    message: String,
    #[serde(rename = "type")]
    typ: String,
    code: String,
}

#[derive(Serialize)]
struct UnauthorizedBody {
    error: ApiErrorObject,
}

pub(crate) fn json_error(status: u16, message: &str) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (code, Json(ErrorBody { error: message.to_string() })).into_response()
}

fn unauthorized_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(UnauthorizedBody {
            error: ApiErrorObject {
                message: "Incorrect API key provided.".to_string(),
                typ: "invalid_request_error".to_string(),
                code: "invalid_api_key".to_string(),
            },
        }),
    )
        .into_response()
}

#[derive(Serialize)]
struct GeminiErrorObject {
    code: u16,
    message: String,
    status: String,
}

#[derive(Serialize)]
struct GeminiErrorBody {
    error: GeminiErrorObject,
}

fn gemini_error(status: u16, grpc_status: &str, message: &str) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        code,
        Json(GeminiErrorBody {
            error: GeminiErrorObject {
                code: status,
                message: message.to_string(),
                status: grpc_status.to_string(),
            },
        }),
    )
        .into_response()
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn add_cors_headers(resp: &mut Response, origin_echo: Option<&str>, vary_origin: bool) {
    let h = resp.headers_mut();
    h.insert("access-control-allow-methods", HeaderValue::from_static(CORS_ALLOW_METHODS));
    h.insert("access-control-allow-headers", HeaderValue::from_static(CORS_ALLOW_HEADERS));
    h.insert("access-control-expose-headers", HeaderValue::from_static(CORS_EXPOSE_HEADERS));
    if let Some(origin) = origin_echo {
        if let Ok(v) = HeaderValue::from_str(origin) {
            h.insert("access-control-allow-origin", v);
        }
        if vary_origin {
            h.insert("vary", HeaderValue::from_static("Origin"));
        }
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    let q = query?;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if percent_decode(k) == key {
                return Some(percent_decode(v));
            }
        } else if percent_decode(pair) == key {
            return Some(String::new());
        }
    }
    None
}

fn is_admin_path(path: &str) -> bool {
    path == "/api/health" || path.starts_with("/api/")
}

fn unauthorized_response_for(path: &str) -> Response {
    if matches!(
        path,
        "/v1/messages" | "/messages" | "/v1/messages/count_tokens" | "/messages/count_tokens"
    ) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "type": "error",
                "error": {
                    "type": "authentication_error",
                    "message": "Invalid API key"
                }
            })),
        )
            .into_response();
    }
    if path.starts_with("/v1beta/models/") {
        return gemini_error(401, "UNAUTHENTICATED", "Invalid API key");
    }
    unauthorized_response()
}

fn is_catalog_path(path: &str) -> bool {
    path == "/v1/models"
        || path.starts_with("/v1/models/")
        || path == "/v1beta/models"
        || path.starts_with("/v1beta/models/")
        || path == "/models"
        || path.starts_with("/models/")
        || path == "/v1/chat/completions"
        || path == "/chat/completions"
        || path == "/v1/responses"
        || path == "/responses"
        || path == "/v1/messages"
        || path == "/messages"
        || path == "/v1/messages/count_tokens"
        || path == "/messages/count_tokens"
}

/// Guard middleware mirroring Go's outer handler (`server.go:533-618`) plus the
/// per-boot admin token:
/// - admin paths: token OR loopback+exact Host; Origin guard for all
///   methods; Sec-Fetch-Site guard for writes (see crate::guard).
/// - catalog paths: proxy Origin guard + master-key auth (loopback may
///   omit the key only when no master key is configured), valid admin
///   token also satisfies auth.
/// - OPTIONS preflight short-circuits 200 after the Origin check
///   (Go returns before its Host check — mirrored quirk).
async fn guard_middleware(
    State(state): State<ApiState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let method = req.method().clone();
    let path = normalize_proxy_path(req.uri().path());
    let query = req.uri().query().map(|s| s.to_string());
    let headers = req.headers().clone();
    let host = header_str(&headers, "host").unwrap_or("").to_string();
    let origin = header_str(&headers, "origin").map(|s| s.to_string());
    let sec_fetch = header_str(&headers, "sec-fetch-site").map(|s| s.to_string());
    let token = header_str(&headers, "x-lapwing-token").map(|s| s.to_string());
    let admin = is_admin_path(&path);
    let catalog = is_catalog_path(&path);

    let origin_allowed = match origin.as_deref() {
        None => true,
        Some(o) if o.trim().is_empty() => true,
        Some(o) => {
            if admin {
                crate::guard::is_allowed_admin_origin(o, &host)
            } else {
                crate::guard::is_allowed_proxy_origin(o, &host)
            }
        }
    };
    let origin_echo: Option<&str> = match origin.as_deref() {
        Some(o) if origin_allowed && !o.trim().is_empty() => Some(o),
        _ => None,
    };

    if method == Method::OPTIONS && (admin || catalog) {
        if !origin_allowed {
            let mut resp = json_error(403, "forbidden cross-origin preflight");
            add_cors_headers(&mut resp, None, false);
            return resp;
        }
        let mut resp = (StatusCode::OK, ()).into_response();
        add_cors_headers(&mut resp, origin_echo, origin_echo.is_some());
        return resp;
    }

    if admin {
        let decision = crate::guard::check_admin_request(
            &crate::guard::AdminRequest {
                method: method.as_str(),
                host: Some(&host),
                origin: origin.as_deref(),
                sec_fetch_site: sec_fetch.as_deref(),
                lapwing_token: token.as_deref(),
                peer,
            },
            state.port,
            &state.admin_token,
        );
        if let Err((status, message)) = decision {
            let mut resp = json_error(status, message);
            add_cors_headers(&mut resp, origin_echo, origin_echo.is_some());
            return resp;
        }
    } else if catalog {
        if !origin_allowed {
            let mut resp = json_error(403, "forbidden cross-origin request");
            add_cors_headers(&mut resp, None, false);
            return resp;
        }
        let token_ok = crate::guard::lapwing_token_valid(token.as_deref(), &state.admin_token);
        if !token_ok {
            let master = state.master_key();
            let allowed = crate::guard::master_key_allows(
                &master,
                peer.ip().is_loopback(),
                header_str(&headers, "authorization"),
                header_str(&headers, "x-api-key"),
                header_str(&headers, "x-goog-api-key"),
                query_param(query.as_deref(), "key").as_deref(),
            );
            if !allowed {
                let mut resp = unauthorized_response_for(&path);
                add_cors_headers(&mut resp, origin_echo, origin_echo.is_some());
                return resp;
            }
        }
    }

    let mut resp = next.run(req).await.into_response();
    add_cors_headers(&mut resp, origin_echo, origin_echo.is_some());
    resp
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

/// Build the full axum router. Handlers are registered here; expansion in
/// later M2 stages adds routes without touching main.rs.
/// Exact mirror of Go's `normalizeProxyPath` (`internal/server/path_normalize.go:10`).
pub fn normalize_proxy_path(p: &str) -> String {
    let mut s = p.to_string();
    while s.starts_with("/v1/v1") {
        let rest = &s["/v1".len()..];
        if rest == "/v1" || rest.starts_with("/v1/") {
            s = rest.to_string();
        } else {
            break;
        }
    }
    match s.as_str() {
        "/v1/chat/completions/" | "/chat/completions/"
        | "/v1/responses/" | "/responses/"
        | "/v1/messages/" | "/messages/"
        | "/v1/messages/count_tokens/" | "/messages/count_tokens/"
        | "/v1/images/generations/"
        | "/v1/audio/speech/"
        | "/v1/audio/transcriptions/"
        | "/v1/audio/music/"
        | "/v1/videos/"
        | "/v1/video/generations/"
        | "/v1/models/"
        | "/v1beta/models/"
        | "/models/"
        | "/mcp/" | "/mcp/lapwing/" | "/mcp/hub/" => {
            s.pop();
        }
        _ => {}
    }
    s
}

async fn normalized_proxy_fallback(
    State(state): State<ApiState>,
    req: Request,
) -> Response {
    use futures_util::future::BoxFuture;
    let orig_path = req.uri().path().to_string();
    let normalized = normalize_proxy_path(&orig_path);
    if normalized == orig_path {
        if let Some(resp) = crate::web_ui::try_serve(&req, state.port) {
            return resp;
        }
        return (StatusCode::NOT_FOUND, "404 page not found\n").into_response();
    }
    match normalized.as_str() {
        "/v1/images/generations" => return crate::media::image_generations(State(state), req).await,
        "/v1/audio/speech" => return crate::media::audio_speech(State(state), req).await,
        "/v1/audio/transcriptions" => return crate::media::audio_transcriptions(State(state), req).await,
        "/v1/audio/music" => return crate::media::audio_music(State(state), req).await,
        "/v1/videos" | "/v1/video/generations" => return crate::media::videos_root(State(state), req).await,
        _ => {}
    }
    let headers = req.headers().clone();
    let method = req.method().clone();
    let query_str = req.uri().query().map(|s| s.to_string());
    let body = match axum::body::to_bytes(req.into_body(), 32 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return json_error(413, "request body too large"),
    };
    let q_map: HashMap<String, String> = query_str
        .as_deref()
        .map(|q| {
            q.split('&')
                .filter_map(|pair| pair.split_once('='))
                .map(|(k, v)| (percent_decode(k), percent_decode(v)))
                .collect()
        })
        .unwrap_or_default();
    let fut: BoxFuture<'_, Response> = match normalized.as_str() {
        "/v1/chat/completions" | "/chat/completions" => Box::pin(chat_completions(State(state), headers, body)),
        "/v1/responses" | "/responses" => Box::pin(responses_inference(State(state), headers, body)),
        "/v1/messages" | "/messages" => Box::pin(messages_inference(State(state), headers, body)),
        "/v1/messages/count_tokens" | "/messages/count_tokens" => Box::pin(messages_count_tokens(State(state), body)),
        "/v1/models" | "/models" => Box::pin(list_openai(State(state), Query(q_map))),
        "/v1beta/models" => Box::pin(list_gemini(State(state), Query(q_map))),
        p if p.starts_with("/v1/models/") => {
            let id = p["/v1/models/".len()..].to_string();
            Box::pin(single_openai(State(state), method, headers, Path(id), Query(q_map), body))
        }
        p if p.starts_with("/v1beta/models/") => {
            let id = p["/v1beta/models/".len()..].to_string();
            Box::pin(single_gemini(State(state), method, headers, Path(id), Query(q_map), body))
        }
        _ => return (StatusCode::NOT_FOUND, "404 page not found\n").into_response(),
    };
    fut.await
}

pub fn build_router(state: ApiState, tracker: Arc<ActivityTracker>) -> Router {
    Router::new()
        .route("/api/health", any(health))
        .route("/api/models", any(api_models_paginated))
        .route("/api/models/{*id}", any(api_models_single))
        .route("/api/config", any(api_config))
        .route("/api/routes", any(api_routes))
        .route("/api/stats", any(crate::admin::api_stats))
        .route("/api/chart", any(crate::admin::api_chart))
        .route("/api/logs", any(crate::admin::api_logs))
        .route("/api/logs/analytics", any(crate::admin::api_logs_analytics))
        .route("/api/logs/clear", any(crate::admin::api_logs_clear))
        .route("/api/backup/export", any(crate::admin::api_backup_export))
        .route("/api/backup/preview", any(crate::admin::api_backup_preview))
        .route("/api/backup/import", any(crate::admin::api_backup_import))
        .route("/api/gateway/reload", any(crate::admin::api_gateway_reload))
        .route("/api/gateway/toggle", any(crate::admin::api_gateway_toggle))
        .route("/api/gateway/stop", any(crate::admin::api_gateway_stop))
        .route("/api/gateway/protocol-check", any(crate::admin::api_protocol_check))
        .route("/api/check-health", any(crate::admin::api_check_health))
        .route("/api/proxy/test", any(crate::admin::api_proxy_test))
        .route("/api/providers/test", any(crate::admin::api_provider_test))
        .route("/api/providers/unfreeze", any(crate::admin::api_provider_unfreeze))
        .route("/api/providers/fetch-models", any(crate::admin::api_fetch_models))
        .route("/api/providers/models/status", any(crate::admin::api_provider_models_status))
        .route("/api/models/test", any(crate::admin::api_model_test))
        .route("/api/models/scores", any(crate::admin::api_model_scores))
        // Agents API
        .route("/api/agents", any(crate::agents::api_agents))
        .route("/api/agents/apply", any(crate::agents::api_agent_apply))
        .route("/api/agents/apply-provider", any(crate::agents::api_agent_apply_provider))
        .route("/api/agents/config-only", any(crate::agents::api_agent_config_only))
        .route("/api/agents/restore", any(crate::agents::api_agent_restore))
        .route("/api/agents/test", any(crate::agents::api_agent_test))
        .route("/api/agents/launch-terminal", any(crate::agents::api_agent_launch_terminal))
        .route("/api/agents/mcp/status", any(crate::mcp::handle_api_mcp_agent_status))
        .route("/api/agents/mcp/apply", any(crate::agents::api_agents_mcp_apply))
        .route("/api/agents/mcp/remove", any(crate::agents::api_agents_mcp_remove))
        // Misc admin API
        .route("/api/providers/secret", any(crate::misc_api::api_providers_secret))
        .route("/api/providers/gcp-local-adc", any(crate::misc_api::api_providers_gcp_local_adc))
        .route("/api/ui/settings", any(crate::misc_api::api_ui_settings))
        .route("/api/open-external", any(crate::misc_api::api_open_external))
        .route("/api/clipboard", any(crate::misc_api::api_clipboard))
        // MCP Server, Hub, Library, Templates & Registry
        .route("/mcp", any(crate::mcp::handle_mcp))
        .route("/mcp/lapwing", any(crate::mcp::handle_mcp))
        .route("/api/mcp/rpc", any(crate::mcp::handle_mcp))
        .route("/mcp/hub", any(crate::mcp::handle_mcp_hub))
        .route("/api/mcp/library", any(crate::mcp::handle_api_mcp_library))
        .route("/api/mcp/library/delete", any(crate::mcp::handle_api_mcp_library_delete))
        .route("/api/mcp/library/toggle", any(crate::mcp::handle_api_mcp_library_toggle))
        .route("/api/mcp/library/sync", any(crate::mcp::handle_api_mcp_library_sync))
        .route("/api/mcp/library/resolve", any(crate::mcp::handle_api_mcp_library_resolve))
        .route("/api/mcp/library/import", any(crate::mcp::handle_api_mcp_library_import))
        .route("/api/mcp/library/add-hub", any(crate::mcp::handle_api_mcp_library_add_hub))
        .route("/api/mcp/templates", any(crate::mcp::handle_api_mcp_templates))
        .route("/api/mcp/registry/search", any(crate::mcp::handle_api_mcp_registry_search))
        // Skills API
        .route("/api/skills", any(crate::skills::handle_api_skills))
        .route("/api/skills/toggle", any(crate::skills::handle_api_skills_toggle))
        .route("/api/skills/relink", any(crate::skills::handle_api_skills_relink))
        .route("/api/skills/search", any(crate::skills::handle_api_skills_search))
        .route("/api/skills/preview", any(crate::skills::handle_api_skills_preview))
        .route("/api/skills/install", any(crate::skills::handle_api_skills_install))
        .route("/api/skills/update", any(crate::skills::handle_api_skills_update))
        .route("/api/skills/uninstall", any(crate::skills::handle_api_skills_uninstall))
        // Media Generation & Playground
        .route("/api/playground/responses", any(playground_responses))
        .route("/api/playground/chat", any(playground_chat))
        .route("/v1/images/generations", any(crate::media::image_generations))
        .route("/api/playground/images", any(crate::media::image_generations))
        .route("/v1/audio/speech", any(crate::media::audio_speech))
        .route("/api/playground/audio/speech", any(crate::media::audio_speech))
        .route("/v1/audio/transcriptions", any(crate::media::audio_transcriptions))
        .route("/api/playground/audio/transcriptions", any(crate::media::audio_transcriptions))
        .route("/v1/audio/music", any(crate::media::audio_music))
        .route("/api/playground/audio/music", any(crate::media::audio_music))
        .route("/v1/videos", any(crate::media::videos_root))
        .route("/v1/videos/{*rest}", any(crate::media::videos_by_path))
        .route("/v1/video/generations", any(crate::media::videos_root))
        .route("/v1/video/generations/{*rest}", any(crate::media::videos_by_path))
        .route("/api/playground/videos", any(crate::media::videos_root))
        .route("/api/playground/videos/{*rest}", any(crate::media::videos_by_path))
        .route("/v1/tasks/{*rest}", any(crate::media::media_tasks_by_path))
        .route("/api/playground/tasks/{*rest}", any(crate::media::media_tasks_by_path))
        .route("/v1/media/{*path}", any(crate::media::serve_local_media))
        .route("/api/media/{*path}", any(crate::media::serve_local_media))
        .route("/api/media-tasks", any(crate::media::api_media_tasks))
        .route("/v1/chat/completions", any(chat_completions))
        .route("/chat/completions", any(chat_completions))
        .route("/v1/responses", any(responses_inference))
        .route("/responses", any(responses_inference))
        .route("/v1/messages", any(messages_inference))
        .route("/messages", any(messages_inference))
        .route("/v1/messages/count_tokens", any(messages_count_tokens))
        .route("/messages/count_tokens", any(messages_count_tokens))
        .route("/v1/models", any(list_openai))
        .route("/v1/models/", any(list_openai))
        .route("/v1/models/{*id}", any(single_openai))
        .route("/v1beta/models", any(list_gemini))
        .route("/v1beta/models/", any(list_gemini))
        .route("/v1beta/models/{*id}", any(single_gemini))
        .route("/models", any(list_openai))
        .route("/models/", any(list_openai))
        .route("/models/{*id}", any(single_openai))
        .fallback(normalized_proxy_fallback)
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(state, guard_middleware))
        .layer(middleware::from_fn_with_state(tracker, track_inflight))
}

// ---------------------------------------------------------------------------
// Health (extended in stage D with device-derived pending-restart fields)
// ---------------------------------------------------------------------------

pub fn go_arch_name() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        other => other,
    }
}

pub fn go_os_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => match other {
            "windows" => "windows",
            "linux" => "linux",
            _ => "darwin",
        },
    }
}

pub fn app_mode() -> String {
    match std::env::var("LAPWINGD_APP_MODE") {
        Ok(v) if v.trim().eq_ignore_ascii_case("desktop") => "desktop".to_string(),
        _ => "cli".to_string(),
    }
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    port: String,
    listen_port: String,
    listen_allow_lan: bool,
    pending_restart: bool,
    host_os: &'static str,
    host_arch: &'static str,
    version: String,
    channel: &'static str,
    commit: String,
    build_time: String,
    app_mode: String,
    paused: bool,
    providers: usize,
    models: usize,
    routes: usize,
}

async fn health(State(state): State<ApiState>) -> Json<HealthResponse> {
    let snap = state.snapshot();
    let dev = state.device();
    let pending_restart = (!dev.port.is_empty() && dev.port != state.port_str())
        || dev.cfg_allow_lan() != state.listen_allow_lan;
    Json(HealthResponse {
        status: "ok",
        port: state.port_str(),
        listen_port: state.port_str(),
        listen_allow_lan: state.listen_allow_lan,
        pending_restart,
        host_os: go_os_name(),
        host_arch: go_arch_name(),
        version: state.version.clone(),
        channel: crate::version::version_channel(&state.version),
        commit: String::new(),
        build_time: String::new(),
        app_mode: app_mode(),
        paused: state.paused.load(Ordering::SeqCst),
        providers: snap.provider_count(),
        models: snap.model_count(),
        routes: snap.route_count(),
    })
}

// ---------------------------------------------------------------------------
// Catalog entries (Go handleModels + buildRouteModelEntry mirrors)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct PriceParts {
    pub input: Option<f64>,
    pub output: Option<f64>,
}

#[derive(Serialize, Clone)]
pub struct PricingEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion: Option<f64>,
}

#[derive(Serialize, Clone)]
pub struct ModelEntryJson {
    pub id: String,
    pub object: &'static str,
    #[serde(rename = "type")]
    pub typ: &'static str,
    pub display_name: String,
    pub created: i64,
    pub created_at: String,
    pub owned_by: String,
    pub providers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_providers: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_providers: Option<Option<Vec<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub all_providers: Option<Vec<String>>,
    pub root: String,
    pub description: String,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_length: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_price_per_1m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_price_per_1m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pricing: Option<PricingEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<i64>,
    pub modality: String,
    pub modalities: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_route: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_strategy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overrides_model: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_auto: Option<bool>,
}

impl ModelEntryJson {
    pub fn context(&self) -> Option<i64> {
        self.context_length
    }
}

/// Go `applyModelMetadata` (server.go:1190).
fn apply_metadata(entry: &mut ModelEntryJson, context: i64, cheapest: &Option<PriceParts>) {
    if context > 0 {
        entry.context_length = Some(context);
        entry.context_window = Some(context);
        entry.max_input_tokens = Some(context);
    }
    let Some(cheapest) = cheapest else { return };
    entry.input_price_per_1m = cheapest.input;
    entry.output_price_per_1m = cheapest.output;
    let pricing = PricingEntry {
        prompt: cheapest.input.map(|v| v / 1_000_000.0),
        completion: cheapest.output.map(|v| v / 1_000_000.0),
    };
    if pricing.prompt.is_some() || pricing.completion.is_some() {
        entry.pricing = Some(pricing);
    }
}

pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn now_rfc3339() -> String {
    crate::backup::format_rfc3339_utc(now_unix())
}

/// Internal catalog row: serialized entry plus filter metadata.
#[derive(Clone)]
pub struct CatalogEntryInternal {
    pub json: ModelEntryJson,
    /// All provider names (real models) or route providers (routes).
    pub all_providers: Vec<String>,
    pub free_known_true: bool,
}

fn append_unique(dst: &mut Vec<String>, val: &str) {
    if !dst.iter().any(|x| x == val) {
        dst.push(val.to_string());
    }
}

pub fn provider_by_lower<'a>(snap: &'a CatalogSnapshot, name: &str) -> Option<&'a ProviderEntry> {
    let key = name.trim().to_lowercase();
    snap.providers().iter().rev().find(|p| snap.provider_name(p).trim().to_lowercase() == key)
}

/// Go `providerOffersModel` (routes_api.go:138): exact/case-insensitive
/// first, then normalized equality. Returns the stored model id.
pub fn provider_offers_model(snap: &CatalogSnapshot, p: &ProviderEntry, target: &str) -> Option<String> {
    let clean = normalize_model_id(target);
    for m in &snap.models()[p.model_range.clone()] {
        let id = snap.model_id(m);
        if id == target || id.eq_ignore_ascii_case(target) {
            return Some(id.to_string());
        }
    }
    for m in &snap.models()[p.model_range.clone()] {
        let id = snap.model_id(m);
        if normalize_model_id(id) == clean {
            return Some(id.to_string());
        }
    }
    None
}

/// Returns all stored model IDs on `p` matching `target` (supporting `*`/`?` wildcards).
pub fn provider_matching_models(snap: &CatalogSnapshot, p: &ProviderEntry, target: &str) -> Vec<String> {
    if !route_cfg::has_wildcard(target) {
        return provider_offers_model(snap, p, target).into_iter().collect();
    }
    snap.models()[p.model_range.clone()]
        .iter()
        .map(|m| snap.model_id(m))
        .filter(|id| route_cfg::model_pattern_matches(target, id))
        .map(|id| id.to_string())
        .collect()
}

/// Find a model entry within one provider: exact, then case-insensitive,
/// then normalized (mirrors Go LookupModelStatus candidate order).
pub fn find_entry_in_provider<'a>(
    snap: &'a CatalogSnapshot,
    p: &ProviderEntry,
    model: &str,
) -> Option<&'a ModelEntry> {
    let range = &snap.models()[p.model_range.clone()];
    for m in range.iter() {
        if snap.model_id(m) == model {
            return Some(m);
        }
    }
    for m in range.iter() {
        if snap.model_id(m).eq_ignore_ascii_case(model) {
            return Some(m);
        }
    }
    let clean = normalize_model_id(model);
    for m in range.iter() {
        if normalize_model_id(snap.model_id(m)) == clean {
            return Some(m);
        }
    }
    None
}

/// Go `isProviderModelDisabled` (routes_api.go:122) on snapshot entries.
pub fn is_provider_model_disabled(snap: &CatalogSnapshot, p: &ProviderEntry, model: &str) -> bool {
    let Some(entry) = find_entry_in_provider(snap, p, model) else {
        return false;
    };
    if !entry.has_health {
        return false;
    }
    if is_supported_multimodal_model_name(model) {
        entry.disabled
    } else {
        entry.disabled || !entry.available
    }
}

// -- Route status evaluation (Go evaluateRoutesStatusWithFrozen mirror,
//    frozen always empty in M2; auto pool = verified pool, M3 adds ranking) --

#[derive(Clone)]
pub struct RouteTargetStatusInternal {
    pub provider: String,
    pub model: String,
    pub free_mode: String,
    pub route: String,
    pub enabled: bool,
    pub exceptions: Vec<crate::catalog::RouteExceptionData>,
    pub available: bool,
    pub matched_providers: Vec<String>,
    pub reason: &'static str,
    pub latency_ms: i64,
    pub leaf_targets: Vec<crate::catalog::RouteTargetData>,
}

#[derive(Clone)]
pub struct RouteStatusInternal {
    pub id: String,
    pub description: String,
    pub strategy: String,
    pub enabled: bool,
    pub min_context: i64,
    pub builtin: bool,
    pub overrides_model: bool,
    pub available: bool,
    pub available_targets: usize,
    pub enabled_targets: usize,
    pub total_targets: usize,
    pub pool_providers: usize,
    pub pool_models: usize,
    pub modality: String,
    pub modalities: Vec<String>,
    pub targets: Vec<RouteTargetStatusInternal>,
    pub meta_context: i64,
    pub meta_cheapest: Option<PriceParts>,
    pub free_known_true: bool,
}

fn infer_route_modalities(
    is_auto: bool,
    strategy: &str,
    targets: &[RouteTargetStatusInternal],
) -> (String, Vec<String>) {
    if is_auto && strategy == route_cfg::STRATEGY_AUTO_POOL {
        return ("chat".to_string(), vec!["chat".to_string()]);
    }
    let collect = |only_enabled: bool| -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let add = |model: &str, out: &mut Vec<String>| {
            let m = detect_model_modality(model).to_string();
            if !out.contains(&m) {
                out.push(m);
            }
        };
        for t in targets {
            if only_enabled && !t.enabled {
                continue;
            }
            for leaf in &t.leaf_targets {
                add(&leaf.model, &mut out);
            }
            if t.model.trim().is_empty() {
                continue;
            }
            add(&t.model, &mut out);
        }
        out
    };
    let mut mods = collect(true);
    if mods.is_empty() {
        mods = collect(false);
    }
    if mods.is_empty() {
        return ("chat".to_string(), vec!["chat".to_string()]);
    }
    (mods[0].clone(), mods)
}

fn collect_leaf_targets(
    by_lower: &[(String, RouteData)],
    route_id: &str,
    visited: &mut Vec<String>,
    depth: usize,
) -> Vec<crate::catalog::RouteTargetData> {
    if depth > 10 || route_cfg::is_auto_id(route_id) {
        return Vec::new();
    }
    let key = route_id.trim().to_lowercase();
    if visited.contains(&key) {
        return Vec::new();
    }
    let Some(nested) = by_lower.iter().rev().find(|(k, _)| *k == key).map(|(_, v)| v) else {
        return Vec::new();
    };
    if !route_cfg::route_is_enabled(nested) {
        return Vec::new();
    }
    visited.push(key.clone());
    let mut out = Vec::new();
    for lt in nested.targets.clone() {
        if !lt.enabled {
            continue;
        }
        if !lt.route.trim().is_empty() {
            out.extend(collect_leaf_targets(by_lower, &lt.route, visited, depth + 1));
            continue;
        }
        out.push(lt);
    }
    visited.retain(|k| *k != key);
    out
}

/// Verified auto-pool targets (Go PreviewAutoPool set, provider order —
/// ranking/cooldown/frozen land with the M3 router).
fn verified_auto_pool_targets(snap: &CatalogSnapshot) -> Vec<RouteTargetStatusInternal> {
    // Effective active provider entries (Go effectiveActiveNames order).
    let mut entries: Vec<&ProviderEntry> = Vec::new();
    if snap.active_implicit_all() {
        for p in snap.providers() {
            entries.push(p);
        }
    } else {
        let mut seen: Vec<String> = Vec::new();
        for name in snap.active_provider_names() {
            let key = name.trim().to_lowercase();
            if seen.contains(&key) {
                continue;
            }
            if let Some(p) = provider_by_lower(snap, name) {
                seen.push(key);
                entries.push(p);
            }
        }
    }
    let mut out = Vec::new();
    for p in entries {
        let ptype = snap.arena_str(p.provider_type);
        if is_media_only_provider_type(ptype) {
            continue;
        }
        let pname = snap.provider_name(p).to_string();
        for m in &snap.models()[p.model_range.clone()] {
            let id = snap.model_id(m);
            let trimmed = id.trim();
            if trimmed.is_empty() || !is_chat_capable_model_name(trimmed) {
                continue;
            }
            if !(m.available && !m.disabled) {
                continue;
            }
            out.push(RouteTargetStatusInternal {
                provider: pname.clone(),
                model: trimmed.to_string(),
                free_mode: String::new(),
                route: String::new(),
                enabled: true,
                exceptions: Vec::new(),
                available: true,
                matched_providers: vec![pname.clone()],
                reason: "",
                latency_ms: m.latency_ms,
                leaf_targets: Vec::new(),
            });
        }
    }
    out
}

/// Go `routeTargetModelMetadata` mirror (routes_api.go:490): minimum
/// known context (unknown ignored), cheapest price by summed known sides.
/// Nested-leaf targets contribute context only (Go quirk preserved).
/// When `route_min_context > 0`, candidates below the minimum (or unknown)
/// are skipped and wildcard targets expand to real matching models.
fn route_target_model_metadata(
    snap: &CatalogSnapshot,
    targets: &[RouteTargetStatusInternal],
    route_min_context: i64,
) -> (i64, Option<PriceParts>, bool) {
    let mut min_context: i64 = 0;
    let mut has_context = false;
    let mut seen_context: Vec<String> = Vec::new();
    let mut cheapest: Option<PriceParts> = None;
    let mut cheapest_sum = 0.0f64;
    let mut has_price = false;
    let mut any_free = false;

    let add_context = |snap: &CatalogSnapshot, p: &ProviderEntry, model_id: &str,
                             seen: &mut Vec<String>, min_c: &mut i64, has_c: &mut bool| {
        let Some(entry) = find_entry_in_provider(snap, p, model_id) else { return };
        let Some(ctx) = entry.context.filter(|c| *c > 0) else { return };
        if route_min_context > 0 && ctx < route_min_context {
            return;
        }
        let key = format!("{}\u{0}{}", snap.provider_name(p).to_lowercase(), snap.model_id(entry));
        if seen.contains(&key) {
            return;
        }
        seen.push(key);
        if !*has_c || ctx < *min_c {
            *min_c = ctx;
            *has_c = true;
        }
    };
    let add_price = |snap: &CatalogSnapshot, p: &ProviderEntry, model_id: &str,
                          cheapest: &mut Option<PriceParts>, sum: &mut f64, has: &mut bool| {
        let Some(entry) = find_entry_in_provider(snap, p, model_id) else { return };
        if !entry.has_price {
            return;
        }
        let parts = PriceParts { input: entry.input_per_1m, output: entry.output_per_1m };
        let mut s = 0.0;
        let mut known = false;
        if let Some(v) = parts.input {
            s += v;
            known = true;
        }
        if let Some(v) = parts.output {
            s += v;
            known = true;
        }
        if known && (!*has || s < *sum) {
            *cheapest = Some(parts);
            *sum = s;
            *has = true;
        }
    };
    let add_free = |snap: &CatalogSnapshot, p: &ProviderEntry, model_id: &str, any_free: &mut bool| {
        if let Some(entry) = find_entry_in_provider(snap, p, model_id) {
            if entry.free == Some(true) {
                *any_free = true;
            }
        }
    };

    fn resolve_candidates<'a>(
        snap: &'a CatalogSnapshot,
        provider_name: &str,
        model_id: &str,
    ) -> Vec<&'a ProviderEntry> {
        if !provider_name.trim().is_empty() {
            return provider_by_lower(snap, provider_name).into_iter().collect();
        }
        snap.providers()
            .iter()
            .filter(|p| !provider_matching_models(snap, p, model_id).is_empty())
            .collect()
    }

    for t in targets {
        if !t.enabled {
            continue;
        }
        if !t.leaf_targets.is_empty() {
            // Nested route reference: Go aggregates context only here.
            for leaf in &t.leaf_targets {
                for p in resolve_candidates(snap, &leaf.provider, &leaf.model) {
                    let pname = snap.provider_name(p);
                    for exact in provider_matching_models(snap, p, &leaf.model) {
                        if route_cfg::target_excludes(&leaf.exceptions, pname, &exact)
                            || route_cfg::target_excludes(&t.exceptions, pname, &exact)
                        {
                            continue;
                        }
                        add_context(snap, p, &exact, &mut seen_context, &mut min_context, &mut has_context);
                        add_free(snap, p, &exact, &mut any_free);
                    }
                }
            }
            continue;
        }
        if !t.matched_providers.is_empty() {
            for mp in &t.matched_providers {
                if let Some(p) = provider_by_lower(snap, mp) {
                    let pname = snap.provider_name(p);
                    let matches = provider_matching_models(snap, p, &t.model);
                    for exact in matches {
                        if route_cfg::target_excludes(&t.exceptions, pname, &exact) {
                            continue;
                        }
                        add_context(snap, p, &exact, &mut seen_context, &mut min_context, &mut has_context);
                        add_price(snap, p, &exact, &mut cheapest, &mut cheapest_sum, &mut has_price);
                        add_free(snap, p, &exact, &mut any_free);
                    }
                }
            }
            continue;
        }
        for p in resolve_candidates(snap, &t.provider, &t.model) {
            let pname = snap.provider_name(p);
            for exact in provider_matching_models(snap, p, &t.model) {
                if route_cfg::target_excludes(&t.exceptions, pname, &exact) {
                    continue;
                }
                add_context(snap, p, &exact, &mut seen_context, &mut min_context, &mut has_context);
                add_price(snap, p, &exact, &mut cheapest, &mut cheapest_sum, &mut has_price);
                add_free(snap, p, &exact, &mut any_free);
            }
        }
    }
    if route_min_context > 0 && min_context < route_min_context {
        min_context = route_min_context;
    }
    (min_context, cheapest, any_free)
}

pub fn evaluate_routes_status(snap: &CatalogSnapshot) -> Vec<RouteStatusInternal> {
    // Stored routes by lowercase id (normalized, last wins — Go map build).
    let mut by_lower: Vec<(String, RouteData)> = Vec::new();
    for rc in snap.routes() {
        let norm = route_cfg::normalize_route(rc);
        let key = norm.id.to_lowercase();
        if let Some(slot) = by_lower.iter_mut().find(|(k, _)| *k == key) {
            slot.1 = norm;
        } else {
            by_lower.push((key, norm));
        }
    }
    fn meets_min_context(snap: &CatalogSnapshot, p: &ProviderEntry, model_id: &str, min_context: i64) -> bool {
        if min_context <= 0 {
            return true;
        }
        find_entry_in_provider(snap, p, model_id)
            .and_then(|m| m.context)
            .map(|c| c >= min_context)
            .unwrap_or(false)
    }

    fn is_model_really_free(snap: &CatalogSnapshot, p: &ProviderEntry, model_id: &str) -> bool {
        if let Some(m) = find_entry_in_provider(snap, p, model_id) {
            if let Some(explicit) = m.model_free {
                return explicit;
            }
            if model_id.to_ascii_lowercase().contains("free") {
                return true;
            }
            if m.has_price {
                return m.input_per_1m == Some(0.0) && m.output_per_1m == Some(0.0);
            }
            return false;
        }
        model_id.to_ascii_lowercase().contains("free")
    }

    fn provider_matches_free_mode(
        snap: &CatalogSnapshot,
        p: &ProviderEntry,
        model_id: &str,
        free_mode: &str,
    ) -> bool {
        match free_mode.trim().to_ascii_lowercase().as_str() {
            route_cfg::FREE_MODE_PROVIDER => {
                p.free == Some(true) || is_model_really_free(snap, p, model_id)
            }
            route_cfg::FREE_MODE_MODEL => is_model_really_free(snap, p, model_id),
            _ => true,
        }
    }

    fn find_route<'a>(lower: &str, by_lower: &'a [(String, RouteData)]) -> Option<&'a RouteData> {
        by_lower.iter().rev().find(|(k, _)| k == lower).map(|(_, v)| v)
    }

    // Real model ids on active providers (Go realModelIDs; no creds check).
    let mut real_ids_lower: Vec<String> = Vec::new();
    for p in snap.providers() {
        if !snap.is_provider_active(snap.provider_name(p)) {
            continue;
        }
        for m in &snap.models()[p.model_range.clone()] {
            let id = snap.model_id(m).trim();
            if id.is_empty() || is_provider_model_disabled(snap, p, id) {
                continue;
            }
            real_ids_lower.push(id.to_lowercase());
        }
    }

    let auto_targets = verified_auto_pool_targets(snap);
    let effective = route_cfg::effective_routes(snap.routes());
    let mut items: Vec<RouteStatusInternal> = Vec::new();

    for rc_raw in &effective {
        let rc = route_cfg::normalize_route(rc_raw);
        let strategy = route_cfg::effective_strategy(&rc.id, &rc.strategy);
        let is_auto = route_cfg::is_auto_id(&rc.id);
        let mut target_statuses: Vec<RouteTargetStatusInternal> = Vec::new();
        let mut enabled_count = 0usize;
        let mut avail_count = 0usize;

        for t in &rc.targets {
            let mut ts = RouteTargetStatusInternal {
                provider: t.provider.clone(),
                model: t.model.clone(),
                free_mode: t.free_mode.clone(),
                route: t.route.trim().to_string(),
                enabled: t.enabled,
                exceptions: t.exceptions.clone(),
                available: false,
                matched_providers: Vec::new(),
                reason: "",
                latency_ms: 0,
                leaf_targets: Vec::new(),
            };
            if !t.enabled {
                ts.reason = "disabled";
                target_statuses.push(ts);
                continue;
            }
            enabled_count += 1;

            if !t.route.trim().is_empty() {
                let ref_lower = t.route.trim().to_lowercase();
                let nested = find_route(&ref_lower, &by_lower);
                match nested {
                    None => ts.reason = "route_missing",
                    Some(n) if route_cfg::is_auto_id(t.route.trim()) => {
                        let _ = n;
                        ts.reason = "route_missing";
                    }
                    Some(n) if !route_cfg::route_is_enabled(n) => ts.reason = "route_disabled",
                    Some(_) => {
                        let leaves = collect_leaf_targets(&by_lower, t.route.trim(), &mut Vec::new(), 0);
                        ts.leaf_targets = leaves.clone();
                        let mut matched: Vec<String> = Vec::new();
                        let mut has_disabled_match = false;
                        let mut has_excluded_match = false;
                        let mut has_ctx_match = false;
                        for leaf in &leaves {
                            let candidates: Vec<&ProviderEntry> = if !leaf.provider.trim().is_empty() {
                                provider_by_lower(snap, &leaf.provider).into_iter().collect()
                            } else {
                                snap.providers().iter().collect()
                            };
                            for p in candidates {
                                let pname = snap.provider_name(p);
                                if !snap.is_provider_active(pname) || !snap.provider_has_required_credentials(p) {
                                    continue;
                                }
                                let matches = provider_matching_models(snap, p, &leaf.model);
                                for exact in matches {
                                    if !provider_matches_free_mode(snap, p, &exact, &leaf.free_mode) {
                                        continue;
                                    }
                                    if route_cfg::target_excludes(&leaf.exceptions, pname, &exact)
                                        || route_cfg::target_excludes(&t.exceptions, pname, &exact)
                                    {
                                        has_excluded_match = true;
                                        continue;
                                    }
                                    if !meets_min_context(snap, p, &exact, rc.min_context) {
                                        has_ctx_match = true;
                                        continue;
                                    }
                                    if !is_provider_model_disabled(snap, p, &exact) {
                                        append_unique(&mut matched, pname);
                                    } else {
                                        has_disabled_match = true;
                                    }
                                }
                            }
                        }
                        if !matched.is_empty() {
                            ts.available = true;
                            ts.matched_providers = matched;
                            avail_count += 1;
                        } else if leaves.is_empty() {
                            ts.reason = "route_disabled";
                        } else if has_disabled_match {
                            ts.reason = "model_disabled";
                        } else if has_ctx_match {
                            ts.reason = "below_min_context";
                        } else if has_excluded_match {
                            ts.reason = "excluded";
                        } else {
                            ts.reason = "no_matching_provider";
                        }
                    }
                }
                target_statuses.push(ts);
                continue;
            }

            if !t.provider.trim().is_empty() {
                match provider_by_lower(snap, &t.provider) {
                    None => ts.reason = "provider_missing",
                    Some(p) => {
                        let pname = snap.provider_name(p).to_string();
                        if !snap.is_provider_active(&pname) || !snap.provider_has_required_credentials(p) {
                            ts.reason = "provider_inactive";
                        } else if route_cfg::has_wildcard(&t.model) {
                            let matches = provider_matching_models(snap, p, &t.model);
                            let non_excluded: Vec<String> = matches
                                .iter()
                                .filter(|exact| !route_cfg::target_excludes(&t.exceptions, &pname, exact))
                                .cloned()
                                .collect();
                            let ctx_ok: Vec<String> = non_excluded
                                .iter()
                                .filter(|exact| meets_min_context(snap, p, exact, rc.min_context))
                                .cloned()
                                .collect();
                            if matches.is_empty() {
                                ts.reason = "no_matching_provider";
                            } else if non_excluded.is_empty() {
                                ts.reason = "excluded";
                            } else if ctx_ok.is_empty() {
                                ts.reason = "below_min_context";
                            } else if ctx_ok.iter().any(|exact| !is_provider_model_disabled(snap, p, exact)) {
                                ts.available = true;
                                ts.matched_providers = vec![pname];
                                avail_count += 1;
                            } else {
                                ts.reason = "model_disabled";
                            }
                        } else if route_cfg::target_excludes(&t.exceptions, &pname, &t.model) {
                            ts.reason = "excluded";
                        } else if !meets_min_context(snap, p, &t.model, rc.min_context) {
                            ts.reason = "below_min_context";
                        } else if is_provider_model_disabled(snap, p, &t.model) {
                            ts.reason = "model_disabled";
                        } else {
                            ts.available = true;
                            ts.matched_providers = vec![pname];
                            avail_count += 1;
                        }
                    }
                }
            } else {
                let mut matched: Vec<String> = Vec::new();
                let mut has_disabled_match = false;
                let mut has_excluded_match = false;
                let mut has_ctx_match = false;
                for p in snap.providers() {
                    let pname = snap.provider_name(p);
                    if !snap.is_provider_active(pname) || !snap.provider_has_required_credentials(p) {
                        continue;
                    }
                    let matches = provider_matching_models(snap, p, &t.model);
                    for exact in matches {
                        if !provider_matches_free_mode(snap, p, &exact, &t.free_mode) {
                            continue;
                        }
                        if route_cfg::target_excludes(&t.exceptions, pname, &exact) {
                            has_excluded_match = true;
                            continue;
                        }
                        if !meets_min_context(snap, p, &exact, rc.min_context) {
                            has_ctx_match = true;
                            continue;
                        }
                        if !is_provider_model_disabled(snap, p, &exact) {
                            append_unique(&mut matched, pname);
                        } else {
                            has_disabled_match = true;
                        }
                    }
                }
                if !matched.is_empty() {
                    ts.available = true;
                    ts.matched_providers = matched;
                    avail_count += 1;
                } else if has_disabled_match {
                    ts.reason = "model_disabled";
                } else if has_ctx_match {
                    ts.reason = "below_min_context";
                } else if has_excluded_match {
                    ts.reason = "excluded";
                } else {
                    ts.reason = "no_matching_provider";
                }
            }
            target_statuses.push(ts);
        }

        let mut route_avail = avail_count > 0;
        let mut pool_providers = 0usize;
        let mut pool_models = 0usize;
        if is_auto && strategy == route_cfg::STRATEGY_AUTO_POOL {
            target_statuses = auto_targets
                .iter()
                .filter(|t| {
                    if rc.min_context <= 0 {
                        return true;
                    }
                    provider_by_lower(snap, &t.provider)
                        .map(|p| meets_min_context(snap, p, &t.model, rc.min_context))
                        .unwrap_or(false)
                })
                .cloned()
                .collect();
            enabled_count = target_statuses.len();
            avail_count = target_statuses.iter().filter(|t| t.available).count();
            let mut provs: Vec<String> = Vec::new();
            for t in &target_statuses {
                append_unique(&mut provs, &t.provider);
            }
            pool_providers = provs.len();
            pool_models = target_statuses.len();
            route_avail = avail_count > 0;
        }

        let (modality, modalities) = infer_route_modalities(is_auto, &strategy, &target_statuses);
        let (meta_context, meta_cheapest, free_any) = route_target_model_metadata(snap, &target_statuses, rc.min_context);
        let total_targets = target_statuses.len();
        items.push(RouteStatusInternal {
            id: rc.id.clone(),
            description: rc.description.clone(),
            strategy,
            enabled: route_cfg::route_is_enabled(&rc),
            min_context: rc.min_context,
            builtin: is_auto,
            overrides_model: !is_auto && real_ids_lower.contains(&rc.id.to_lowercase()),
            available: route_avail,
            available_targets: avail_count,
            enabled_targets: enabled_count,
            total_targets,
            pool_providers,
            pool_models,
            modality,
            modalities,
            targets: target_statuses,
            meta_context,
            meta_cheapest,
            free_known_true: free_any,
        });
    }
    items
}

/// Go `buildRouteModelEntry` (routes_api.go:598).
fn build_route_entry(
    item: &RouteStatusInternal,
    now: i64,
    now_rfc: &str,
) -> CatalogEntryInternal {
    let mut providers: Vec<String> = Vec::new();
    if item.builtin && item.strategy == route_cfg::STRATEGY_AUTO_POOL {
        for t in &item.targets {
            if !t.enabled || (item.available && !t.available) {
                continue;
            }
            for mp in &t.matched_providers {
                append_unique(&mut providers, mp);
            }
            if t.matched_providers.is_empty() && !t.provider.is_empty() {
                append_unique(&mut providers, &t.provider);
            }
        }
    } else {
        for t in &item.targets {
            if !t.enabled {
                continue;
            }
            if item.available && !t.available {
                continue;
            }
            for mp in &t.matched_providers {
                append_unique(&mut providers, mp);
            }
            if !item.available && t.matched_providers.is_empty() && !t.provider.is_empty() {
                append_unique(&mut providers, &t.provider);
            }
        }
    }

    let desc = if !item.description.is_empty() {
        item.description.clone()
    } else if item.builtin && item.strategy == route_cfg::STRATEGY_AUTO_POOL {
        "Automatic routing that selects the best model and provider based on context and cache affinity".to_string()
    } else {
        let parts: Vec<String> = item
            .targets
            .iter()
            .filter(|t| t.enabled)
            .map(|t| {
                if !t.route.is_empty() {
                    format!("route:{}", t.route)
                } else if !t.provider.is_empty() {
                    format!("{}/{}", t.provider, t.model)
                } else if t.free_mode == route_cfg::FREE_MODE_MODEL {
                    format!("really-free/{}", t.model)
                } else if t.free_mode == route_cfg::FREE_MODE_PROVIDER {
                    format!("any-free/{}", t.model)
                } else {
                    t.model.clone()
                }
            })
            .collect();
        format!("Route ({}): {}", item.strategy, parts.join(" -> "))
    };

    let owned_by = if item.builtin { "gateway" } else { "route" }.to_string();
    let modality = if item.modality.is_empty() || item.modalities.is_empty() {
        infer_route_modalities(item.builtin, &item.strategy, &item.targets).0
    } else {
        item.modality.clone()
    };
    let modalities = if item.modalities.is_empty() {
        infer_route_modalities(item.builtin, &item.strategy, &item.targets).1
    } else {
        item.modalities.clone()
    };

    let mut entry = ModelEntryJson {
        id: item.id.clone(),
        object: "model",
        typ: "model",
        display_name: item.id.clone(),
        created: now,
        created_at: now_rfc.to_string(),
        owned_by,
        providers: providers.clone(),
        available_providers: None,
        unavailable_providers: None,
        all_providers: None,
        root: item.id.clone(),
        description: desc,
        available: item.available,
        context_length: None,
        context_window: None,
        max_input_tokens: None,
        input_price_per_1m: None,
        output_price_per_1m: None,
        pricing: None,
        latency_ms: Some(0),
        modality: modality.clone(),
        modalities: {
            let mut m = modalities;
            if m.is_empty() {
                m = vec![modality];
            }
            m
        },
        is_route: Some(true),
        route_strategy: Some(item.strategy.clone()),
        overrides_model: Some(item.overrides_model),
        is_auto: if item.builtin { Some(true) } else { None },
    };
    apply_metadata(&mut entry, item.meta_context, &item.meta_cheapest);
    CatalogEntryInternal {
        json: entry,
        all_providers: providers,
        free_known_true: item.free_known_true,
    }
}

/// Build one aggregated real-model entry (Go handleModels agg loop).
fn build_agg_entry(
    snap: &CatalogSnapshot,
    group: &AggregatedModel,
    show_all: bool,
    now: i64,
    now_rfc: &str,
) -> Option<CatalogEntryInternal> {
    let contribs: Vec<&AggContrib> = group
        .contribs
        .iter()
        .filter(|c| show_all || (c.prov_active && c.eff_avail))
        .collect();
    if contribs.is_empty() {
        return None;
    }
    let id = snap.aggregated_id(group).to_string();
    let first = contribs[0];
    let first_prov = snap.providers().get(first.provider_idx as usize)?;
    let first_name = snap.provider_name(first_prov).to_string();
    let first_type = snap.arena_str(first_prov.provider_type).to_string();

    let mut all_provs: Vec<String> = Vec::new();
    let mut avail_provs: Vec<String> = Vec::new();
    let mut unavail_provs: Vec<String> = Vec::new();
    let mut max_context: i64 = 0;
    let mut cheapest: Option<PriceParts> = None;
    let mut cheapest_sum = 0.0f64;
    let mut has_price = false;
    let mut avail_latency: i64 = 0;
    let mut any_latency: i64 = 0;
    let mut free_any = false;

    for c in &contribs {
        let p = &snap.providers()[c.provider_idx as usize];
        let pname = snap.provider_name(p);
        append_unique(&mut all_provs, pname);
        let m = &snap.models()[c.model_idx as usize];
        if let Some(ctx) = m.context {
            if ctx > max_context {
                max_context = ctx;
            }
        }
        if m.has_price {
            let mut sum = 0.0;
            let mut known = false;
            if let Some(v) = m.input_per_1m {
                sum += v;
                known = true;
            }
            if let Some(v) = m.output_per_1m {
                sum += v;
                known = true;
            }
            if known && (!has_price || sum < cheapest_sum) {
                cheapest = Some(PriceParts { input: m.input_per_1m, output: m.output_per_1m });
                cheapest_sum = sum;
                has_price = true;
            }
        }
        if c.eff_avail {
            append_unique(&mut avail_provs, pname);
            if m.available && !m.disabled && m.latency_ms > 0 {
                if avail_latency == 0 || m.latency_ms < avail_latency {
                    avail_latency = m.latency_ms;
                }
            }
        } else {
            append_unique(&mut unavail_provs, pname);
        }
        if m.latency_ms > 0 {
            if any_latency == 0 || m.latency_ms < any_latency {
                any_latency = m.latency_ms;
            }
        }
        if m.free == Some(true) {
            free_any = true;
        }
    }

    let is_avail = !avail_provs.is_empty();
    let display_provs = if is_avail { avail_provs.clone() } else { all_provs.clone() };
    let owner = display_provs.first().cloned().unwrap_or_else(|| first_name.clone());
    let desc = if display_provs.len() == 1 && display_provs[0] == first_name {
        format!("[{first_type}] Provider: {first_name}")
    } else {
        format!("Providers: {}", display_provs.join(", "))
    };
    let modality = detect_model_modality(&id).to_string();
    let lat = if is_avail { avail_latency } else { any_latency };
    let mut entry = ModelEntryJson {
        id: id.clone(),
        object: "model",
        typ: "model",
        display_name: id.clone(),
        created: now,
        created_at: now_rfc.to_string(),
        owned_by: owner,
        providers: display_provs,
        available_providers: Some(avail_provs),
        unavailable_providers: if unavail_provs.is_empty() { Some(None) } else { Some(Some(unavail_provs)) },
        all_providers: Some(all_provs.clone()),
        root: id.clone(),
        description: desc,
        available: is_avail,
        context_length: None,
        context_window: None,
        max_input_tokens: None,
        input_price_per_1m: None,
        output_price_per_1m: None,
        pricing: None,
        latency_ms: if lat > 0 { Some(lat) } else { None },
        modality: modality.clone(),
        modalities: vec![modality],
        is_route: None,
        route_strategy: None,
        overrides_model: None,
        is_auto: None,
    };
    apply_metadata(&mut entry, max_context, &cheapest);
    Some(CatalogEntryInternal {
        json: entry,
        all_providers: all_provs,
        free_known_true: free_any,
    })
}

/// Full catalog list in Go order: route entries first (deduping overridden
/// real models), then aggregated models in first-appearance order.
pub fn collect_catalog_entries(
    snap: &CatalogSnapshot,
    show_all: bool,
    now: i64,
    now_rfc: &str,
) -> Vec<CatalogEntryInternal> {
    let agg: Vec<CatalogEntryInternal> = snap
        .aggregated_models()
        .iter()
        .filter_map(|g| build_agg_entry(snap, g, show_all, now, now_rfc))
        .collect();

    let route_items = evaluate_routes_status(snap);
    let mut route_entries: Vec<CatalogEntryInternal> = Vec::new();
    let mut route_ids_lower: Vec<String> = Vec::new();
    for item in &route_items {
        if !item.enabled {
            continue;
        }
        if item.builtin && !item.available && agg.is_empty() && snap.routes().is_empty() {
            continue;
        }
        route_ids_lower.push(item.id.to_lowercase());
        route_entries.push(build_route_entry(item, now, now_rfc));
    }

    let mut merged = route_entries;
    merged.extend(
        agg.into_iter()
            .filter(|e| !route_ids_lower.contains(&e.json.id.to_lowercase())),
    );
    merged
}

#[derive(Serialize)]
pub struct GeminiEntry {
    pub name: String,
    #[serde(rename = "baseModelId")]
    pub base_model_id: String,
    #[serde(rename = "displayName")]
    pub display_name: String,
    #[serde(rename = "supportedGenerationMethods")]
    pub supported_generation_methods: Vec<String>,
    #[serde(rename = "inputTokenLimit", skip_serializing_if = "Option::is_none")]
    pub input_token_limit: Option<i64>,
}

pub fn gemini_entry(e: &CatalogEntryInternal) -> GeminiEntry {
    GeminiEntry {
        name: format!("models/{}", e.json.id),
        base_model_id: e.json.id.clone(),
        display_name: e.json.id.clone(),
        supported_generation_methods: vec![
            "generateContent".to_string(),
            "streamGenerateContent".to_string(),
            "countTokens".to_string(),
        ],
        input_token_limit: e.json.context().filter(|c| *c > 0),
    }
}

fn stream_body(chunks: Vec<Bytes>) -> Response {
    let stream = futures_util::stream::iter(
        chunks.into_iter().map(Ok::<Bytes, std::io::Error>),
    );
    Response::builder()
        .header("content-type", "application/json")
        .body(Body::from_stream(stream))
        .expect("stream response builder")
}

/// Streaming OpenAI-shape list (DESIGN: /v1/models is OpenAI shape only).
async fn list_openai(State(state): State<ApiState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let show_all = q.get("all").map(|v| v == "true").unwrap_or(false);
    let snap = state.snapshot();
    let now = now_unix();
    let now_rfc = crate::backup::format_rfc3339_utc(now);
    let entries: Vec<CatalogEntryInternal> = collect_catalog_entries(&snap, show_all, now, &now_rfc)
        .into_iter()
        .filter(|e| show_all || e.json.is_route == Some(true) || e.json.modality != "other")
        .collect();
    let first_id: Option<String> = entries.first().map(|e| e.json.id.clone());
    let last_id: Option<String> = entries.last().map(|e| e.json.id.clone());
    let mut chunks: Vec<Bytes> = Vec::with_capacity(entries.len() * 2 + 4);
    chunks.push(Bytes::from_static(b"{\"object\":\"list\",\"data\":["));
    for (i, e) in entries.iter().enumerate() {
        let mut s = String::new();
        if i > 0 {
            s.push(',');
        }
        s.push_str(&serde_json::to_string(&e.json).unwrap_or_else(|_| "{}".to_string()));
        chunks.push(Bytes::from(s));
    }
    chunks.push(Bytes::from_static(b"],\"models\":["));
    for (i, e) in entries.iter().enumerate() {
        let mut s = String::new();
        if i > 0 {
            s.push(',');
        }
        s.push_str(&serde_json::to_string(&gemini_entry(e)).unwrap_or_else(|_| "{}".to_string()));
        chunks.push(Bytes::from(s));
    }
    let footer = format!(
        "],\"has_more\":false,\"first_id\":{},\"last_id\":{}}}",
        serde_json::to_string(&first_id).unwrap_or_else(|_| "null".to_string()),
        serde_json::to_string(&last_id).unwrap_or_else(|_| "null".to_string())
    );
    chunks.push(Bytes::from(footer));
    stream_body(chunks)
}

/// Streaming Gemini-shape list (DESIGN: /v1beta/models is Gemini only;
/// Go's builder sets inputTokenLimit only — no outputTokenLimit).
async fn list_gemini(State(state): State<ApiState>, Query(q): Query<HashMap<String, String>>) -> Response {
    // Go `internal/server/server.go:1479` serves the exact same dual
    // `{object, data, models, has_more, first_id, last_id}` payload for both
    // `/v1/models` and `/v1beta/models`.
    list_openai(State(state), Query(q)).await
}

/// Go `parseGeminiModelAndAction` on the wildcard remainder.
fn gemini_action(id: &str) -> Option<(String, String)> {
    let colon = id.rfind(':')?;
    let action = id[colon + 1..].trim();
    if !matches!(action, "generateContent" | "streamGenerateContent" | "countTokens") {
        return None;
    }
    let mut model_part = id[..colon].trim().to_string();
    if let Some(stripped) = model_part.strip_prefix("models/") {
        model_part = stripped.to_string();
    }
    let model_part = model_part.trim_matches('/').to_string();
    Some((model_part, action.to_string()))
}

async fn handle_gemini_action(
    state: ApiState,
    method: Method,
    headers: HeaderMap,
    model: String,
    action: String,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return gemini_error(405, "INVALID_ARGUMENT", "Method not allowed");
    }
    let parsed = serde_json::from_slice::<serde_json::Value>(&body);
    if action == "countTokens" {
        let n = match &parsed {
            Ok(v) => adapter::usage_prompt_tokens(v),
            Err(_) => ((body.len() / 4).max(1)) as i64,
        };
        return (StatusCode::OK, Json(serde_json::json!({"totalTokens": n}))).into_response();
    }
    let Ok(mut val) = parsed else {
        return gemini_error(400, "INVALID_ARGUMENT", "Invalid JSON request body");
    };
    let Some(obj) = val.as_object_mut() else {
        return gemini_error(400, "INVALID_ARGUMENT", "Request body must be a JSON object");
    };
    obj.insert("model".into(), serde_json::json!(model));
    obj.insert(
        "stream".into(),
        serde_json::json!(action == "streamGenerateContent"),
    );
    let out_body = serde_json::to_vec(&val).unwrap_or_default();
    handle_inference(state, headers, Protocol::Gemini, Bytes::from(out_body)).await
}

fn clean_single_id(single: &str) -> String {
    let mut s = single.trim_matches('/').to_string();
    if let Some(stripped) = s.strip_prefix("models/") {
        s = stripped.to_string();
    }
    if let Some(stripped) = s.strip_prefix("google/") {
        s = stripped.to_string();
    }
    s
}

fn find_entry<'a>(entries: &'a [CatalogEntryInternal], single: &str) -> Option<&'a CatalogEntryInternal> {
    let clean = clean_single_id(single);
    entries.iter().find(|e| {
        let id = &e.json.id;
        id.eq_ignore_ascii_case(single)
            || id.eq_ignore_ascii_case(&clean)
            || id.strip_prefix("google/").map(|s| s.eq_ignore_ascii_case(&clean)).unwrap_or(false)
            || id.strip_prefix("Google/").map(|s| s.eq_ignore_ascii_case(&clean)).unwrap_or(false)
    })
}

fn single_model_merged(entry: &ModelEntryJson) -> serde_json::Value {
    let mut val = serde_json::to_value(entry).unwrap_or_else(|_| serde_json::json!({}));
    if let Some(obj) = val.as_object_mut() {
        obj.insert("name".to_string(), serde_json::json!(format!("models/{}", entry.id)));
        obj.insert("displayName".to_string(), serde_json::json!(entry.id));
        obj.insert(
            "supportedGenerationMethods".to_string(),
            serde_json::json!(["generateContent", "streamGenerateContent", "countTokens"]),
        );
        if entry.is_route != Some(true) {
            obj.entry("unavailable_providers".to_string()).or_insert(serde_json::Value::Null);
        }
    }
    val
}

async fn single_openai(
    State(state): State<ApiState>,
    method: Method,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if let Some((model, action)) = gemini_action(&id) {
        return handle_gemini_action(state, method, headers, model, action, body).await;
    }
    let show_all = q.get("all").map(|v| v == "true").unwrap_or(false);
    let snap = state.snapshot();
    let now = now_unix();
    let now_rfc = crate::backup::format_rfc3339_utc(now);
    let entries: Vec<CatalogEntryInternal> = collect_catalog_entries(&snap, show_all, now, &now_rfc)
        .into_iter()
        .filter(|e| show_all || e.json.is_route == Some(true) || e.json.modality != "other")
        .collect();
    if let Some(e) = find_entry(&entries, &id) {
        return Json(single_model_merged(&e.json)).into_response();
    }
    // Go auto special case: routeItems[0] is the built-in auto route.
    if id.trim().eq_ignore_ascii_case("auto") {
        let items = evaluate_routes_status(&snap);
        if let Some(first) = items.first() {
            let entry = build_route_entry(first, now, &now_rfc);
            return Json(single_model_merged(&entry.json)).into_response();
        }
    }
    // Go placeholder for unknown single ids (200, owned_by "unknown").
    #[derive(Serialize)]
    struct Placeholder {
        id: String,
        object: &'static str,
        #[serde(rename = "type")]
        typ: &'static str,
        display_name: String,
        created: i64,
        created_at: String,
        owned_by: &'static str,
        providers: Vec<String>,
    }
    Json(Placeholder {
        id: id.clone(),
        object: "model",
        typ: "model",
        display_name: id.clone(),
        created: now,
        created_at: now_rfc,
        owned_by: "unknown",
        providers: Vec::new(),
    })
    .into_response()
}

async fn single_gemini(
    State(state): State<ApiState>,
    method: Method,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if let Some((model, action)) = gemini_action(&id) {
        return handle_gemini_action(state, method, headers, model, action, body).await;
    }
    let show_all = q.get("all").map(|v| v == "true").unwrap_or(false);
    let snap = state.snapshot();
    let now = now_unix();
    let now_rfc = crate::backup::format_rfc3339_utc(now);
    let entries: Vec<CatalogEntryInternal> = collect_catalog_entries(&snap, show_all, now, &now_rfc)
        .into_iter()
        .filter(|e| show_all || e.json.is_route == Some(true) || e.json.modality != "other")
        .collect();
    if let Some(e) = find_entry(&entries, &id) {
        return Json(single_model_merged(&e.json)).into_response();
    }
    if id.trim().eq_ignore_ascii_case("auto") {
        let items = evaluate_routes_status(&snap);
        if let Some(first) = items.first() {
            let entry = build_route_entry(first, now, &now_rfc);
            return Json(single_model_merged(&entry.json)).into_response();
        }
    }
    // Go `internal/server/server.go:1438` returns 200 placeholder for unknown single ids.
    #[derive(Serialize)]
    struct Placeholder {
        id: String,
        object: &'static str,
        #[serde(rename = "type")]
        typ: &'static str,
        display_name: String,
        created: i64,
        created_at: String,
        owned_by: &'static str,
        providers: Vec<String>,
    }
    Json(Placeholder {
        id: id.clone(),
        object: "model",
        typ: "model",
        display_name: id.clone(),
        created: now,
        created_at: now_rfc,
        owned_by: "unknown",
        providers: Vec::new(),
    })
    .into_response()
}

// ---------------------------------------------------------------------------
// /api/models: server-paginated + dual-shape fallback
// /api/config, /api/routes: admin config parity (Go server.go/routes_api.go)
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default, Clone)]
struct RouteTargetIn {
    #[serde(default)]
    provider: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    free_mode: String,
    #[serde(default)]
    route: String,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    exceptions: Vec<crate::catalog::RouteExceptionData>,
}

#[derive(Deserialize, Default, Clone)]
struct RouteIn {
    #[serde(default)]
    id: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    strategy: String,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    min_context: i64,
    #[serde(default)]
    targets: Vec<RouteTargetIn>,
}

impl From<RouteIn> for RouteData {
    fn from(r: RouteIn) -> Self {
        RouteData {
            id: r.id,
            description: r.description,
            strategy: r.strategy,
            enabled: r.enabled.unwrap_or(true),
            min_context: r.min_context.max(0),
            targets: r
                .targets
                .into_iter()
                .map(|t| crate::catalog::RouteTargetData {
                    provider: t.provider,
                    model: t.model,
                    free_mode: t.free_mode,
                    route: t.route,
                    enabled: t.enabled.unwrap_or(true),
                    exceptions: t.exceptions,
                })
                .collect(),
        }
    }
}

#[derive(Serialize)]
struct RouteTargetJson {
    #[serde(skip_serializing_if = "String::is_empty")]
    provider: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    free_mode: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    route: String,
    enabled: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    exceptions: Vec<crate::catalog::RouteExceptionData>,
}

#[derive(Serialize)]
struct RouteJson {
    id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    description: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    strategy: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(skip_serializing_if = "is_zero_i64")]
    min_context: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    targets: Vec<RouteTargetJson>,
}

fn route_to_json(r: &RouteData) -> RouteJson {
    RouteJson {
        id: r.id.clone(),
        description: r.description.clone(),
        strategy: r.strategy.clone(),
        enabled: Some(r.enabled),
        min_context: r.min_context.max(0),
        targets: r
            .targets
            .iter()
            .map(|t| RouteTargetJson {
                provider: t.provider.clone(),
                model: t.model.clone(),
                free_mode: t.free_mode.clone(),
                route: t.route.clone(),
                enabled: Some(t.enabled),
                exceptions: t.exceptions.clone(),
            })
            .collect(),
    }
}

#[derive(Serialize)]
pub struct RouteTargetStatusJson {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub provider: String,
    pub model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub free_mode: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub route: String,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exceptions: Vec<crate::catalog::RouteExceptionData>,
    pub available: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub frozen: bool,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub frozen_remaining_ms: i64,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub frozen_until_unix_ms: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub frozen_reason: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub matched_providers: Vec<String>,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub reason: String,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub latency_ms: i64,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}
fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}
fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Serialize)]
pub struct RouteStatusJson {
    pub id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub strategy: String,
    pub enabled: bool,
    pub builtin: bool,
    pub overrides_model: bool,
    pub available: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub all_frozen: bool,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub frozen_remaining_ms: i64,
    pub available_targets: usize,
    pub enabled_targets: usize,
    pub total_targets: usize,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub pool_providers: usize,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub pool_models: usize,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub context_length: i64,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub min_context: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub modality: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub modalities: Vec<String>,
    pub targets: Vec<RouteTargetStatusJson>,
}

pub fn route_status_json(item: &RouteStatusInternal) -> RouteStatusJson {
    RouteStatusJson {
        id: item.id.clone(),
        description: item.description.clone(),
        strategy: item.strategy.clone(),
        enabled: item.enabled,
        builtin: item.builtin,
        overrides_model: item.overrides_model,
        available: item.available,
        all_frozen: false,
        frozen_remaining_ms: 0,
        available_targets: item.available_targets,
        enabled_targets: item.enabled_targets,
        total_targets: item.total_targets,
        pool_providers: item.pool_providers,
        pool_models: item.pool_models,
        context_length: item.meta_context,
        min_context: item.min_context,
        modality: item.modality.clone(),
        modalities: item.modalities.clone(),
        targets: item
            .targets
            .iter()
            .map(|t| RouteTargetStatusJson {
                provider: t.provider.clone(),
                model: t.model.clone(),
                free_mode: t.free_mode.clone(),
                route: t.route.clone(),
                enabled: t.enabled,
                exceptions: t.exceptions.clone(),
                available: t.available,
                frozen: false,
                frozen_remaining_ms: 0,
                frozen_until_unix_ms: 0,
                frozen_reason: String::new(),
                matched_providers: t.matched_providers.clone(),
                reason: t.reason.to_string(),
                latency_ms: t.latency_ms,
            })
            .collect(),
    }
}

fn routes_status_json(snap: &CatalogSnapshot) -> Vec<RouteStatusJson> {
    evaluate_routes_status(snap).iter().map(route_status_json).collect()
}

fn routes_status_json_with_frozen(state: &ApiState, snap: &CatalogSnapshot) -> Vec<RouteStatusJson> {
    let frozen_list = state.router.frozen_provider_statuses(snap);
    let mut frozen_map: HashMap<String, (i64, i64, String)> = HashMap::new();
    for v in &frozen_list {
        let name = v.get("provider").and_then(|x| x.as_str()).unwrap_or("").trim().to_ascii_lowercase();
        if name.is_empty() {
            continue;
        }
        let rem = v.get("remaining_ms").and_then(|x| x.as_i64()).unwrap_or(0);
        let until = v.get("until_unix_ms").and_then(|x| x.as_i64()).unwrap_or(0);
        let reason = v.get("reason").and_then(|x| x.as_str()).unwrap_or("").to_string();
        if rem > 0 {
            frozen_map.insert(name, (rem, until, reason));
        }
    }
    let mut routes = routes_status_json(snap);
    if frozen_map.is_empty() {
        return routes;
    }
    for r in &mut routes {
        let mut enabled_count = 0usize;
        let mut avail_count = 0usize;
        let mut frozen_count = 0usize;
        let mut min_rem = i64::MAX;
        for t in &mut r.targets {
            if !t.enabled {
                continue;
            }
            enabled_count += 1;
            let matched: Vec<String> = if !t.matched_providers.is_empty() {
                t.matched_providers.clone()
            } else if !t.provider.is_empty() {
                vec![t.provider.clone()]
            } else {
                Vec::new()
            };
            if !matched.is_empty() {
                let mut all_matched_frozen = true;
                let mut t_min_rem = i64::MAX;
                let mut t_until = 0i64;
                let mut t_reason = String::new();
                for mp in &matched {
                    if let Some((rem, until, reason)) = frozen_map.get(&mp.trim().to_ascii_lowercase()) {
                        if *rem < t_min_rem {
                            t_min_rem = *rem;
                            t_until = *until;
                            t_reason = reason.clone();
                        }
                    } else {
                        all_matched_frozen = false;
                        break;
                    }
                }
                if all_matched_frozen && t_min_rem != i64::MAX {
                    t.available = false;
                    t.frozen = true;
                    t.frozen_remaining_ms = t_min_rem;
                    t.frozen_until_unix_ms = t_until;
                    t.frozen_reason = t_reason;
                    t.reason = "frozen".to_string();
                    frozen_count += 1;
                    if t_min_rem < min_rem {
                        min_rem = t_min_rem;
                    }
                }
            }
            if t.available {
                avail_count += 1;
            }
        }
        r.available_targets = avail_count;
        r.available = avail_count > 0;
        if enabled_count > 0 && frozen_count == enabled_count && min_rem != i64::MAX {
            r.all_frozen = true;
            r.frozen_remaining_ms = min_rem;
        }
    }
    routes
}

#[derive(Serialize)]
struct MediaPoolJson {
    modality: String,
    endpoint: String,
    available_models: usize,
    pool_providers: usize,
    targets: Vec<RouteTargetStatusJson>,
}

#[derive(Serialize)]
struct MediaPoolsJson {
    image: MediaPoolJson,
    audio_tts: MediaPoolJson,
    audio_stt: MediaPoolJson,
    music: MediaPoolJson,
    video: MediaPoolJson,
}

fn media_pools_json(snap: &CatalogSnapshot, state: &ApiState) -> MediaPoolsJson {
    let frozen_set: std::collections::HashSet<String> = state
        .router
        .frozen_provider_statuses(snap)
        .into_iter()
        .filter_map(|v| v.get("provider").and_then(|s| s.as_str()).map(|s| s.trim().to_ascii_lowercase()))
        .collect();
    let build_pool = |modality: &str, endpoint: &str| -> MediaPoolJson {
        let mut targets: Vec<RouteTargetStatusJson> = Vec::new();
        let mut prov_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut avail_count = 0usize;
        for p in snap.providers() {
            let pname = snap.provider_name(p);
            if !snap.is_provider_active(pname) || !snap.provider_has_required_credentials(p) {
                continue;
            }
            let is_frozen = frozen_set.contains(&pname.to_ascii_lowercase());
            for m in &snap.models()[p.model_range.clone()] {
                if m.disabled {
                    continue;
                }
                let mid = snap.model_id(m);
                if detect_model_modality(mid) != modality {
                    continue;
                }
                if !is_frozen {
                    avail_count += 1;
                    prov_seen.insert(pname.to_ascii_lowercase());
                }
                targets.push(RouteTargetStatusJson {
                    provider: pname.to_string(),
                    model: mid.to_string(),
                    free_mode: String::new(),
                    route: String::new(),
                    enabled: true,
                    exceptions: Vec::new(),
                    available: !is_frozen,
                    frozen: is_frozen,
                    frozen_remaining_ms: 0,
                    frozen_until_unix_ms: 0,
                    frozen_reason: if is_frozen { "frozen".to_string() } else { String::new() },
                    matched_providers: vec![pname.to_string()],
                    reason: if is_frozen { "frozen".to_string() } else { String::new() },
                    latency_ms: 0,
                });
            }
        }
        if targets.is_empty() && modality == "audio_stt" {
            for p in snap.providers() {
                let pname = snap.provider_name(p);
                let pt = snap.arena_str(p.provider_type).trim().to_ascii_lowercase();
                if !matches!(
                    pt.as_str(),
                    "google_ai_studio" | "ai_studio" | "gcp_vertex_ai" | "vertex_ai" | "gcp"
                ) {
                    continue;
                }
                if !snap.is_provider_active(pname) || !snap.provider_has_required_credentials(p) {
                    continue;
                }
                let is_frozen = frozen_set.contains(&pname.to_ascii_lowercase());
                for m in &snap.models()[p.model_range.clone()] {
                    if m.disabled {
                        continue;
                    }
                    let mid = snap.model_id(m);
                    if detect_model_modality(mid) != "chat" {
                        continue;
                    }
                    if !is_frozen {
                        avail_count += 1;
                        prov_seen.insert(pname.to_ascii_lowercase());
                    }
                    targets.push(RouteTargetStatusJson {
                        provider: pname.to_string(),
                        model: mid.to_string(),
                        free_mode: String::new(),
                        route: String::new(),
                        enabled: true,
                        exceptions: Vec::new(),
                        available: !is_frozen,
                        frozen: is_frozen,
                        frozen_remaining_ms: 0,
                        frozen_until_unix_ms: 0,
                        frozen_reason: if is_frozen { "frozen".to_string() } else { String::new() },
                        matched_providers: vec![pname.to_string()],
                        reason: if is_frozen { "frozen".to_string() } else { String::new() },
                        latency_ms: 0,
                    });
                }
            }
        }
        MediaPoolJson {
            modality: modality.to_string(),
            endpoint: endpoint.to_string(),
            available_models: avail_count,
            pool_providers: prov_seen.len(),
            targets,
        }
    };
    MediaPoolsJson {
        image: build_pool("image", "/v1/images/generations"),
        audio_tts: build_pool("audio_tts", "/v1/audio/speech"),
        audio_stt: build_pool("audio_stt", "/v1/audio/transcriptions"),
        music: build_pool("music", "/v1/audio/music"),
        video: build_pool("video", "/v1/videos"),
    }
}

#[derive(Serialize)]
struct RoutesListBody {
    routes: Vec<RouteStatusJson>,
    media_pools: MediaPoolsJson,
    frozen_providers: Vec<serde_json::Value>,
}

#[derive(Serialize)]
struct RoutesWriteBody {
    status: &'static str,
    routes: Vec<RouteStatusJson>,
}

/// Go `persistRoutes` (routes_api.go:698): normalize + validate the full
/// list, save config.toml, refresh device state + catalog snapshot.
/// Caller holds the write lock. Errors map to 500 at HTTP layer (Go).
fn persist_routes_locked(state: &ApiState, next: &[RouteData]) -> Result<(), String> {
    let normalized = route_cfg::normalize_routes(next);
    route_cfg::validate_routes(&normalized)?;
    let mut nd = state.device();
    nd.routes = normalized;
    crate::device_config::save_config_toml(&state.data_dir, &nd)?;
    state.set_device(nd);
    state.reload_snapshot_only()?;
    Ok(())
}

async fn api_routes(
    State(state): State<ApiState>,
    method: Method,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    match method {
        Method::GET => {
            let snap = state.snapshot();
            Json(RoutesListBody {
                routes: routes_status_json_with_frozen(&state, &snap),
                media_pools: media_pools_json(&snap, &state),
                frozen_providers: state.router.frozen_provider_statuses(&snap),
            })
            .into_response()
        }
        Method::POST => {
            if body.len() > (1 << 20) {
                return json_error(400, "Invalid JSON: http: request body too large");
            }
            let incoming: RouteData = match serde_json::from_slice::<RouteIn>(&body) {
                Ok(r) => RouteData::from(r),
                Err(e) => return json_error(400, &format!("Invalid JSON: {e}")),
            };
            let incoming = route_cfg::normalize_route(&incoming);
            if route_cfg::is_auto_id(&incoming.id) {
                return json_error(400, "Built-in route \"auto\" already exists; use PUT to update it");
            }
            if let Err(e) = route_cfg::validate_route(&incoming) {
                return json_error(400, &e);
            }
            let _guard = state.write_lock.lock().unwrap_or_else(|e| e.into_inner());
            let cur = state.device().routes;
            if cur.iter().any(|r| r.id.trim().eq_ignore_ascii_case(&incoming.id)) {
                return json_error(409, &format!("route id {:?} already exists", incoming.id));
            }
            let mut next = cur;
            next.push(incoming);
            match persist_routes_locked(&state, &next) {
                Ok(()) => {}
                Err(e) => return json_error(500, &e),
            }
            drop(_guard);
            let snap = state.snapshot();
            let mut resp = Json(RoutesWriteBody {
                status: "ok",
                routes: routes_status_json_with_frozen(&state, &snap),
            })
            .into_response();
            *resp.status_mut() = StatusCode::CREATED;
            resp
        }
        Method::PUT => {
            if body.len() > (1 << 20) {
                return json_error(400, "Invalid JSON: http: request body too large");
            }
            #[derive(Deserialize)]
            struct PutPayload {
                #[serde(default)]
                original_id: String,
                route: RouteIn,
            }
            let payload: PutPayload = match serde_json::from_slice(&body) {
                Ok(p) => p,
                Err(e) => return json_error(400, &format!("Invalid JSON: {e}")),
            };
            let incoming = route_cfg::normalize_route(&RouteData::from(payload.route));
            let mut orig_id = payload.original_id.trim().to_string();
            if orig_id.is_empty() {
                orig_id = incoming.id.clone();
            }
            if route_cfg::is_auto_id(&orig_id) && !route_cfg::is_auto_id(&incoming.id) {
                return json_error(400, "Built-in route \"auto\" cannot be renamed");
            }
            if !route_cfg::is_auto_id(&orig_id) && route_cfg::is_auto_id(&incoming.id) {
                return json_error(400, "Cannot rename a custom route to reserved id \"auto\"");
            }
            if let Err(e) = route_cfg::validate_route(&incoming) {
                return json_error(400, &e);
            }
            let _guard = state.write_lock.lock().unwrap_or_else(|e| e.into_inner());
            let cur = state.device().routes;
            let mut next: Vec<RouteData> = Vec::new();
            let mut replaced = false;
            for existing in &cur {
                if existing.id.trim().eq_ignore_ascii_case(&orig_id) {
                    next.push(incoming.clone());
                    replaced = true;
                    continue;
                }
                if existing.id.trim().eq_ignore_ascii_case(&incoming.id) {
                    return json_error(409, &format!("route id {:?} already exists", incoming.id));
                }
                next.push(existing.clone());
            }
            if !replaced {
                if route_cfg::is_auto_id(&incoming.id) {
                    let mut with_auto = vec![incoming.clone()];
                    with_auto.extend(next);
                    next = with_auto;
                } else {
                    return json_error(404, &format!("route {:?} not found", orig_id));
                }
            }
            match persist_routes_locked(&state, &next) {
                Ok(()) => {}
                Err(e) => return json_error(500, &e),
            }
            drop(_guard);
            let snap = state.snapshot();
            Json(RoutesWriteBody {
                status: "ok",
                routes: routes_status_json_with_frozen(&state, &snap),
            })
            .into_response()
        }
        Method::DELETE => {
            let id = q.get("id").map(|s| s.trim().to_string()).unwrap_or_default();
            if id.is_empty() {
                return json_error(400, "Missing route id");
            }
            if route_cfg::is_auto_id(&id) {
                return json_error(400, "Built-in route \"auto\" cannot be deleted");
            }
            let _guard = state.write_lock.lock().unwrap_or_else(|e| e.into_inner());
            let cur = state.device().routes;
            let mut next: Vec<RouteData> = Vec::new();
            let mut removed = false;
            for existing in &cur {
                if existing.id.trim().eq_ignore_ascii_case(&id) {
                    removed = true;
                    continue;
                }
                next.push(existing.clone());
            }
            if !removed {
                return json_error(404, &format!("route {:?} not found", id));
            }
            match persist_routes_locked(&state, &next) {
                Ok(()) => {}
                Err(e) => return json_error(500, &e),
            }
            drop(_guard);
            let snap = state.snapshot();
            Json(RoutesWriteBody {
                status: "ok",
                routes: routes_status_json_with_frozen(&state, &snap),
            })
            .into_response()
        }
        _ => json_error(405, "Method not allowed"),
    }
}

// -- /api/config ------------------------------------------------------------

#[derive(Serialize)]
struct ConfigJson {
    host: String,
    port: String,
    proxy_url: String,
    db_path: String,
    api_key: String,
    default_model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    fallback_model: String,
    active_providers: Option<Vec<String>>,
    affinity_policy: String,
    allow_lan: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    auto_fallback: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    log_retention_days: Option<i64>,
    verbose_logging: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    launch_at_login: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minimize_to_tray: Option<bool>,
    setup_completed: bool,
    providers: Vec<crate::device_config::ProviderFull>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    routes: Vec<RouteJson>,
}

#[derive(Serialize)]
struct LanJson {
    allow_lan: bool,
    listen_allow_lan: bool,
    listen_port: String,
    pending_restart: bool,
    local_ip: String,
    port: String,
    lan_url: String,
}

#[derive(Serialize)]
struct ConfigResponse {
    config: ConfigJson,
    listen_port: String,
    listen_allow_lan: bool,
    pending_restart: bool,
    host_os: &'static str,
    host_arch: &'static str,
    version: String,
    lan: LanJson,
}

#[cfg(unix)]
fn get_local_ip() -> String {
    // Go getLocalIP (server.go:2258): first non-loopback IPv4 starting
    // 192.168. / 10. / 172. via interface enumeration.
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 || head.is_null() {
            return String::new();
        }
        let mut result = String::new();
        let mut cur = head;
        let mut guard = 0usize;
        while !cur.is_null() && guard < 256 {
            guard += 1;
            let node = &*cur;
            if !node.ifa_addr.is_null() && (*node.ifa_addr).sa_family as i32 == libc::AF_INET {
                let sin = node.ifa_addr as *const libc::sockaddr_in;
                // s_addr is stored in network byte order (memory order ==
                // dotted-quad order), so native-endian bytes are the octets.
                let octets = (*sin).sin_addr.s_addr.to_ne_bytes();
                let s = format!("{}.{}.{}.{}", octets[0], octets[1], octets[2], octets[3]);
                if s.starts_with("192.168.") || s.starts_with("10.") || s.starts_with("172.") {
                    result = s;
                    break;
                }
            }
            cur = node.ifa_next;
        }
        libc::freeifaddrs(head);
        result
    }
}

#[cfg(not(unix))]
fn get_local_ip() -> String {
    // Pure routing-table lookup (no packets sent) to find the preferred private IPv4.
    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("192.0.2.1:80").is_ok() {
            if let Ok(std::net::SocketAddr::V4(addr)) = sock.local_addr() {
                let octets = addr.ip().octets();
                let is_private = octets[0] == 10
                    || (octets[0] == 192 && octets[1] == 168)
                    || (octets[0] == 172 && (16..=31).contains(&octets[1]));
                if is_private {
                    return addr.ip().to_string();
                }
            }
        }
    }
    String::new()
}

fn get_config_response(state: &ApiState) -> Response {
    let snap = state.snapshot();
    let dev = state.device();
    let mut providers = crate::device_config::snapshot_to_full_providers(&snap);
    for p in &mut providers {
        p.api_key = crate::device_config::mask_secret_key(&p.api_key);
        p.credentials_json = if p.credentials_json.trim().is_empty() {
            String::new()
        } else {
            "••••••••".to_string()
        };
    }
    let cfg_allow_lan = dev.cfg_allow_lan();
    let listen_port = state.port_str();
    let pending_restart = (!dev.port.is_empty() && dev.port != listen_port)
        || cfg_allow_lan != state.listen_allow_lan;
    let local_ip = get_local_ip();
    let lan_url = if !local_ip.is_empty() {
        format!("http://{local_ip}:{listen_port}")
    } else {
        String::new()
    };
    Json(ConfigResponse {
        config: ConfigJson {
            host: dev.host.clone(),
            port: dev.port.clone(),
            proxy_url: dev.proxy_url.clone(),
            db_path: state.pool.db_path().display().to_string(),
            api_key: crate::device_config::mask_secret_key(&dev.api_key),
            default_model: dev.default_model.clone(),
            fallback_model: dev.fallback_model.clone(),
            active_providers: dev.active_providers.clone(),
            affinity_policy: dev.affinity_policy.clone(),
            allow_lan: dev.allow_lan,
            auto_fallback: dev.auto_fallback,
            log_retention_days: dev.log_retention_days,
            verbose_logging: dev.verbose_logging,
            launch_at_login: Some(dev.is_launch_at_login_enabled()),
            minimize_to_tray: dev.minimize_to_tray,
            setup_completed: dev.setup_completed,
            providers,
            routes: dev.routes.iter().map(route_to_json).collect(),
        },
        listen_port: listen_port.clone(),
        listen_allow_lan: state.listen_allow_lan,
        pending_restart,
        host_os: go_os_name(),
        host_arch: go_arch_name(),
        version: state.version.clone(),
        lan: LanJson {
            allow_lan: cfg_allow_lan,
            listen_allow_lan: state.listen_allow_lan,
            listen_port,
            pending_restart,
            local_ip,
            port: dev.port.clone(),
            lan_url,
        },
    })
    .into_response()
}

#[derive(Deserialize, Default)]
struct IncomingConfig {
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    port: Option<String>,
    #[serde(default)]
    proxy_url: Option<String>,
    #[serde(default)]
    db_path: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    default_model: Option<String>,
    #[serde(default)]
    fallback_model: Option<String>,
    #[serde(default)]
    active_providers: Option<Vec<String>>,
    #[serde(default)]
    affinity_policy: Option<String>,
    #[serde(default)]
    allow_lan: Option<bool>,
    #[serde(default)]
    auto_fallback: Option<bool>,
    #[serde(default)]
    log_retention_days: Option<i64>,
    #[serde(default)]
    verbose_logging: Option<bool>,
    #[serde(default)]
    launch_at_login: Option<bool>,
    #[serde(default)]
    minimize_to_tray: Option<bool>,
    #[serde(default)]
    setup_completed: Option<bool>,
    #[serde(default)]
    providers: Option<Vec<crate::device_config::ProviderFull>>,
    #[serde(default)]
    routes: Option<Vec<RouteIn>>,
}

#[derive(Serialize)]
struct ConfigPostBody {
    success: bool,
    restart_required: bool,
    message: String,
}

fn post_config_response(state: &ApiState, body: &Bytes) -> Response {
    if body.len() > (8 << 20) {
        return json_error(400, "Failed to read request body: http: request body too large");
    }
    let root: serde_json::Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => return json_error(400, &format!("Invalid JSON: {e}")),
    };
    // Go unwraps {"config": {...}} when present and non-null; rawFields are
    // the inner object's keys (presence drives preservation semantics).
    let (inner, raw_fields): (serde_json::Value, HashSet<String>) = match root.get("config") {
        Some(cfg) if !cfg.is_null() => {
            let fields = cfg
                .as_object()
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default();
            (cfg.clone(), fields)
        }
        _ => {
            let fields = root
                .as_object()
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default();
            (root.clone(), fields)
        }
    };
    let incoming: IncomingConfig = match serde_json::from_value(inner) {
        Ok(c) => c,
        Err(e) => return json_error(400, &format!("Invalid JSON: {e}")),
    };

    // Custom header/body validation runs before any state change (Go order).
    if let Some(providers) = &incoming.providers {
        for p in providers {
            if let Some(headers) = &p.custom_headers {
                if let Err(e) = crate::device_config::validate_custom_headers(headers) {
                    return json_error(
                        400,
                        &format!("Invalid custom headers for provider {}: {e}", p.name),
                    );
                }
            }
            if let Some(cbody) = &p.custom_body {
                if let Err(e) = crate::device_config::validate_custom_body(cbody) {
                    return json_error(
                        400,
                        &format!("Invalid custom body for provider {}: {e}", p.name),
                    );
                }
            }
        }
    }

    let _guard = state.write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let old_device = state.device();
    let snap = state.snapshot();
    let old_providers = crate::device_config::snapshot_to_full_providers(&snap);

    let mut new_device = old_device.clone();
    if let Some(v) = &incoming.host {
        if !v.is_empty() { new_device.host = v.clone(); }
    }
    if let Some(v) = &incoming.port {
        if !v.is_empty() { new_device.port = v.clone(); }
    }
    if let Some(v) = &incoming.default_model {
        if !v.is_empty() { new_device.default_model = v.clone(); }
    }
    if raw_fields.contains("proxy_url") {
        new_device.proxy_url = incoming.proxy_url.clone().unwrap_or_default();
    }
    if !raw_fields.contains("api_key") {
        // keep old (already cloned)
    } else {
        let v = incoming.api_key.clone().unwrap_or_default();
        if !crate::device_config::is_masked_secret(&v) {
            new_device.api_key = v;
        }
    }
    if raw_fields.contains("allow_lan") {
        new_device.allow_lan = incoming.allow_lan.unwrap_or(false);
        if !new_device.allow_lan && new_device.host == "0.0.0.0" {
            new_device.host = "127.0.0.1".to_string();
        }
    }
    if raw_fields.contains("verbose_logging") {
        new_device.verbose_logging = incoming.verbose_logging.unwrap_or(false);
    }
    if incoming.launch_at_login.is_none() {
        new_device.launch_at_login = Some(old_device.is_launch_at_login_enabled());
    } else {
        new_device.launch_at_login = incoming.launch_at_login;
    }
    if !raw_fields.contains("setup_completed") {
        // keep old
    } else {
        new_device.setup_completed = incoming.setup_completed.unwrap_or(false);
    }
    new_device.auto_fallback = Some(
        incoming
            .auto_fallback
            .unwrap_or_else(|| old_device.is_auto_fallback_enabled()),
    );
    new_device.log_retention_days = Some(
        incoming
            .log_retention_days
            .unwrap_or_else(|| old_device.effective_log_retention_days()),
    );
    new_device.minimize_to_tray = Some(
        incoming
            .minimize_to_tray
            .unwrap_or_else(|| old_device.is_minimize_to_tray_enabled()),
    );
    if raw_fields.contains("fallback_model") {
        new_device.fallback_model = incoming.fallback_model.clone().unwrap_or_default();
    }
    if let Some(v) = &incoming.db_path {
        if !v.is_empty() { new_device.db_path = v.clone(); }
    }
    if let Some(v) = &incoming.affinity_policy {
        if !v.is_empty() { new_device.affinity_policy = v.clone(); }
    }

    // Providers with Go preservation semantics for omitted/masked fields.
    let mut new_providers: Vec<crate::device_config::ProviderFull> =
        if !raw_fields.contains("providers") && !old_providers.is_empty() {
            old_providers.clone()
        } else {
            incoming.providers.clone().unwrap_or_default()
        };
    for i in 0..new_providers.len() {
        let oldp = old_providers
            .iter()
            .find(|o| o.name.trim().eq_ignore_ascii_case(new_providers[i].name.trim()))
            .cloned();
        if let Some(oldp) = oldp {
            let p = &mut new_providers[i];
            if crate::device_config::is_masked_secret(&p.api_key) || p.api_key.is_empty() {
                p.api_key = oldp.api_key.clone();
            }
            let cred = p.credentials_json.clone();
            if crate::device_config::is_masked_secret(&cred)
                || (cred.trim().is_empty()
                    && p.effective_auth_type() == "credentials_json"
                    && !oldp.credentials_json.is_empty())
            {
                p.credentials_json = oldp.credentials_json.clone();
            }
            if p.model_status.is_none() { p.model_status = oldp.model_status.clone(); }
            if p.model_pricing.is_none() { p.model_pricing = oldp.model_pricing.clone(); }
            if p.model_context.is_none() { p.model_context = oldp.model_context.clone(); }
            if p.model_free.is_none() { p.model_free = oldp.model_free.clone(); }
            if p.free.is_none() { p.free = oldp.free; }
            if p.custom_headers.is_none() { p.custom_headers = oldp.custom_headers.clone(); }
            if p.custom_body.is_none() { p.custom_body = oldp.custom_body.clone(); }
            if p.source.is_empty() { p.source = oldp.source.clone(); }
            if p.quota_spec.is_none() { p.quota_spec = oldp.quota_spec.clone(); }
            if p.model_quotas.is_none() { p.model_quotas = oldp.model_quotas.clone(); }
            let endpoint_changed = p.base_url.trim() != oldp.base_url.trim()
                || !p.provider_type.trim().eq_ignore_ascii_case(oldp.provider_type.trim());
            if endpoint_changed && p.models_fetched_at == oldp.models_fetched_at {
                p.models_fetched_at = 0;
            } else if p.models_fetched_at == 0 && oldp.models_fetched_at > 0 && !endpoint_changed {
                p.models_fetched_at = oldp.models_fetched_at;
            }
        }
        // Single credential mechanism per provider (Go).
        if new_providers[i].effective_auth_type() == "credentials_json" {
            new_providers[i].api_key.clear();
        } else {
            new_providers[i].credentials_json.clear();
        }
    }

    if raw_fields.contains("active_providers") {
        new_device.active_providers = incoming.active_providers.clone();
    } else {
        new_device.active_providers = old_device.active_providers.clone();
    }

    if !raw_fields.contains("routes") {
        new_device.routes = old_device.routes.clone();
    } else {
        let raw_routes: Vec<RouteData> = incoming
            .routes
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(RouteData::from)
            .collect();
        // Task/Go ValidateRoutes duplicate semantics: reject duplicates in
        // the raw list (Go HTTP layer pre-dedups via NormalizeRoutes — the
        // Rust surface follows ValidateRoutes itself; see checklist).
        if let Some(dup) = route_cfg::find_duplicate_route_id(&raw_routes) {
            drop(_guard);
            return json_error(400, &format!("Invalid routes: duplicate route id {dup:?}"));
        }
        let normalized = route_cfg::normalize_routes(&raw_routes);
        if let Err(e) = route_cfg::validate_routes(&normalized) {
            drop(_guard);
            return json_error(400, &format!("Invalid routes: {e}"));
        }
        new_device.routes = normalized;
    }

    crate::device_config::sanitize_active_providers(&mut new_device, &new_providers);

    if let Err(e) = crate::device_config::save_secrets_and_providers(
        &state.pool,
        &new_device,
        &new_providers,
        true,
    ) {
        drop(_guard);
        return json_error(500, &format!("Failed to save credentials to SQLite: {e}"));
    }
    if let Err(e) = crate::device_config::save_config_toml(&state.data_dir, &new_device) {
        let _ = crate::device_config::save_secrets_and_providers(
            &state.pool,
            &old_device,
            &old_providers,
            false,
        );
        drop(_guard);
        return json_error(500, &format!("Failed to save device config: {e}"));
    }

    state.set_device(new_device.clone());
    if let Err(e) = state.reload_snapshot_only() {
        eprintln!("[lapwingd] warn: catalog reload after config save failed: {e}");
    }
    state.set_master_key(load_master_key(&state.pool));
    drop(_guard);

    if raw_fields.contains("launch_at_login") {
        let enabled = new_device.is_launch_at_login_enabled();
        if let Err(e) = crate::device_config::sync_launch_at_login(enabled) {
            eprintln!("[lapwingd] warn: launch_at_login sync failed: {e}");
        }
    }

    let new_listen_lan = new_device.cfg_allow_lan();
    let restart_required =
        new_device.port != state.port_str() || new_listen_lan != state.listen_allow_lan;
    Json(ConfigPostBody {
        success: true,
        restart_required,
        message: if restart_required {
            "Configuration saved (port or LAN bind changes take effect after gateway restart)"
                .to_string()
        } else {
            "Configuration saved and applied".to_string()
        },
    })
    .into_response()
}

async fn api_config(State(state): State<ApiState>, method: Method, body: Bytes) -> Response {
    match method {
        Method::GET => get_config_response(&state),
        Method::POST => post_config_response(&state, &body),
        _ => json_error(405, "Method Not Allowed"),
    }
}

// -- /api/models pagination ---------------------------------------------------

#[derive(Serialize)]
struct ApiModelsPage {
    object: &'static str,
    data: Vec<ModelEntryJson>,
    total: usize,
    offset: usize,
    limit: usize,
    has_more: bool,
    first_id: Option<String>,
    last_id: Option<String>,
}

#[derive(Serialize)]
struct ApiModelsDual {
    object: &'static str,
    data: Vec<ModelEntryJson>,
    models: Vec<GeminiEntry>,
    has_more: bool,
    first_id: Option<String>,
    last_id: Option<String>,
}

fn parse_usize(q: &HashMap<String, String>, key: &str) -> Option<usize> {
    q.get(key).and_then(|v| v.trim().parse::<usize>().ok())
}

async fn api_models_paginated(
    State(state): State<ApiState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let show_all = q.get("all").map(|v| v == "true").unwrap_or(false);
    let snap = state.snapshot();
    let now = now_unix();
    let now_rfc = crate::backup::format_rfc3339_utc(now);
    let entries = collect_catalog_entries(&snap, show_all, now, &now_rfc);

    let has_pagination = q.contains_key("offset") || q.contains_key("limit");
    let has_filters = q.contains_key("q") || q.contains_key("provider") || q.contains_key("free");
    if q.get("format").map(|v| v == "dual").unwrap_or(false) || (!has_pagination && !has_filters) {
        // Legacy full dual-shape list (Go handleModels response), ignoring
        // pagination params exactly like Go ignores them.
        let first_id = entries.first().map(|e| e.json.id.clone());
        let last_id = entries.last().map(|e| e.json.id.clone());
        let models: Vec<GeminiEntry> = entries.iter().map(gemini_entry).collect();
        return Json(ApiModelsDual {
            object: "list",
            data: entries.into_iter().map(|e| e.json).collect(),
            models,
            has_more: false,
            first_id,
            last_id,
        })
        .into_response();
    }

    let q_lower = q.get("q").map(|s| s.to_lowercase()).filter(|s| !s.is_empty());
    let provider_lower = q
        .get("provider")
        .map(|s| s.to_lowercase())
        .filter(|s| !s.is_empty());
    let free_filter: Option<bool> = q.get("free").and_then(|v| match v.trim().to_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    });

    let filtered: Vec<CatalogEntryInternal> = entries
        .into_iter()
        .filter(|e| {
            if let Some(needle) = &q_lower {
                if !e.json.id.to_lowercase().contains(needle.as_str()) {
                    return false;
                }
            }
            if let Some(needle) = &provider_lower {
                let hit = e.json.providers.iter().chain(e.all_providers.iter())
                    .any(|p| p.to_lowercase() == *needle);
                if !hit {
                    return false;
                }
            }
            if let Some(want_free) = free_filter {
                if e.free_known_true != want_free {
                    return false;
                }
            }
            true
        })
        .collect();

    let total = filtered.len();
    let offset = parse_usize(&q, "offset").unwrap_or(0);
    let mut limit = parse_usize(&q, "limit").unwrap_or(100);
    if limit == 0 {
        limit = 100;
    }
    if limit > 1000 {
        limit = 1000;
    }
    let page: Vec<ModelEntryJson> = filtered
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|e| e.json)
        .collect();
    let has_more = offset + page.len() < total;
    let first_id = page.first().map(|e| e.id.clone());
    let last_id = page.last().map(|e| e.id.clone());
    Json(ApiModelsPage {
        object: "list",
        data: page,
        total,
        offset,
        limit,
        has_more,
        first_id,
        last_id,
    })
    .into_response()
}

async fn api_models_single(
    State(state): State<ApiState>,
    method: Method,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    single_openai(State(state), method, HeaderMap::new(), Path(id), Query(q), Bytes::new()).await
}

// ---------------------------------------------------------------------------
// M3 inference endpoints (OpenAI Chat/Responses, Anthropic Messages)
// ---------------------------------------------------------------------------

use crate::adapter::{self, Protocol};
use crate::metrics::{AttemptRecord, NewRequestRecord};

fn inference_error_for(inbound: Protocol, status: u16, message: &str, typ: &str, code: &str) -> Response {
    if inbound == Protocol::Messages {
        let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return (
            status_code,
            Json(serde_json::json!({
                "type": "error",
                "error": {
                    "type": typ,
                    "message": message,
                }
            })),
        )
            .into_response();
    }
    if inbound == Protocol::Gemini {
        return gemini_error(status, adapter::grpc_status_for_http(status), message);
    }
    inference_error(status, message, typ, code)
}

fn inference_error(status: u16, message: &str, typ: &str, code: &str) -> Response {
    let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status_code,
        Json(serde_json::json!({
            "error": {
                "message": message,
                "type": typ,
                "code": code,
            }
        })),
    )
        .into_response()
}

fn model_from_body(body: &serde_json::Value, cfg: &crate::device_config::DeviceConfig) -> String {
    if let Some(m) = body.get("model").and_then(|v| v.as_str()) {
        if !m.trim().is_empty() {
            return m.trim().to_string();
        }
    }
    if !cfg.default_model.trim().is_empty() {
        return cfg.default_model.trim().to_string();
    }
    "auto".to_string()
}

fn target_provider_from(
    headers: &HeaderMap,
    body: &serde_json::Value,
) -> Option<String> {
    for name in ["x-target-provider", "x-provider", "x-gateway-provider"] {
        if let Some(v) = header_str(headers, name) {
            let trimmed = v.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("auto") {
                return Some(trimmed.to_string());
            }
        }
    }
    for key in ["target_provider", "provider"] {
        if let Some(v) = body.get(key).and_then(|v| v.as_str()) {
            let trimmed = v.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("auto") {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn affinity_key_from(headers: &HeaderMap, body: &serde_json::Value) -> String {
    for name in ["x-opencode-session", "x-session-id", "x-gateway-session"] {
        if let Some(v) = header_str(headers, name) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    if let Some(v) = body
        .get("metadata")
        .and_then(|m| m.get("session_id").or_else(|| m.get("session")))
        .and_then(|v| v.as_str())
    {
        if !v.trim().is_empty() {
            return v.trim().to_string();
        }
    }
    // Deterministic first-user-message fingerprint (Go affinity baseKey).
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut found = false;
    if let Some(msgs) = body.get("messages").and_then(|v| v.as_array()) {
        for m in msgs {
            if m.get("role").and_then(|v| v.as_str()) == Some("user") {
                m.get("content").map(|c| c.to_string()).unwrap_or_default().hash(&mut hasher);
                found = true;
                break;
            }
        }
    } else if let Some(input) = body.get("input") {
        input.to_string().hash(&mut hasher);
        found = true;
    }
    if found {
        format!("first:{:x}", hasher.finish())
    } else {
        String::new()
    }
}

fn client_name_from(headers: &HeaderMap) -> String {
    let raw_ua = header_str(headers, "user-agent").unwrap_or("").trim();
    let ua = raw_ua.to_ascii_lowercase();
    let title = header_str(headers, "x-title").unwrap_or("").trim().to_ascii_lowercase();
    let x_lapwing_client = header_str(headers, "x-lapwing-client").unwrap_or("").trim();
    if ua.starts_with("lapwing-check") {
        return "Lapwing-Check".to_string();
    }
    if x_lapwing_client.eq_ignore_ascii_case("mcp") || ua.starts_with("lapwing-mcp") {
        return "MCP Client".to_string();
    }
    if header_str(headers, "x-opencode-session").map(|s| !s.trim().is_empty()).unwrap_or(false)
        || ua.contains("opencode") || title.contains("opencode")
    {
        return "OpenCode".to_string();
    }
    if header_str(headers, "x-codex-version").map(|s| !s.trim().is_empty()).unwrap_or(false)
        || header_str(headers, "originator").map(|s| s.to_ascii_lowercase().contains("codex")).unwrap_or(false)
        || ua.contains("codex")
    {
        return "Codex".to_string();
    }
    if ua.contains("claude-desktop") || ua.contains("claude desktop") || title.contains("claude desktop") {
        return "Claude Desktop".to_string();
    }
    if ua.contains("claude") {
        return "Claude Code".to_string();
    }
    if ua.contains("openclaw") || title.contains("openclaw") {
        return "OpenClaw".to_string();
    }
    if ua.contains("hermes") || title.contains("hermes") {
        return "Hermes Agent".to_string();
    }
    if ua.contains("pi-coding-agent") {
        return "Pi".to_string();
    }
    if ua.contains("antigravity") {
        return "Antigravity CLI".to_string();
    }
    if ua.contains("cursor") || title.contains("cursor") {
        return "Cursor".to_string();
    }
    if !raw_ua.is_empty() {
        let first = raw_ua.split_whitespace().next().unwrap_or(raw_ua);
        let prod = first.split('/').next().unwrap_or(first).trim();
        if !prod.is_empty() && prod.len() <= 20 {
            return prod.to_string();
        }
    }
    "OpenAI Client".to_string()
}

async fn prefetch_public_media(client: &reqwest::Client, value: &mut serde_json::Value) {
    use base64::Engine as _;
    match value {
        serde_json::Value::Array(arr) => {
            for item in arr.iter_mut() {
                Box::pin(prefetch_public_media(client, item)).await;
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(url_val) = map.get("url").and_then(|v| v.as_str()).map(|s| s.to_string()) {
                if (url_val.starts_with("http://") || url_val.starts_with("https://"))
                    && !adapter::is_private_media_url(&url_val)
                    && adapter::validate_upstream_url(&url_val).is_ok()
                {
                    if let Ok(resp) = client.get(&url_val).timeout(std::time::Duration::from_secs(8)).send().await {
                        if resp.status().is_success() {
                            let mime = resp.headers().get("content-type")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("application/octet-stream")
                                .split(';').next().unwrap_or("application/octet-stream").trim().to_string();
                            if let Ok(bytes) = resp.bytes().await {
                                if bytes.len() <= 5 * 1024 * 1024 {
                                    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
                                    map.insert("url".to_string(), serde_json::Value::String(format!("data:{mime};base64,{encoded}")));
                                }
                            }
                        }
                    }
                }
            }
            for (_, child) in map.iter_mut() {
                Box::pin(prefetch_public_media(client, child)).await;
            }
        }
        _ => {}
    }
}

async fn handle_inference_with_opts(
    state: ApiState,
    headers: HeaderMap,
    inbound: Protocol,
    body: Bytes,
    is_playground: bool,
) -> Response {
    if !is_playground && state.paused.load(std::sync::atomic::Ordering::SeqCst) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": {
                    "message": "Gateway is currently paused. Resume service from dashboard.",
                    "type": "gateway_paused",
                    "code": 503
                }
            })),
        )
            .into_response();
    }
    let json_body: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return inference_error_for(
                inbound,
                400,
                &format!("Invalid JSON: {e}"),
                "invalid_request_error",
                "invalid_json",
            )
        }
    };
    if !json_body.is_object() {
        return inference_error_for(
            inbound,
            400,
            "request body must be a JSON object",
            "invalid_request_error",
            "invalid_request",
        );
    }

    let snap = state.snapshot();
    let cfg = state.device();
    let requested_model = model_from_body(&json_body, &cfg);
    let target_provider = target_provider_from(&headers, &json_body);
    let no_fallback = header_str(&headers, "x-no-fallback")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
        || header_str(&headers, "x-test")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
    let affinity_key = affinity_key_from(&headers, &json_body);
    let client = if is_playground {
        "playground".to_string()
    } else {
        client_name_from(&headers)
    };

    let candidates = match crate::router::resolve_candidates(
        &snap,
        &state.router,
        &cfg,
        &requested_model,
        target_provider.as_deref(),
        no_fallback,
        &affinity_key,
    ) {
        Ok(c) => c,
        Err(e) => {
            let msg = e.message();
            let (status, typ, code, retry_after_secs) = match &e {
                crate::router::ResolveError::AllFrozen(provs) => {
                    let secs = state.router.frozen_retry_after(provs).as_secs().max(1);
                    let (st, t, c) = adapter::classify_upstream_error(&msg);
                    (st, t, c, Some(secs))
                }
                _ => {
                    let (st, t, c) = adapter::classify_upstream_error(&msg);
                    (st, t, c, None)
                }
            };
            let mut resp = inference_error_for(inbound, status, &msg, typ, code);
            if let Some(secs) = retry_after_secs {
                if let Ok(hv) = HeaderValue::from_str(&secs.to_string()) {
                    resp.headers_mut().insert("retry-after", hv);
                }
            }
            return resp;
        }
    };

    let start_all = std::time::Instant::now();
    let mut attempts: Vec<AttemptRecord> = Vec::new();
    let mut last_error: Option<(u16, String, String)> = None;
    let mut counted_429: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (idx, cand) in candidates.iter().enumerate() {
        let ordinal = (idx + 1) as i64;
        let Some(provider) = snap.provider_by_name(&cand.provider) else {
            last_error = Some((502, format!("provider {} disappeared", cand.provider), "upstream_error".into()));
            continue;
        };
        let provider_secret = snap.arena_str(provider.api_key).trim().to_string();
        let vertex_oauth = if adapter::upstream_kind(snap.arena_str(provider.provider_type))
            == adapter::UpstreamKind::GeminiVertex
            && snap.arena_str(provider.api_key).trim().is_empty()
            && !snap.arena_str(provider.credentials_json).trim().is_empty()
        {
            match adapter::vertex_service_account_token(snap.arena_str(provider.credentials_json)).await {
                Ok(tok) => Some(tok),
                Err(e) => {
                    last_error = Some((502, e, "upstream_error".into()));
                    break;
                }
            }
        } else {
            None
        };
        let kind_for_media = adapter::upstream_kind(snap.arena_str(provider.provider_type));
        let mut attempt_body = json_body.clone();
        if !adapter::same_protocol(inbound, kind_for_media) {
            prefetch_public_media(&state.upstream_client, &mut attempt_body).await;
        }
        let prepared = match adapter::prepare_request_with_token(
            &snap,
            provider,
            &cand.model,
            inbound,
            &attempt_body,
            &headers,
            Some(&state.signatures),
            vertex_oauth.as_deref(),
        ) {
            Ok(p) => p,
            Err(msg) => {
                let outcome = if msg.contains("blocked") {
                    "ssrf_blocked"
                } else if msg.contains("not implemented") {
                    "unsupported_provider"
                } else {
                    "invalid_request"
                };
                attempts.push(AttemptRecord {
                    ordinal,
                    provider: cand.provider.clone(),
                    model: cand.model.clone(),
                    outcome: outcome.to_string(),
                    status_code: 0,
                    duration_ms: 0,
                    error_summary: msg.chars().take(200).collect(),
                });
                let status = if outcome == "unsupported_provider" { 400 } else { 502 };
                last_error = Some((status, msg, outcome.to_string()));
                break;
            }
        };
        let body_bytes = match serde_json::to_vec(&prepared.body) {
            Ok(b) => b,
            Err(e) => {
                last_error = Some((400, e.to_string(), "invalid_request".into()));
                break;
            }
        };
        let attempt_start = std::time::Instant::now();
        // Go acquireLease: count the dispatched request against the
        // provider/model quota bucket (RPM window + daily count).
        state
            .router
            .record_request(&snap, &cand.provider, &cand.model);
        let mut rb = state
            .upstream_client
            .post(&prepared.url)
            .body(body_bytes);
        if !prepared.stream {
            rb = rb.timeout(std::time::Duration::from_secs(120));
        }
        rb = match adapter::apply_headers(rb, &prepared.headers) {
            Ok(b) => b,
            Err(e) => {
                last_error = Some((400, e, "invalid_request".into()));
                break;
            }
        };
        let _in_flight_guard = state.router.acquire_in_flight(&cand.provider, &cand.model);
        let prov_type = snap.arena_str(provider.provider_type).to_string();
        let prov_base_url = snap.arena_str(provider.base_url).to_string();
        let send_res = if prepared.stream {
            match tokio::time::timeout(std::time::Duration::from_secs(120), rb.send()).await {
                Ok(r) => r.map_err(|e| format!("upstream request failed: {e}")),
                Err(_) => Err("upstream request timed out waiting for response headers".to_string()),
            }
        } else {
            rb.send()
                .await
                .map_err(|e| format!("upstream request failed: {e}"))
        };
        let resp = match send_res {
            Ok(r) => r,
            Err(raw_msg) => {
                let dur = attempt_start.elapsed().as_millis() as i64;
                let msg = adapter::redact_query_secret(&raw_msg, &provider_secret);
                state.router.record_exec_failure(
                    &cand.provider,
                    &prov_type,
                    &prov_base_url,
                    &cand.model,
                    0,
                    &msg,
                    None,
                    &mut counted_429,
                );
                attempts.push(AttemptRecord {
                    ordinal,
                    provider: cand.provider.clone(),
                    model: cand.model.clone(),
                    outcome: adapter::classify_attempt_outcome(&msg).to_string(),
                    status_code: 502,
                    duration_ms: dur,
                    error_summary: msg.chars().take(200).collect(),
                });
                last_error = Some((502, msg, "upstream_error".into()));
                if idx + 1 < candidates.len() && !no_fallback && target_provider.is_none() {
                    continue;
                }
                break;
            }
        };
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(adapter::parse_retry_after_header);
            let text = resp.text().await.unwrap_or_default();
            let err = adapter::classify_upstream_status(status, &text);
            let err_message = adapter::redact_query_secret(&err.message, &provider_secret);
            state.router.record_exec_failure(
                &cand.provider,
                &prov_type,
                &prov_base_url,
                &cand.model,
                status,
                &err_message,
                retry_after,
                &mut counted_429,
            );
            let dur = attempt_start.elapsed().as_millis() as i64;
            attempts.push(AttemptRecord {
                ordinal,
                provider: cand.provider.clone(),
                model: cand.model.clone(),
                outcome: adapter::classify_attempt_outcome(&err_message).to_string(),
                status_code: adapter::extract_http_status_code(&err_message) as i64,
                duration_ms: dur,
                error_summary: err_message.chars().take(200).collect(),
            });
            let (err_st, _, err_code) = adapter::classify_upstream_error(&err_message);
            last_error = Some((err_st, err_message, err_code.to_string()));
            let can_failover = err.retryable
                && idx + 1 < candidates.len()
                && !no_fallback
                && target_provider.is_none();
            if can_failover {
                continue;
            }
            break;
        }

        // ---- success ----
        let dur = attempt_start.elapsed().as_millis() as i64;
        attempts.push(AttemptRecord {
            ordinal,
            provider: cand.provider.clone(),
            model: cand.model.clone(),
            outcome: "ok".to_string(),
            status_code: status as i64,
            duration_ms: dur,
            error_summary: String::new(),
        });
        let provider_name = cand.provider.clone();
        let model_name = cand.model.clone();
        state
            .router
            .record_affinity(&affinity_key, &provider_name, &model_name);

        if prepared.stream {
            if prepared.kind == adapter::UpstreamKind::Anthropic && !adapter::same_protocol(inbound, prepared.kind) {
                let ct = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !ct.contains("text/event-stream") {
                    last_error = Some((
                        502,
                        "upstream stream ended before message_stop".to_string(),
                        "upstream_error".to_string(),
                    ));
                    break;
                }
            }
            use futures_util::StreamExt;
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(16);
            let metrics = Arc::clone(&state.metrics);
            let router = Arc::clone(&state.router);
            let kind = prepared.kind;
            let attempts_task = attempts.clone();
            let requested_task = requested_model.clone();
            let client_task = client.clone();
            let affinity_task = affinity_key.clone();
            let start_task = start_all;
            let provider_task = provider_name.clone();
            let model_task = model_name.clone();
            let snap_task = Arc::clone(&snap);
            // Cross-protocol streams are translated event by event; same-protocol
            // streams relay the upstream bytes unchanged.
            let translate = !adapter::same_protocol(inbound, kind);
            let mut translator = if translate {
                Some(crate::stream::Translator::new(inbound, kind, &model_name))
            } else {
                None
            };
            tokio::spawn(async move {
                let mut stream = resp.bytes_stream();
                let mut acc: Vec<u8> = Vec::new();
                let mut ttft_ms: i64 = 0;
                let mut stream_err: Option<String> = None;
                let chunk_idle_timeout = std::time::Duration::from_secs(180);
                loop {
                    let next_item = match tokio::time::timeout(chunk_idle_timeout, stream.next()).await {
                        Ok(Some(item)) => item,
                        Ok(None) => break,
                        Err(_) => {
                            let err_msg = "upstream stream idle timeout after 180s".to_string();
                            stream_err = Some(err_msg.clone());
                            let _ = tx
                                .send(Err(std::io::Error::new(
                                    std::io::ErrorKind::TimedOut,
                                    err_msg,
                                )))
                                .await;
                            break;
                        }
                    };
                    match next_item {
                        Ok(chunk) => {
                            if ttft_ms == 0 {
                                ttft_ms = start_task.elapsed().as_millis() as i64;
                            }
                            if acc.len() < (1 << 20) {
                                acc.extend_from_slice(&chunk);
                            }
                            if let Some(tr) = translator.as_mut() {
                                let out = tr.push(&chunk);
                                if !out.is_empty() && tx.send(Ok(Bytes::from(out))).await.is_err() {
                                    break;
                                }
                            } else if tx.send(Ok(chunk)).await.is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            let err_msg = e.to_string();
                            stream_err = Some(err_msg.clone());
                            let _ = tx
                                .send(Err(std::io::Error::new(
                                    std::io::ErrorKind::Other,
                                    err_msg,
                                )))
                                .await;
                            break;
                        }
                    }
                }
                if stream_err.is_none() {
                    if let Some(tr) = translator.as_mut() {
                        let tail = tr.finish();
                        if !tail.is_empty() {
                            let _ = tx.send(Ok(Bytes::from(tail))).await;
                        }
                    }
                }
                let usage = adapter::extract_stream_usage(kind, &acc);
                let duration_total = start_task.elapsed().as_millis() as i64;
                if let Some(ref err_msg) = stream_err {
                    metrics.record(NewRequestRecord {
                        timestamp_epoch: crate::metrics::now_epoch(),
                        client: client_task,
                        requested_model: requested_task,
                        provider: provider_task,
                        model: model_task,
                        prompt_tokens: usage.prompt_tokens,
                        completion_tokens: usage.completion_tokens,
                        cached_tokens: usage.cached_tokens,
                        reasoning_tokens: usage.reasoning_tokens,
                        duration_ms: duration_total,
                        ttft_ms,
                        status_code: 502,
                        success: false,
                        error_msg: err_msg.clone(),
                        attempts: attempts_task,
                        modality: "chat".to_string(),
                        media_count: 0,
                        task_id: String::new(),
                    });
                    return;
                }
                router.record_affinity(&affinity_task, &provider_task, &model_task);
                router.record_success(&provider_task, &model_task);
                router.record_tokens(
                    &snap_task,
                    &provider_task,
                    &model_task,
                    usage.prompt_tokens,
                    usage.completion_tokens,
                );
                metrics.record(NewRequestRecord {
                    timestamp_epoch: crate::metrics::now_epoch(),
                    client: client_task,
                    requested_model: requested_task,
                    provider: provider_task,
                    model: model_task,
                    prompt_tokens: usage.prompt_tokens,
                    completion_tokens: usage.completion_tokens,
                    cached_tokens: usage.cached_tokens,
                    reasoning_tokens: usage.reasoning_tokens,
                    duration_ms: duration_total,
                    ttft_ms,
                    status_code: 200,
                    success: true,
                    error_msg: String::new(),
                    attempts: attempts_task,
                    modality: "chat".to_string(),
                    media_count: 0,
                    task_id: String::new(),
                });
            });
            let body_stream = Body::from_stream(
                tokio_stream::wrappers::ReceiverStream::new(rx),
            );
            let mut builder = Response::builder()
                .status(200)
                .header("content-type", "text/event-stream")
                .header("cache-control", "no-cache")
                .header("x-provider", &provider_name)
                .header("x-gateway-upstream", &provider_name)
                .header("x-gateway-model", &model_name);
            if let Ok(v) = HeaderValue::from_str(&provider_name) {
                builder = builder.header("x-provider", v);
            }
            return builder.body(body_stream).unwrap_or_else(|_| {
                inference_error(502, "failed to build streaming response", "server_error", "upstream_error")
            });
        }

        let raw = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                let msg = format!("read upstream response: {e}");
                last_error = Some((502, msg, "upstream_error".into()));
                break;
            }
        };
        let upstream_json: serde_json::Value =
            serde_json::from_slice(&raw).unwrap_or(serde_json::Value::Null);
        let usage = adapter::extract_usage(prepared.kind, &upstream_json);
        state.router.record_success(&provider_name, &model_name);
        state.router.record_tokens(
            &snap,
            &provider_name,
            &model_name,
            usage.prompt_tokens,
            usage.completion_tokens,
        );
        let same_protocol = adapter::same_protocol(inbound, prepared.kind);
        let out_bytes: Vec<u8> = if same_protocol {
            let mut val: serde_json::Value =
                serde_json::from_slice(&raw).unwrap_or(serde_json::Value::Null);
            if let Some(obj) = val.as_object_mut() {
                match inbound {
                    Protocol::Chat => {
                        obj.entry("created".to_string()).or_insert_with(|| serde_json::json!(now_unix()));
                        obj.insert("provider".to_string(), serde_json::json!(&provider_name));
                        if !requested_model.is_empty() {
                            obj.insert("model".to_string(), serde_json::json!(&requested_model));
                        }
                        let u = obj.entry("usage".to_string()).or_insert_with(|| serde_json::json!({}));
                        if let Some(uo) = u.as_object_mut() {
                            uo.entry("prompt_tokens_details".to_string())
                                .or_insert_with(|| serde_json::json!({"cached_tokens": usage.cached_tokens}));
                            uo.entry("completion_tokens_details".to_string())
                                .or_insert_with(|| serde_json::json!({"reasoning_tokens": usage.reasoning_tokens}));
                        }
                    }
                    Protocol::Responses => {
                        obj.entry("created_at".to_string()).or_insert_with(|| serde_json::json!(now_unix()));
                        if !requested_model.is_empty() {
                            obj.insert("model".to_string(), serde_json::json!(&requested_model));
                        }
                        if let Some(items) = obj.get_mut("output").and_then(|v| v.as_array_mut()) {
                            for (i, item) in items.iter_mut().enumerate() {
                                if let Some(io) = item.as_object_mut() {
                                    io.entry("id".to_string())
                                        .or_insert_with(|| serde_json::json!(format!("msg_{}_{}", now_unix(), i)));
                                }
                            }
                        }
                    }
                    Protocol::Messages => {
                        if !requested_model.is_empty() {
                            obj.insert("model".to_string(), serde_json::json!(&requested_model));
                        }
                        if let Some(u) = obj.get_mut("usage").and_then(|v| v.as_object_mut()) {
                            let cached = u.get("cache_read_input_tokens").and_then(|v| v.as_i64()).unwrap_or(0);
                            if let Some(inp) = u.get("input_tokens").and_then(|v| v.as_i64()) {
                                if cached > 0 && inp >= cached {
                                    u.insert("input_tokens".to_string(), serde_json::json!(inp - cached));
                                }
                            }
                            if u.get("cache_creation_input_tokens").and_then(|v| v.as_i64()) == Some(0) {
                                u.remove("cache_creation_input_tokens");
                            }
                        }
                    }
                    Protocol::Gemini => {
                        if !requested_model.is_empty() {
                            obj.insert("modelVersion".to_string(), serde_json::json!(&requested_model));
                        }
                    }
                }
                serde_json::to_vec(&val).unwrap_or_else(|_| raw.to_vec())
            } else {
                raw.to_vec()
            }
        } else {
            let ctx = adapter::ResponseContext {
                signatures: Some(&state.signatures),
                provider: &provider_name,
                model: &model_name,
            };
            let mut val = adapter::convert_response_with_ctx(
                prepared.kind,
                inbound,
                &upstream_json,
                Some(&ctx),
            );
            if let Some(obj) = val.as_object_mut() {
                match inbound {
                    Protocol::Chat => {
                        obj.entry("created".to_string()).or_insert_with(|| serde_json::json!(now_unix()));
                        obj.insert("provider".to_string(), serde_json::json!(&provider_name));
                        if !requested_model.is_empty() {
                            obj.insert("model".to_string(), serde_json::json!(&requested_model));
                        }
                    }
                    Protocol::Responses => {
                        obj.entry("created_at".to_string()).or_insert_with(|| serde_json::json!(now_unix()));
                        let id_str = obj.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        if !id_str.starts_with("resp_") {
                            obj.insert("id".to_string(), serde_json::json!(format!("resp_{}", now_unix())));
                        }
                        if !requested_model.is_empty() {
                            obj.insert("model".to_string(), serde_json::json!(&requested_model));
                        }
                        if let Some(items) = obj.get_mut("output").and_then(|v| v.as_array_mut()) {
                            for (i, item) in items.iter_mut().enumerate() {
                                if let Some(io) = item.as_object_mut() {
                                    io.entry("id".to_string())
                                        .or_insert_with(|| serde_json::json!(format!("msg_{}_{}", now_unix(), i)));
                                }
                            }
                        }
                    }
                    Protocol::Messages => {
                        let id_str = obj.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        if !id_str.starts_with("msg_") {
                            obj.insert("id".to_string(), serde_json::json!(format!("msg_{}", now_unix())));
                        }
                        if !requested_model.is_empty() {
                            obj.insert("model".to_string(), serde_json::json!(&requested_model));
                        }
                        if let Some(u) = obj.get_mut("usage").and_then(|v| v.as_object_mut()) {
                            if u.get("cache_creation_input_tokens").and_then(|v| v.as_i64()) == Some(0) {
                                u.remove("cache_creation_input_tokens");
                            }
                        }
                    }
                    Protocol::Gemini => {
                        if !requested_model.is_empty() {
                            obj.insert("modelVersion".to_string(), serde_json::json!(&requested_model));
                        }
                    }
                }
            }
            serde_json::to_vec(&val).unwrap_or_else(|_| raw.to_vec())
        };
        let duration_total = start_all.elapsed().as_millis() as i64;
        state.metrics.record(NewRequestRecord {
            timestamp_epoch: crate::metrics::now_epoch(),
            client,
            requested_model,
            provider: provider_name.clone(),
            model: model_name.clone(),
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            cached_tokens: usage.cached_tokens,
            reasoning_tokens: usage.reasoning_tokens,
            duration_ms: duration_total,
            ttft_ms: 0,
            status_code: status as i64,
            success: true,
            error_msg: String::new(),
            attempts,
            modality: "chat".to_string(),
            media_count: 0,
            task_id: String::new(),
        });
        let mut builder = Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .header("x-gateway-model", &model_name);
        if let Ok(v) = HeaderValue::from_str(&provider_name) {
            builder = builder
                .header("x-provider", v.clone())
                .header("x-gateway-upstream", v);
        }
        return builder.body(Body::from(out_bytes)).unwrap_or_else(|_| {
            inference_error(502, "failed to build response", "server_error", "upstream_error")
        });
    }

    // No candidate succeeded: log one failed row and return Go-identical classified error.
    let (_prev_status, message, _prev_code) = last_error.unwrap_or_else(|| {
        (
            502,
            "no upstream candidate succeeded".to_string(),
            "upstream_error".to_string(),
        )
    });
    let (status, typ, code) = adapter::classify_upstream_error(&message);
    let duration_total = start_all.elapsed().as_millis() as i64;
    let last_provider = attempts.last().map(|a| a.provider.clone()).unwrap_or_default();
    let last_model = attempts.last().map(|a| a.model.clone()).unwrap_or_default();
    state.metrics.record(NewRequestRecord {
        timestamp_epoch: crate::metrics::now_epoch(),
        client,
        requested_model,
        provider: last_provider,
        model: last_model,
        prompt_tokens: 0,
        completion_tokens: 0,
        cached_tokens: 0,
        reasoning_tokens: 0,
        duration_ms: duration_total,
        ttft_ms: 0,
        status_code: status as i64,
        success: false,
        error_msg: message.clone(),
        attempts,
        modality: "chat".to_string(),
        media_count: 0,
        task_id: String::new(),
    });
    inference_error_for(inbound, status, &message, typ, code)
}

async fn handle_inference(
    state: ApiState,
    headers: HeaderMap,
    inbound: Protocol,
    body: Bytes,
) -> Response {
    handle_inference_with_opts(state, headers, inbound, body, false).await
}

async fn playground_chat(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_inference_with_opts(state, headers, Protocol::Chat, body, true).await
}

async fn playground_responses(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_inference_with_opts(state, headers, Protocol::Responses, body, true).await
}

async fn chat_completions(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_inference_with_opts(state, headers, Protocol::Chat, body, false).await
}

async fn responses_inference(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_inference_with_opts(state, headers, Protocol::Responses, body, false).await
}

async fn messages_inference(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_inference_with_opts(state, headers, Protocol::Messages, body, false).await
}

async fn messages_count_tokens(
    State(_state): State<ApiState>,
    body: Bytes,
) -> Response {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return inference_error(
            400,
            "invalid JSON request body",
            "invalid_request_error",
            "invalid_request",
        );
    };
    if !v.is_object() {
        return inference_error(
            400,
            "request body must be a JSON object",
            "invalid_request_error",
            "invalid_request",
        );
    }
    let n = adapter::usage_prompt_tokens(&v);
    (StatusCode::OK, Json(serde_json::json!({"input_tokens": n}))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ModelHealth, ModelPrice, ProviderRow, ProviderSettingsPayload, RouteTargetData};
    use std::collections::HashMap;

    fn row(name: &str, model: &str, ctx: i64, inp: f64, outp: f64, latency: i64) -> ProviderRow {
        let mut s = ProviderSettingsPayload {
            base_url: "http://127.0.0.1:18500/v1".into(),
            api_key: "sk-test-fake".into(),
            models: vec![model.to_string()],
            ..Default::default()
        };
        s.model_status.insert(model.to_string(), ModelHealth { available: true, latency_ms: latency, updated_at: 1700000000, ..Default::default() });
        s.model_context.insert(model.to_string(), ctx);
        s.model_pricing.insert(model.to_string(), ModelPrice { input_per_1m: Some(inp), output_per_1m: Some(outp), currency: "USD".into() });
        ProviderRow { name: name.into(), provider_type: "openai_compatible".into(), enabled: true, settings: s }
    }

    fn tgt(provider: &str, model: &str) -> RouteTargetData {
        RouteTargetData { provider: provider.into(), model: model.into(), free_mode: String::new(), route: String::new(), enabled: true, exceptions: Vec::new() }
    }
    fn tgt_route(r: &str) -> RouteTargetData {
        RouteTargetData { provider: String::new(), model: String::new(), free_mode: String::new(), route: r.into(), enabled: true, exceptions: Vec::new() }
    }

    #[test]
    fn aggregation_max_context_cheapest_and_route_min() {
        let snap = CatalogSnapshot::build_with_active(
            vec![
                row("pa", "shared-model", 100000, 10.0, 20.0, 30),
                row("pb", "shared-model", 50000, 1.0, 2.0, 5),
            ],
            Some(vec!["pa".into(), "pb".into()]),
            vec![
                RouteData { id: "r-shared".into(), description: String::new(), strategy: "priority".into(), enabled: true, min_context: 0, targets: vec![tgt("pa", "shared-model"), tgt("pb", "shared-model")] },
                RouteData { id: "r-nest".into(), description: String::new(), strategy: "priority".into(), enabled: true, min_context: 0, targets: vec![tgt_route("r-shared")] },
            ],
        );
        let entries = collect_catalog_entries(&snap, false, 1700000000, "2023-11-14T22:13:20Z");
        let ids: Vec<&str> = entries.iter().map(|e| e.json.id.as_str()).collect();
        assert_eq!(ids, vec!["auto", "r-shared", "r-nest", "shared-model"]);

        let by_id = |id: &str| entries.iter().find(|e| e.json.id == id).unwrap();
        let shared = by_id("shared-model");
        assert_eq!(shared.json.context_length, Some(100000), "max context across providers");
        assert_eq!(shared.json.input_price_per_1m, Some(1.0), "cheapest price");
        assert_eq!(shared.json.output_price_per_1m, Some(2.0));
        assert_eq!(shared.json.pricing.as_ref().unwrap().prompt, Some(0.000001));
        assert_eq!(shared.json.providers, vec!["pa", "pb"]);
        assert_eq!(shared.json.latency_ms, Some(5), "min available latency");
        assert_eq!(shared.json.description, "Providers: pa, pb");

        let r = by_id("r-shared");
        assert_eq!(r.json.context_length, Some(50000), "route min context");
        assert_eq!(r.json.input_price_per_1m, Some(1.0), "route cheapest price");
        assert_eq!(r.json.is_route, Some(true));
        assert_eq!(r.json.providers, vec!["pa", "pb"]);

        let nest = by_id("r-nest");
        assert_eq!(nest.json.context_length, Some(50000), "nested route min context via leaves");
        assert_eq!(nest.json.providers, vec!["pa", "pb"]);
        assert_eq!(nest.json.input_price_per_1m, None, "Go quirk: nested leaves contribute context only, not price");
        assert_eq!(nest.json.description, "Route (priority): route:r-shared");

        let auto = by_id("auto");
        assert_eq!(auto.json.is_auto, Some(true));
        assert_eq!(auto.json.available, true);
        assert!(auto.json.providers.contains(&"pa".to_string()));

        // Gemini shaping mirrors Go builder (context -> inputTokenLimit only).
        let g = gemini_entry(shared);
        assert_eq!(g.name, "models/shared-model");
        assert_eq!(g.input_token_limit, Some(100000));
        let _ = HashMap::<String, String>::new();
        let _ = (
            crate::catalog::effective_auth_type_str("", "", ""),
            crate::catalog::has_required_credentials("openai_compatible", "x", "", "", ""),
        );
    }

    #[test]
    fn evaluate_routes_free_mode_matches_go() {
        let make_row = |name: &str, model: &str, prov_free: Option<bool>, model_free: Option<bool>, avail: bool, disabled: bool, inp: Option<f64>, outp: Option<f64>| {
            let mut s = ProviderSettingsPayload {
                base_url: "http://127.0.0.1:18500/v1".into(),
                api_key: "sk-test-fake".into(),
                models: vec![model.to_string()],
                free: prov_free,
                ..Default::default()
            };
            s.model_status.insert(
                model.to_string(),
                ModelHealth { available: avail, disabled, latency_ms: 10, updated_at: 1700000000, ..Default::default() },
            );
            if let Some(mf) = model_free {
                s.model_free.insert(model.to_string(), mf);
            }
            if inp.is_some() || outp.is_some() {
                s.model_pricing.insert(
                    model.to_string(),
                    ModelPrice { input_per_1m: inp, output_per_1m: outp, currency: "USD".into() },
                );
            }
            ProviderRow { name: name.into(), provider_type: "openai_compatible".into(), enabled: true, settings: s }
        };

        let snap = CatalogSnapshot::build_with_active(
            vec![
                make_row("free-on", "m-shared", Some(true), None, true, false, Some(1.0), Some(2.0)),
                make_row("free-unset", "m-shared", None, None, true, false, Some(1.0), Some(2.0)),
                make_row("free-off", "m-shared", Some(false), None, true, false, Some(0.0), Some(0.0)),
                make_row("free-unset-only", "m-only-unset", None, Some(true), true, false, None, None),
                make_row("paid-only", "m-paid-only", None, None, true, false, Some(1.0), Some(2.0)),
                make_row("free-suffix", "deepseek-v4.1-flash:free", None, None, true, false, None, None),
                make_row("free-disabled", "m-disabled", Some(true), None, false, true, None, None),
                make_row("case-free", "MyVendor/CaseModel", None, Some(true), true, false, None, None),
            ],
            Some(vec![
                "free-on".into(),
                "free-unset".into(),
                "free-off".into(),
                "free-unset-only".into(),
                "paid-only".into(),
                "free-suffix".into(),
                "free-disabled".into(),
                "case-free".into(),
            ]),
            vec![RouteData {
                id: "r-free".into(),
                description: String::new(),
                strategy: "priority".into(),
                enabled: true,
                min_context: 0,
                targets: vec![
                    RouteTargetData { provider: String::new(), model: "m-shared".into(), free_mode: "provider".into(), route: String::new(), enabled: true, exceptions: Vec::new() },
                    RouteTargetData { provider: String::new(), model: "m-only-unset".into(), free_mode: "provider".into(), route: String::new(), enabled: true, exceptions: Vec::new() },
                    RouteTargetData { provider: String::new(), model: "m-paid-only".into(), free_mode: "provider".into(), route: String::new(), enabled: true, exceptions: Vec::new() },
                    RouteTargetData { provider: String::new(), model: "deepseek-v4.1-flash:free".into(), free_mode: "provider".into(), route: String::new(), enabled: true, exceptions: Vec::new() },
                    RouteTargetData { provider: String::new(), model: "m-disabled".into(), free_mode: "provider".into(), route: String::new(), enabled: true, exceptions: Vec::new() },
                    RouteTargetData { provider: String::new(), model: "myvendor/casemodel".into(), free_mode: "model".into(), route: String::new(), enabled: true, exceptions: Vec::new() },
                    RouteTargetData { provider: String::new(), model: "m-shared".into(), free_mode: "model".into(), route: String::new(), enabled: true, exceptions: Vec::new() },
                ],
            }],
        );

        let routes = evaluate_routes_status(&snap);
        let r = routes.iter().find(|x| x.id == "r-free").expect("r-free route");

        // 0: free_mode=provider matches provider.free==true (free-on) AND really-free models ($0/$0 on free-off).
        assert!(r.targets[0].available);
        assert_eq!(r.targets[0].matched_providers, vec!["free-on", "free-off"]);

        // 1: model_free=true satisfies free_mode=provider even when provider.free is None.
        assert!(r.targets[1].available);
        assert_eq!(r.targets[1].matched_providers, vec!["free-unset-only"]);

        // 2: neither provider nor model free -> no_matching_provider.
        assert!(!r.targets[2].available);
        assert_eq!(r.targets[2].reason, "no_matching_provider");

        // 3: ":free" model on provider with free=None satisfies free_mode=provider.
        assert!(r.targets[3].available);
        assert_eq!(r.targets[3].matched_providers, vec!["free-suffix"]);

        // 4: free provider with model disabled reports model_disabled.
        assert!(!r.targets[4].available);
        assert_eq!(r.targets[4].reason, "model_disabled");

        // 5: free_mode=model matches model_free override case-insensitively.
        assert!(r.targets[5].available);
        assert_eq!(r.targets[5].matched_providers, vec!["case-free"]);

        // 6: free_mode=model matches $0/$0 pricing on free-off only.
        assert!(r.targets[6].available);
        assert_eq!(r.targets[6].matched_providers, vec!["free-off"]);
    }

    #[test]
    fn evaluate_routes_wildcard_targets() {
        let mut s_orc = ProviderSettingsPayload {
            base_url: "http://127.0.0.1:18500/v1".into(),
            api_key: "sk-test-fake".into(),
            models: vec![
                "deepseek/deepseek-v4.1-flash-1214-free".into(),
                "deepseek/deepseek-v4.1-flash-free".into(),
                "openai/gpt-5".into(),
            ],
            ..Default::default()
        };
        s_orc.model_status.insert("deepseek/deepseek-v4.1-flash-1214-free".into(), ModelHealth { available: true, ..Default::default() });
        s_orc.model_status.insert("deepseek/deepseek-v4.1-flash-free".into(), ModelHealth { available: true, ..Default::default() });
        let mut s_paid = ProviderSettingsPayload {
            base_url: "http://127.0.0.1:18500/v1".into(),
            api_key: "sk-test-fake".into(),
            models: vec!["deepseek/deepseek-v4.1-flash-1214".into()],
            ..Default::default()
        };
        s_paid.model_status.insert("deepseek/deepseek-v4.1-flash-1214".into(), ModelHealth { available: true, ..Default::default() });
        let mut s_pin = ProviderSettingsPayload {
            base_url: "http://127.0.0.1:18500/v1".into(),
            api_key: "sk-test-fake".into(),
            models: vec!["deepseek/a".into()],
            ..Default::default()
        };
        s_pin.model_status.insert("deepseek/a".into(), ModelHealth { available: false, disabled: true, ..Default::default() });

        let snap = CatalogSnapshot::build_with_active(
            vec![
                ProviderRow { name: "orcarouter".into(), provider_type: "openai_compatible".into(), enabled: true, settings: s_orc },
                ProviderRow { name: "paidprov".into(), provider_type: "openai_compatible".into(), enabled: true, settings: s_paid },
                ProviderRow { name: "pinprov".into(), provider_type: "openai_compatible".into(), enabled: true, settings: s_pin },
            ],
            Some(vec!["orcarouter".into(), "paidprov".into(), "pinprov".into()]),
            vec![RouteData {
                id: "r-wild".into(),
                description: String::new(),
                strategy: "priority".into(),
                enabled: true,
                min_context: 0,
                targets: vec![
                    RouteTargetData { provider: String::new(), model: "*deepseek-v4.1-flash*".into(), free_mode: "provider".into(), route: String::new(), enabled: true, exceptions: Vec::new() },
                    RouteTargetData { provider: "pinprov".into(), model: "deepseek/*".into(), free_mode: String::new(), route: String::new(), enabled: true, exceptions: Vec::new() },
                    RouteTargetData { provider: "pinprov".into(), model: "missing/*".into(), free_mode: String::new(), route: String::new(), enabled: true, exceptions: Vec::new() },
                    RouteTargetData {
                        provider: String::new(),
                        model: "*deepseek-v4.1-flash*".into(),
                        free_mode: "provider".into(),
                        route: String::new(),
                        enabled: true,
                        exceptions: vec![crate::catalog::RouteExceptionData { provider: "orcarouter".into(), model: String::new() }],
                    },
                ],
            }],
        );
        let routes = evaluate_routes_status(&snap);
        let r = routes.iter().find(|x| x.id == "r-wild").unwrap();
        // Wildcard deduplicates matched_providers and checks free_mode against each real model ID.
        assert!(r.targets[0].available);
        assert_eq!(r.targets[0].matched_providers, vec!["orcarouter"]);
        // Pinned wildcard where every matched model is disabled reports model_disabled.
        assert!(!r.targets[1].available);
        assert_eq!(r.targets[1].reason, "model_disabled");
        // Pinned wildcard with zero matches reports no_matching_provider.
        assert!(!r.targets[2].available);
        assert_eq!(r.targets[2].reason, "no_matching_provider");
        // Exception excluding orcarouter leaves no candidates -> excluded.
        assert!(!r.targets[3].available);
        assert_eq!(r.targets[3].reason, "excluded");
    }

    #[test]
    fn route_min_context_filters_models_and_updates_context() {
        let snap = CatalogSnapshot::build_with_active(
            vec![
                row("small", "m-small", 32000, 1.0, 2.0, 10),
                row("big", "m-big", 200000, 1.0, 2.0, 10),
                row("unknown", "m-unknown", 0, 1.0, 2.0, 10),
            ],
            Some(vec!["small".into(), "big".into(), "unknown".into()]),
            vec![RouteData {
                id: "r-min-ctx".into(),
                description: String::new(),
                strategy: "priority".into(),
                enabled: true,
                min_context: 128000,
                targets: vec![
                    RouteTargetData { provider: String::new(), model: "m-*".into(), free_mode: String::new(), route: String::new(), enabled: true, exceptions: Vec::new() },
                    RouteTargetData { provider: "small".into(), model: "m-small".into(), free_mode: String::new(), route: String::new(), enabled: true, exceptions: Vec::new() },
                ],
            }],
        );
        let routes = evaluate_routes_status(&snap);
        let r = routes.iter().find(|x| x.id == "r-min-ctx").unwrap();
        assert_eq!(r.min_context, 128000);
        // Wildcard keeps only `big` (200k >= 128k), ignoring `small` (32k) and `unknown` (0).
        assert!(r.targets[0].available);
        assert_eq!(r.targets[0].matched_providers, vec!["big"]);
        // Pinned `small` fails min_context.
        assert!(!r.targets[1].available);
        assert_eq!(r.targets[1].reason, "below_min_context");
        // Route metadata context auto-updates to surviving matched model context (200k >= 128k).
        assert_eq!(r.meta_context, 200000);

        let entries = collect_catalog_entries(&snap, false, 1700000000, "2023-11-14T22:13:20Z");
        let e = entries.iter().find(|e| e.json.id == "r-min-ctx").unwrap();
        assert_eq!(e.json.context_length, Some(200000));
        assert_eq!(e.json.context_window, Some(200000));
        assert_eq!(e.json.max_input_tokens, Some(200000));
    }
}
