//! Two-tier config persistence (Go `internal/config` mirrors):
//! - SQLite SSOT for providers + secrets (`save_secrets_and_providers`,
//!   Go `SaveSecretsAndProvidersToDB` store.go:154) via the storage pool.
//! - `config.toml` for device prefs only (`save_config_toml`, Go
//!   `SaveConfig` config.go:1068 — api_key/providers/active_providers are
//!   stripped before writing, atomic 0600 rename).
//! - `load_device_config` (Go `LoadConfig` defaults + toml merge +
//!   DB-secret overlay for the master key / active providers).
//! - Masked-secret rendering helpers and custom header/body validation
//!   (Go server.go maskSecretKey/isMaskedSecret, config/custom_request.go).

use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(unix)]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::catalog::{
    effective_auth_type_str, has_required_credentials, CatalogSnapshot, ModelHealth, ModelPrice,
    QuotaSpec, RouteData, RouteTargetData,
};
use crate::storage::{StoragePool, StorageResult};

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Go `maskSecretKey` (server.go:2289): byte-based first4/last4 with the
/// same bullet mask.
pub fn mask_secret_key(k: &str) -> String {
    let b = k.as_bytes();
    if b.len() > 8 {
        let first = String::from_utf8_lossy(&b[..4]);
        let last = String::from_utf8_lossy(&b[b.len() - 4..]);
        format!("{first}••••{last}")
    } else if !b.is_empty() {
        "••••••••".to_string()
    } else {
        String::new()
    }
}

/// Go `isMaskedSecret` (server.go:2300).
pub fn is_masked_secret(s: &str) -> bool {
    if s.contains('•') {
        return true;
    }
    let trimmed = s.trim();
    !trimmed.is_empty() && trimmed.chars().all(|c| c == '*')
}

fn is_none_or_empty<T>(v: &Option<BTreeMap<String, T>>) -> bool {
    v.as_ref().map(|m| m.is_empty()).unwrap_or(true)
}

/// Full provider record mirroring Go `ProviderConfig` JSON shape. Used for
/// GET /api/config rendering, POST /api/config merge, DB settings
/// persistence, and backup payload conversion.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderFull {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(rename = "type", default)]
    pub provider_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub auth_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub location: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub credentials_json: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "is_none_or_empty")]
    pub model_status: Option<BTreeMap<String, ModelHealth>>,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub models_fetched_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_spec: Option<QuotaSpec>,
    #[serde(default, skip_serializing_if = "is_none_or_empty")]
    pub model_quotas: Option<BTreeMap<String, QuotaSpec>>,
    #[serde(default, skip_serializing_if = "is_default_quota_mode")]
    pub quota_mode: String,
    #[serde(default, skip_serializing_if = "is_none_or_empty")]
    pub model_pricing: Option<BTreeMap<String, ModelPrice>>,
    #[serde(default, skip_serializing_if = "is_none_or_empty")]
    pub model_context: Option<BTreeMap<String, i64>>,
    #[serde(default, skip_serializing_if = "is_none_or_empty")]
    pub model_free: Option<BTreeMap<String, bool>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free: Option<bool>,
    #[serde(default, skip_serializing_if = "is_none_or_empty")]
    pub custom_headers: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "is_none_or_empty")]
    pub custom_body: Option<BTreeMap<String, Box<RawValue>>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key_expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payg_amount: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly_amount: Option<f64>,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_default_quota_mode(v: &String) -> bool {
    v.is_empty() || v.eq_ignore_ascii_case("provider")
}

impl ProviderFull {
    /// Go `EffectiveSource`: "imported" only when explicitly set.
    pub fn effective_source(&self) -> &'static str {
        if self.source.trim().eq_ignore_ascii_case("imported") {
            "imported"
        } else {
            "manual"
        }
    }
    pub fn effective_auth_type(&self) -> &'static str {
        effective_auth_type_str(&self.auth_type, &self.api_key, &self.credentials_json)
    }
    pub fn has_required_credentials(&self) -> bool {
        has_required_credentials(
            &self.provider_type,
            &self.name,
            &self.auth_type,
            &self.api_key,
            &self.credentials_json,
        )
    }
}

/// Reconstruct full providers from a CatalogSnapshot (arena → owned maps).
pub fn snapshot_to_full_providers(snap: &CatalogSnapshot) -> Vec<ProviderFull> {
    let mut out = Vec::new();
    for p in snap.providers() {
        let range = &snap.models()[p.model_range.clone()];
        let mut model_status: BTreeMap<String, ModelHealth> = BTreeMap::new();
        let mut model_quotas: BTreeMap<String, QuotaSpec> = BTreeMap::new();
        let mut model_pricing: BTreeMap<String, ModelPrice> = BTreeMap::new();
        let mut model_context: BTreeMap<String, i64> = BTreeMap::new();
        let mut model_free: BTreeMap<String, bool> = BTreeMap::new();
        let mut models: Vec<String> = Vec::new();
        for m in range.iter() {
            let id = snap.model_id(m).to_string();
            models.push(id.clone());
            if m.has_health {
                model_status.insert(
                    id.clone(),
                    ModelHealth {
                        available: m.available,
                        disabled: m.disabled,
                        latency_ms: m.latency_ms,
                        error: snap.arena_str(m.error).to_string(),
                        updated_at: m.updated_at,
                        supports_vision: m.supports_vision,
                    },
                );
            }
            if let Some(q) = &m.quota {
                model_quotas.insert(id.clone(), q.clone());
            }
            if m.has_price {
                model_pricing.insert(
                    id.clone(),
                    ModelPrice {
                        input_per_1m: m.input_per_1m,
                        output_per_1m: m.output_per_1m,
                        currency: snap.arena_str(m.currency).to_string(),
                    },
                );
            }
            if let Some(ctx) = m.context {
                model_context.insert(id.clone(), ctx);
            }
            if let Some(f) = m.model_free {
                model_free.insert(id.clone(), f);
            }
        }
        let opt_map = |m: BTreeMap<String, String>| if m.is_empty() { None } else { Some(m) };
        let mut custom_headers: BTreeMap<String, String> = BTreeMap::new();
        for (k, v) in &p.custom_headers {
            custom_headers.insert(snap.arena_str(*k).to_string(), snap.arena_str(*v).to_string());
        }
        let mut custom_body: BTreeMap<String, Box<RawValue>> = BTreeMap::new();
        for (k, v) in &p.custom_body {
            let raw = snap.arena_str(*v);
            if let Ok(rv) = RawValue::from_string(raw.to_string()) {
                custom_body.insert(snap.arena_str(*k).to_string(), rv);
            }
        }
        let none_if_empty = |is_empty: bool| !is_empty;
        out.push(ProviderFull {
            name: snap.provider_name(p).to_string(),
            label: snap.arena_str(p.label).to_string(),
            provider_type: snap.arena_str(p.provider_type).to_string(),
            source: snap.arena_str(p.source).to_string(),
            auth_type: snap.arena_str(p.auth_type).to_string(),
            base_url: snap.arena_str(p.base_url).to_string(),
            project_id: snap.arena_str(p.project_id).to_string(),
            location: snap.arena_str(p.location).to_string(),
            api_key: snap.arena_str(p.api_key).to_string(),
            credentials_json: snap.arena_str(p.credentials_json).to_string(),
            models,
            model_status: if none_if_empty(model_status.is_empty()) { Some(model_status) } else { None },
            models_fetched_at: p.models_fetched_at,
            quota_spec: p.quota_spec.clone(),
            model_quotas: if none_if_empty(model_quotas.is_empty()) { Some(model_quotas) } else { None },
            quota_mode: snap.arena_str(p.quota_mode).to_string(),
            model_pricing: if none_if_empty(model_pricing.is_empty()) { Some(model_pricing) } else { None },
            model_context: if none_if_empty(model_context.is_empty()) { Some(model_context) } else { None },
            model_free: if none_if_empty(model_free.is_empty()) { Some(model_free) } else { None },
            free: p.free,
            custom_headers: opt_map(custom_headers),
            custom_body: if none_if_empty(custom_body.is_empty()) { Some(custom_body) } else { None },
            api_key_expires_at: snap.arena_str(p.api_key_expires_at).to_string(),
            payg_amount: p.payg_amount,
            monthly_amount: p.monthly_amount,
        });
    }
    out
}

/// Go `ValidateCustomHeaders` (custom_request.go:76) mirror.
pub fn validate_custom_headers(headers: &BTreeMap<String, String>) -> Result<(), String> {
    for (name, value) in headers {
        validate_custom_header(name, value)?;
    }
    Ok(())
}

pub fn validate_custom_header(name: &str, value: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("custom header name is empty".to_string());
    }
    if !valid_header_name(trimmed) {
        return Err(format!("invalid custom header name {trimmed:?}"));
    }
    if matches!(
        trimmed.to_lowercase().as_str(),
        "host" | "content-length" | "transfer-encoding" | "connection"
    ) {
        return Err(format!("custom header {trimmed:?} is not allowed"));
    }
    if !valid_header_value(value) {
        return Err(format!("invalid value for custom header {trimmed:?}"));
    }
    Ok(())
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|c| {
            c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c)
        })
}

fn valid_header_value(value: &str) -> bool {
    value.bytes().all(|c| c == b'\t' || (c >= 0x20 && c != 0x7f))
}

/// Go `ValidateCustomBody`: empty keys rejected; raw values are valid by
/// construction once parsed as RawValue.
pub fn validate_custom_body(body: &BTreeMap<String, Box<RawValue>>) -> Result<(), String> {
    for key in body.keys() {
        if key.trim().is_empty() {
            return Err("custom body field name is empty".to_string());
        }
    }
    Ok(())
}

/// Device preferences (everything in config.toml except providers/secrets,
/// which live in SQLite).
#[derive(Debug, Clone)]
pub struct DeviceConfig {
    pub host: String,
    pub port: String,
    pub proxy_url: String,
    pub db_path: String,
    pub api_key: String,
    pub default_model: String,
    pub fallback_model: String,
    pub active_providers: Option<Vec<String>>,
    pub affinity_policy: String,
    pub allow_lan: bool,
    pub auto_fallback: Option<bool>,
    pub log_retention_days: Option<i64>,
    pub verbose_logging: bool,
    pub launch_at_login: Option<bool>,
    pub minimize_to_tray: Option<bool>,
    pub setup_completed: bool,
    pub routes: Vec<RouteData>,
}

impl DeviceConfig {
    pub fn effective_log_retention_days(&self) -> i64 {
        match self.log_retention_days {
            None => 365,
            Some(v) if v <= 0 => 0,
            Some(v) => v,
        }
    }
    pub fn is_auto_fallback_enabled(&self) -> bool {
        self.auto_fallback.unwrap_or(true)
    }
    pub fn is_launch_at_login_enabled(&self) -> bool {
        self.launch_at_login.unwrap_or(true)
    }
    pub fn is_minimize_to_tray_enabled(&self) -> bool {
        self.minimize_to_tray.unwrap_or(true)
    }
    /// Go `cfgAllowLAN` derivation (config GET): allow_lan or host 0.0.0.0.
    pub fn cfg_allow_lan(&self) -> bool {
        self.allow_lan || self.host == "0.0.0.0"
    }
}

#[derive(Debug, Default, Deserialize)]
struct RouteTargetTomlIn {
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

#[derive(Debug, Default, Deserialize)]
struct RouteTomlIn {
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
    targets: Vec<RouteTargetTomlIn>,
}

impl From<RouteTomlIn> for RouteData {
    fn from(r: RouteTomlIn) -> Self {
        RouteData {
            id: r.id.trim().to_string(),
            description: r.description.trim().to_string(),
            strategy: r.strategy.trim().to_lowercase(),
            enabled: r.enabled.unwrap_or(true),
            min_context: r.min_context.max(0),
            targets: r
                .targets
                .into_iter()
                .map(|t| RouteTargetData {
                    provider: t.provider.trim().to_string(),
                    model: t.model.trim().to_string(),
                    free_mode: t.free_mode.trim().to_lowercase(),
                    route: t.route.trim().to_string(),
                    enabled: t.enabled.unwrap_or(true),
                    exceptions: t
                        .exceptions
                        .into_iter()
                        .map(|e| crate::catalog::RouteExceptionData {
                            provider: e.provider.trim().to_string(),
                            model: e.model.trim().to_string(),
                        })
                        .filter(|e| !e.provider.is_empty() || !e.model.is_empty())
                        .collect(),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct DeviceTomlIn {
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    port: Option<String>,
    #[serde(default)]
    proxy_url: Option<String>,
    #[serde(default)]
    db_path: Option<String>,
    #[serde(default)]
    default_model: Option<String>,
    #[serde(default)]
    fallback_model: Option<String>,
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
    routes: Option<Vec<RouteTomlIn>>,
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

/// Load device config: Go LoadConfig defaults (env-aware), then config.toml
/// merge, then DB-secret overlay (master key, active providers from the
/// snapshot, which already resolved the DB secret/fallback chain).
pub fn load_device_config(
    pool: &StoragePool,
    data_dir: &Path,
    snap: &CatalogSnapshot,
) -> StorageResult<DeviceConfig> {
    let mut cfg = DeviceConfig {
        host: env_nonempty("HOST").unwrap_or_else(|| "127.0.0.1".into()),
        port: env_nonempty("PORT").unwrap_or_else(|| "8399".into()),
        proxy_url: env_nonempty("HTTP_PROXY_URL").unwrap_or_default(),
        db_path: env_nonempty("DB_PATH").unwrap_or_else(|| pool.db_path().display().to_string()),
        api_key: env_nonempty("GATEWAY_API_KEY").unwrap_or_default(),
        default_model: env_nonempty("DEFAULT_MODEL").unwrap_or_else(|| "auto".into()),
        fallback_model: String::new(),
        active_providers: snap.active_providers_opt(),
        affinity_policy: "sticky".into(),
        allow_lan: std::env::var("ALLOW_LAN").map(|v| v == "true").unwrap_or(false),
        auto_fallback: Some(true),
        log_retention_days: None,
        verbose_logging: false,
        launch_at_login: Some(true),
        minimize_to_tray: Some(true),
        setup_completed: false,
        routes: crate::routes::normalize_routes(snap.routes()),
    };

    let path = crate::paths::config_path(data_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(Box::new(e)),
    };
    if !text.trim().is_empty() {
        let t: DeviceTomlIn = toml::from_str(&text)
            .map_err(|e| format!("parse {}: {e}", path.display()))?;
        if env_nonempty("HOST").is_none() {
            if let Some(v) = t.host { cfg.host = v; }
        }
        if env_nonempty("PORT").is_none() {
            if let Some(v) = t.port { cfg.port = v; }
        }
        if env_nonempty("HTTP_PROXY_URL").is_none() {
            if let Some(v) = t.proxy_url { cfg.proxy_url = v; }
        }
        if let Some(v) = &t.default_model {
            if !v.is_empty() && env_nonempty("DEFAULT_MODEL").is_none() {
                cfg.default_model = v.clone();
            }
        }
        if let Some(v) = t.fallback_model { cfg.fallback_model = v; }
        if let Some(v) = t.log_retention_days { cfg.log_retention_days = Some(v); }
        if let Some(v) = &t.db_path {
            if !v.is_empty() && env_nonempty("DB_PATH").is_none() {
                cfg.db_path = if v == "data/gateway.db" && data_dir != Path::new(".") {
                    pool.db_path().display().to_string()
                } else {
                    v.clone()
                };
            }
        }
        if let Some(v) = &t.affinity_policy {
            if !v.is_empty() { cfg.affinity_policy = v.clone(); }
        }
        if env_nonempty("ALLOW_LAN").is_none() {
            if let Some(v) = t.allow_lan { cfg.allow_lan = v; }
        }
        if let Some(v) = t.auto_fallback { cfg.auto_fallback = Some(v); }
        if let Some(v) = t.verbose_logging { cfg.verbose_logging = v; }
        if let Some(v) = t.launch_at_login { cfg.launch_at_login = Some(v); }
        if let Some(v) = t.minimize_to_tray { cfg.minimize_to_tray = Some(v); }
        if let Some(v) = t.setup_completed { cfg.setup_completed = v; }
        if let Some(routes) = t.routes {
            cfg.routes = crate::routes::normalize_routes(
                &routes.into_iter().map(RouteData::from).collect::<Vec<_>>(),
            );
        }
    }

    // DB secret overlay for the master key (env wins, like Go).
    if std::env::var("GATEWAY_API_KEY").map(|v| v.is_empty()).unwrap_or(true) {
        if let Ok(Some(key)) = pool.with_reader(|conn| {
            conn.query_row(
                "SELECT value FROM gateway_secrets WHERE key = 'gateway_api_key'",
                [],
                |row| row.get::<_, String>(0),
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })
        }) {
            cfg.api_key = key;
        }
    }
    Ok(cfg)
}

#[derive(Serialize)]
struct RouteTargetTomlOut {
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
struct RouteTomlOut {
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
    targets: Vec<RouteTargetTomlOut>,
}

#[derive(Serialize)]
struct DeviceTomlOut {
    host: String,
    port: String,
    proxy_url: String,
    db_path: String,
    default_model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    fallback_model: String,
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    routes: Vec<RouteTomlOut>,
}

fn write_file_atomic_0600(path: &Path, data: &[u8]) -> Result<(), String> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let tmp_name = format!(
        ".{}.tmp-{}-{}",
        path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    );
    let tmp = dir.join(tmp_name);
    let result = (|| -> Result<(), String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
                .map_err(|e| e.to_string())?;
            f.write_all(data).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
        }
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
        let _ = crate::paths::chmod_0600(path);
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Go `SaveConfig`: device prefs only, never secrets/providers/active list.
pub fn save_config_toml(data_dir: &Path, cfg: &DeviceConfig) -> Result<(), String> {
    if cfg.port.is_empty() && cfg.host.is_empty() {
        return Err("refusing to save empty or corrupted config".to_string());
    }
    let out = DeviceTomlOut {
        host: cfg.host.clone(),
        port: cfg.port.clone(),
        proxy_url: cfg.proxy_url.clone(),
        db_path: cfg.db_path.clone(),
        default_model: cfg.default_model.clone(),
        fallback_model: cfg.fallback_model.clone(),
        affinity_policy: cfg.affinity_policy.clone(),
        allow_lan: cfg.allow_lan,
        auto_fallback: cfg.auto_fallback,
        log_retention_days: cfg.log_retention_days,
        verbose_logging: cfg.verbose_logging,
        launch_at_login: cfg.launch_at_login,
        minimize_to_tray: cfg.minimize_to_tray,
        setup_completed: cfg.setup_completed,
        routes: cfg
            .routes
            .iter()
            .map(|r| RouteTomlOut {
                id: r.id.clone(),
                description: r.description.clone(),
                strategy: r.strategy.clone(),
                enabled: Some(r.enabled),
                min_context: r.min_context.max(0),
                targets: r
                    .targets
                    .iter()
                    .map(|t| RouteTargetTomlOut {
                        provider: t.provider.clone(),
                        model: t.model.clone(),
                        free_mode: t.free_mode.clone(),
                        route: t.route.clone(),
                        enabled: Some(t.enabled),
                        exceptions: t.exceptions.clone(),
                    })
                    .collect(),
            })
            .collect(),
    };
    let text = toml::to_string(&out).map_err(|e| e.to_string())?;
    write_file_atomic_0600(&crate::paths::config_path(data_dir), text.as_bytes())
}

/// Go `SanitizeActiveProviders` (config.go:566).
pub fn sanitize_active_providers(cfg: &mut DeviceConfig, providers: &[ProviderFull]) -> bool {
    let by_lower = |name: &str| -> Option<&ProviderFull> {
        providers.iter().rev().find(|p| p.name.trim().eq_ignore_ascii_case(name.trim()))
    };
    match &cfg.active_providers {
        None => {
            if providers.iter().all(|p| p.has_required_credentials()) {
                return false;
            }
            cfg.active_providers = Some(
                providers.iter().filter(|p| p.has_required_credentials()).map(|p| p.name.clone()).collect(),
            );
            true
        }
        Some(list) => {
            let mut seen: Vec<String> = Vec::new();
            let mut filtered: Vec<String> = Vec::new();
            let mut changed = false;
            for name in list {
                let key = name.trim().to_lowercase();
                match by_lower(name) {
                    Some(p) if p.has_required_credentials() && !seen.contains(&key) => {
                        seen.push(key);
                        if p.name != *name {
                            changed = true;
                        }
                        filtered.push(p.name.clone());
                    }
                    _ => changed = true,
                }
            }
            cfg.active_providers = Some(filtered);
            changed
        }
    }
}

fn btree_to_hash<T: Clone>(m: &Option<BTreeMap<String, T>>) -> HashMap<String, T> {
    m.as_ref().map(|mm| mm.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default()
}

/// Go `SaveSecretsAndProvidersToDB` (store.go:154) via the pool writer.
/// Rewrites the providers table + secrets transactionally; optionally
/// writes a config snapshot backup like Go (`createBackup`).
pub fn save_secrets_and_providers(
    pool: &StoragePool,
    cfg: &DeviceConfig,
    providers: &[ProviderFull],
    create_backup: bool,
) -> Result<(), String> {
    let now = now_secs();
    // Precompute rows outside the writer closure (closure errors are rusqlite).
    let active_json = serde_json::to_string(&cfg.active_providers).map_err(|e| e.to_string())?;
    let active_exact_pre: HashSet<String> = cfg.active_providers.clone().unwrap_or_default().into_iter().collect();
    let mut rows: Vec<(String, String, String, i64, i64, String)> = Vec::new();
    {
        let mut seen: HashSet<String> = HashSet::new();
        for (i, p) in providers.iter().enumerate() {
            let mut id = p.name.trim().to_lowercase();
            if id.is_empty() {
                id = format!("provider_{i}");
            }
            if !seen.insert(id.clone()) {
                continue;
            }
            let enabled = if active_exact_pre.contains(&p.name) { 1 } else { 0 };
            let payload = crate::catalog::ProviderSettingsPayload {
                label: p.label.clone(),
                source: p.effective_source().to_string(),
                auth_type: p.auth_type.clone(),
                base_url: p.base_url.clone(),
                project_id: p.project_id.clone(),
                location: p.location.clone(),
                api_key: p.api_key.clone(),
                credentials_json: p.credentials_json.clone(),
                models: p.models.clone(),
                model_status: btree_to_hash(&p.model_status),
                models_fetched_at: p.models_fetched_at,
                quota_spec: p.quota_spec.clone(),
                model_quotas: btree_to_hash(&p.model_quotas),
                quota_mode: p.quota_mode.clone(),
                model_pricing: btree_to_hash(&p.model_pricing),
                model_context: btree_to_hash(&p.model_context),
                model_free: btree_to_hash(&p.model_free),
                free: p.free,
                custom_headers: btree_to_hash(&p.custom_headers),
                custom_body: p
                    .custom_body
                    .as_ref()
                    .map(|m| {
                        m.iter()
                            .map(|(k, v)| {
                                (
                                    k.clone(),
                                    RawValue::from_string(v.get().to_string())
                                        .expect("custom body raw value is valid JSON"),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                api_key_expires_at: p.api_key_expires_at.clone(),
                payg_amount: p.payg_amount,
                monthly_amount: p.monthly_amount,
            };
            let settings_json = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
            rows.push((id, p.name.clone(), p.provider_type.clone(), enabled, i as i64, settings_json));
        }
    }
    pool.with_writer(|conn| {
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM providers", [])?;
        for (id, name, provider_type, enabled, sort_order, settings_json) in &rows {
            tx.execute(
                "INSERT INTO providers (id, name, provider_type, enabled, sort_order, settings_config, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![id, name, provider_type, enabled, sort_order, settings_json, now],
            )?;
        }
        for (k, v) in [
            ("providers_migrated", "1".to_string()),
            ("gateway_api_key", cfg.api_key.clone()),
            ("active_providers", active_json.clone()),
        ] {
            tx.execute(
                "INSERT INTO gateway_secrets (key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![k, v, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let _ = crate::paths::chmod_0600(pool.db_path());
    if create_backup {
        // Go ignores snapshot-backup errors here.
        let _ = create_config_snapshot_backup(pool.db_path(), cfg, providers);
    }
    Ok(())
}

/// Local `YYYYMMDD-HHMMSS` for backup filenames (Go time.Now() local).
fn local_backup_timestamp() -> String {
    let secs = now_secs();
    #[cfg(unix)]
    unsafe {
        let t = secs as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if !libc::localtime_r(&t, &mut tm).is_null() {
            return format!(
                "{:04}{:02}{:02}-{:02}{:02}{:02}",
                tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec
            );
        }
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;
        let mut st: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut st);
        if st.wYear >= 1970 {
            return format!(
                "{:04}{:02}{:02}-{:02}{:02}{:02}",
                st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
            );
        }
    }
    let digits: String = crate::backup::format_rfc3339_utc(secs)
        .chars()
        .filter(|c| c.is_ascii_digit())
        .take(14)
        .collect();
    if digits.len() >= 14 {
        format!("{}-{}", &digits[..8], &digits[8..14])
    } else {
        digits
    }
}

#[derive(Serialize)]
struct ConfigSnapshotBackup {
    saved_at: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    api_key: String,
    active_providers: Option<Vec<String>>,
    providers: Vec<ProviderFull>,
    #[serde(skip_serializing_if = "String::is_empty")]
    default_model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    affinity_policy: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    proxy_url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    host: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    port: String,
    allow_lan: bool,
}

/// Go `CreateConfigSnapshotBackup` (store.go:363): 0600 JSON snapshots in
/// `<data>/backups/`, keeping the newest 10.
pub(crate) fn create_config_snapshot_backup(db_path: &Path, cfg: &DeviceConfig, providers: &[ProviderFull]) -> Result<(), String> {
    if db_path.as_os_str().is_empty() || db_path == Path::new(":memory:") {
        return Ok(());
    }
    let dir = db_path.parent().map(|p| p.join("backups")).unwrap_or_else(|| PathBuf::from("backups"));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let _ = crate::paths::chmod(&dir, 0o700);
    let snap = ConfigSnapshotBackup {
        saved_at: now_secs(),
        api_key: cfg.api_key.clone(),
        active_providers: cfg.active_providers.clone(),
        providers: providers.to_vec(),
        default_model: cfg.default_model.clone(),
        affinity_policy: cfg.affinity_policy.clone(),
        proxy_url: cfg.proxy_url.clone(),
        host: cfg.host.clone(),
        port: cfg.port.clone(),
        allow_lan: cfg.allow_lan,
    };
    let data = serde_json::to_string_pretty(&snap).map_err(|e| e.to_string())?;
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, Ordering::SeqCst);
    let file = dir.join(format!(
        "providers-{}-{:04}.json",
        local_backup_timestamp(),
        seq % 10000
    ));
    write_file_atomic_0600(&file, data.as_bytes())?;
    // Prune to newest 10 (Go MaxDBBackups).
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let mut snaps: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let name = p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                name.starts_with("providers-") && name.ends_with(".json")
            })
            .collect();
        snaps.sort();
        if snaps.len() > 10 {
            for old in &snaps[..snaps.len() - 10] {
                let _ = std::fs::remove_file(old);
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// OS Launch-at-Login sync (mirrors internal/config/config.go + launch_windows.go)
// ---------------------------------------------------------------------------

#[cfg(any(target_os = "macos", test))]
pub const MAC_LAUNCH_AGENT_LABEL: &str = "net.openlapwing.lapwing";

#[cfg(any(target_os = "macos", test))]
pub fn build_darwin_launch_agent_plist(exe: &str) -> String {
    let esc = exe
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;");
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
             <key>Label</key>\n\
             <string>{MAC_LAUNCH_AGENT_LABEL}</string>\n\
             <key>ProgramArguments</key>\n\
             <array>\n\
                 <string>{esc}</string>\n\
             </array>\n\
             <key>RunAtLoad</key>\n\
             <true/>\n\
         </dict>\n\
         </plist>\n"
    )
}

#[cfg(any(target_os = "linux", test))]
pub fn build_linux_autostart_desktop_entry(exe: &str) -> String {
    let escaped = exe
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!(
        "[Desktop Entry]\nType=Application\nName=Lapwing\nExec=\"{escaped}\"\nX-GNOME-Autostart-enabled=true\n"
    )
}

#[cfg(any(target_os = "linux", test))]
pub fn sync_linux_launch_at_login(
    home: &Path,
    xdg_config_home: Option<&str>,
    exe: &str,
    enabled: bool,
) -> Result<(), String> {
    let autostart_dir = match xdg_config_home.map(str::trim).filter(|s| !s.is_empty()) {
        Some(xdg) => PathBuf::from(xdg).join("autostart"),
        None => home.join(".config").join("autostart"),
    };
    let desktop_path = autostart_dir.join("lapwing.desktop");
    if !enabled {
        match std::fs::remove_file(&desktop_path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.to_string()),
        }
    }
    let desired = build_linux_autostart_desktop_entry(exe);
    if std::fs::read_to_string(&desktop_path).ok().as_deref() == Some(desired.as_str()) {
        return Ok(());
    }
    std::fs::create_dir_all(&autostart_dir).map_err(|e| e.to_string())?;
    std::fs::write(&desktop_path, desired).map_err(|e| e.to_string())?;
    let _ = crate::paths::chmod(&desktop_path, 0o644);
    Ok(())
}

#[cfg(target_os = "macos")]
fn sync_darwin_launch_at_login(home: &Path, exe: &str, enabled: bool) -> Result<(), String> {
    let plist_dir = home.join("Library").join("LaunchAgents");
    let plist_path = plist_dir.join(format!("{MAC_LAUNCH_AGENT_LABEL}.plist"));
    if !enabled {
        match std::fs::remove_file(&plist_path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.to_string()),
        }
    }
    let desired = build_darwin_launch_agent_plist(exe);
    if std::fs::read_to_string(&plist_path).ok().as_deref() == Some(desired.as_str()) {
        return Ok(());
    }
    std::fs::create_dir_all(&plist_dir).map_err(|e| e.to_string())?;
    std::fs::write(&plist_path, desired).map_err(|e| e.to_string())?;
    let _ = crate::paths::chmod(&plist_path, 0o644);
    Ok(())
}

#[cfg(windows)]
fn sync_windows_launch_at_login(exe: &str, enabled: bool) -> Result<(), String> {
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    };
    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "Lapwing";
    let key_w: Vec<u16> = RUN_KEY.encode_utf16().chain(std::iter::once(0)).collect();
    let name_w: Vec<u16> = VALUE_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    let mut hkey: HKEY = std::ptr::null_mut();
    if !enabled {
        let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key_w.as_ptr(), 0, KEY_SET_VALUE, &mut hkey) };
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if rc != 0 {
            return Err(format!("RegOpenKeyExW failed: {rc}"));
        }
        let del = unsafe { RegDeleteValueW(hkey, name_w.as_ptr()) };
        unsafe { RegCloseKey(hkey) };
        if del != 0 && del != ERROR_FILE_NOT_FOUND {
            return Err(format!("RegDeleteValueW failed: {del}"));
        }
        return Ok(());
    }
    let desired = format!("\"{exe}\"");
    let val_w: Vec<u16> = desired.encode_utf16().chain(std::iter::once(0)).collect();
    let mut disp: u32 = 0;
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            key_w.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut hkey,
            &mut disp,
        )
    };
    if rc != 0 {
        return Err(format!("RegCreateKeyExW failed: {rc}"));
    }
    let set_rc = unsafe {
        RegSetValueExW(
            hkey,
            name_w.as_ptr(),
            0,
            REG_SZ,
            val_w.as_ptr() as *const u8,
            (val_w.len() * std::mem::size_of::<u16>()) as u32,
        )
    };
    unsafe { RegCloseKey(hkey) };
    if set_rc != 0 {
        return Err(format!("RegSetValueExW failed: {set_rc}"));
    }
    Ok(())
}

/// Update OS auto-start configuration (macOS LaunchAgents, Windows Run registry,
/// or Linux XDG autostart). Skips test binaries and when
/// `GATEWAY_DISABLE_LAUNCH_AT_LOGIN_SYNC=1`.
pub fn sync_launch_at_login(enabled: bool) -> Result<(), String> {
    if let Ok(v) = std::env::var("GATEWAY_DISABLE_LAUNCH_AT_LOGIN_SYNC") {
        let t = v.trim();
        if t == "1" || t.eq_ignore_ascii_case("true") {
            return Ok(());
        }
    }
    let exe_path = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe_str = exe_path.to_string_lossy().into_owned();
    if exe_str.contains(".test") || exe_str.contains("/deps/") || exe_str.contains("\\deps\\") {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
        if home.as_os_str().is_empty() {
            return Ok(());
        }
        return sync_darwin_launch_at_login(&home, &exe_str, enabled);
    }
    #[cfg(windows)]
    {
        return sync_windows_launch_at_login(&exe_str, enabled);
    }
    #[cfg(target_os = "linux")]
    {
        let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
        if home.as_os_str().is_empty() {
            return Ok(());
        }
        let target_exe = match std::env::var("APPIMAGE") {
            Ok(v) if !v.trim().is_empty() && Path::new(v.trim()).is_absolute() => v.trim().to_string(),
            _ => exe_str,
        };
        let xdg = std::env::var("XDG_CONFIG_HOME").ok();
        return sync_linux_launch_at_login(&home, xdg.as_deref(), &target_exe, enabled);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = enabled;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    fn tmpdir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lapwingd-device-test-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn mask_and_masked_secret_match_go() {
        assert_eq!(mask_secret_key(""), "");
        assert_eq!(mask_secret_key("short"), "••••••••");
        assert_eq!(mask_secret_key("12345678"), "••••••••");
        assert_eq!(mask_secret_key("123456789"), "1234••••6789");
        assert_eq!(mask_secret_key("sk-test-openai-001"), "sk-t••••-001");
        assert!(is_masked_secret("sk-t••••-001"));
        assert!(is_masked_secret("********"));
        assert!(!is_masked_secret(""));
        assert!(!is_masked_secret("sk-real-secret"));
        assert!(!is_masked_secret("abc*def"));
    }

    #[test]
    fn custom_header_validation_matches_go() {
        let mk = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
        };
        assert!(validate_custom_headers(&mk(&[("X-Ok", "v")])).is_ok());
        assert_eq!(
            validate_custom_headers(&mk(&[("Host", "evil")])).unwrap_err(),
            "custom header \"Host\" is not allowed"
        );
        assert_eq!(
            validate_custom_headers(&mk(&[("Content-Length", "5")])).unwrap_err(),
            "custom header \"Content-Length\" is not allowed"
        );
        assert!(validate_custom_headers(&mk(&[("X-Bad", "a\r\nb")])).is_err());
        assert!(validate_custom_headers(&mk(&[("Bad Name", "v")])).is_err());
        assert!(validate_custom_headers(&mk(&[("", "v")])).is_err());
    }

    #[test]
    fn toml_roundtrip_and_db_save() {
        let dir = tmpdir("roundtrip");
        let pool = StoragePool::open(&dir).unwrap();
        let snap = crate::catalog::load_from_pool(&pool, &dir).unwrap();
        let mut cfg = load_device_config(&pool, &dir, &snap).unwrap();
        assert_eq!(cfg.host, "127.0.0.1");
        assert!(cfg.port == "8399" || cfg.port == std::env::var("PORT").unwrap_or_default());
        cfg.default_model = "auto".into();
        cfg.routes = crate::routes::normalize_routes(&[RouteData {
            id: "r1".into(),
            description: "d".into(),
            strategy: "priority".into(),
            enabled: true,
            min_context: 0,
            targets: vec![RouteTargetData { provider: "p".into(), model: "m".into(), free_mode: String::new(), route: String::new(), enabled: true, exceptions: Vec::new() }],
        }]);
        save_config_toml(&dir, &cfg).unwrap();
        let text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(text.contains("[[routes]]"), "{text}");
        assert!(text.contains("id = \"r1\""), "{text}");

        let providers = vec![ProviderFull {
            name: "p1".into(),
            provider_type: "openai_compatible".into(),
            api_key: "sk-test-one".into(),
            models: vec!["m1".into()],
            ..Default::default()
        }];
        cfg.active_providers = Some(vec!["p1".into()]);
        cfg.api_key = "master-test".into();
        save_secrets_and_providers(&pool, &cfg, &providers, false).unwrap();

        // Reload: snapshot sees the provider, device sees key + active + route.
        let snap2 = crate::catalog::load_from_pool(&pool, &dir).unwrap();
        assert_eq!(snap2.provider_count(), 1);
        assert_eq!(snap2.route_count(), 1);
        let cfg2 = load_device_config(&pool, &dir, &snap2).unwrap();
        assert_eq!(cfg2.api_key, "master-test");
        assert_eq!(cfg2.active_providers, Some(vec!["p1".to_string()]));
        assert_eq!(cfg2.routes.len(), 1);
        // config.toml never holds the secret.
        let text2 = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(!text2.contains("sk-test-one") && !text2.contains("master-test"), "{text2}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_active_drops_credentialess_vertex() {
        let mut cfg = DeviceConfig {
            host: "127.0.0.1".into(),
            port: "8399".into(),
            proxy_url: String::new(),
            db_path: String::new(),
            api_key: String::new(),
            default_model: "auto".into(),
            fallback_model: String::new(),
            active_providers: Some(vec!["gcp".into(), "p1".into(), "p1".into(), "ghost".into()]),
            affinity_policy: "sticky".into(),
            allow_lan: false,
            auto_fallback: None,
            log_retention_days: None,
            verbose_logging: false,
            launch_at_login: None,
            minimize_to_tray: None,
            setup_completed: false,
            routes: Vec::new(),
        };
        let providers = vec![
            ProviderFull { name: "gcp".into(), provider_type: "gcp_vertex_ai".into(), ..Default::default() },
            ProviderFull { name: "p1".into(), provider_type: "openai_compatible".into(), ..Default::default() },
        ];
        assert!(sanitize_active_providers(&mut cfg, &providers));
        assert_eq!(cfg.active_providers, Some(vec!["p1".to_string()]));
    }

    #[test]
    fn launch_at_login_builders_and_linux_sync() {
        let plist = build_darwin_launch_agent_plist("/Applications/OpenLapwing.app/Contents/MacOS/OpenLapwing");
        assert!(plist.contains("<string>net.openlapwing.lapwing</string>"));
        assert!(plist.contains("<true/>"));

        let desktop = build_linux_autostart_desktop_entry("/opt/app/lapwingd%1");
        assert!(desktop.contains("Exec=\"/opt/app/lapwingd%%1\""));
        assert!(desktop.contains("X-GNOME-Autostart-enabled=true"));

        let dir = tmpdir("autostart");
        let xdg = dir.join("xdg");
        sync_linux_launch_at_login(&dir, Some(&xdg.to_string_lossy()), "/usr/bin/lapwingd", true).unwrap();
        let entry = xdg.join("autostart").join("lapwing.desktop");
        assert!(entry.is_file());
        sync_linux_launch_at_login(&dir, Some(&xdg.to_string_lossy()), "/usr/bin/lapwingd", false).unwrap();
        assert!(!entry.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
