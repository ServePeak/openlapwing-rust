//! Zero-duplication catalog (DESIGN §4): a single immutable
//! [`CatalogSnapshot`] behind `ArcSwap`, built from a contiguous string
//! arena + flat `Vec<ModelEntry>` + precomputed [`CatalogIndex`].
//!
//! Loading mirrors Go `internal/config/store.go`
//! (`LoadSecretsAndProvidersFromDB` + `providerSettingsPayload`): provider
//! rows + `settings_config` JSON parsed into typed structs at load time
//! only. The snapshot itself stores NO `serde_json::Value` trees — every
//! string (including raw custom-body JSON) lives in the arena and entries
//! hold `(offset,len)` ranges into it.

use std::collections::HashMap;
use std::fmt;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::storage::{StoragePool, StorageResult};

// ---------------------------------------------------------------------------
// Load-time mirrors of Go config types (internal/config/config.go,
// pricing.go, routes.go, store.go providerSettingsPayload).
// ---------------------------------------------------------------------------

fn is_false(v: &bool) -> bool {
    !*v
}
fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ModelHealth {
    #[serde(default)]
    pub available: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub disabled: bool,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub latency_ms: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_vision: Option<bool>,
}

impl ModelHealth {
    /// Go `IsServingDisabled`: Disabled || !Available.
    pub fn is_serving_disabled(&self) -> bool {
        self.disabled || !self.available
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ModelPrice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_per_1m: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_per_1m: Option<f64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub currency: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct QuotaSpec {
    #[serde(default)]
    pub quota_type: String,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub pool_key: String,
    #[serde(default)]
    pub rpm: i64,
    #[serde(default)]
    pub rpd: i64,
    #[serde(default)]
    pub tpm: i64,
    #[serde(default)]
    pub tpd: i64,
    #[serde(default)]
    pub max_input_tokens: i64,
    #[serde(default)]
    pub max_output_tokens: i64,
    #[serde(default)]
    pub reset_tz: String,
}

/// Mirror of Go `providerSettingsPayload` (the `settings_config` JSONblob).
/// Load-time only: converted into arena ranges by the builder.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ProviderSettingsPayload {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub auth_type: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub project_id: String,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub credentials_json: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub model_status: HashMap<String, ModelHealth>,
    #[serde(default)]
    pub models_fetched_at: i64,
    #[serde(default)]
    pub quota_spec: Option<QuotaSpec>,
    #[serde(default)]
    pub model_quotas: HashMap<String, QuotaSpec>,
    #[serde(default)]
    pub quota_mode: String,
    #[serde(default)]
    pub model_pricing: HashMap<String, ModelPrice>,
    #[serde(default)]
    pub model_context: HashMap<String, i64>,
    #[serde(default)]
    pub model_free: HashMap<String, bool>,
    #[serde(default)]
    pub free: Option<bool>,
    #[serde(default)]
    pub custom_headers: HashMap<String, String>,
    #[serde(default)]
    pub custom_body: HashMap<String, Box<RawValue>>,
    #[serde(default)]
    pub api_key_expires_at: String,
    #[serde(default)]
    pub payg_amount: Option<f64>,
    #[serde(default)]
    pub monthly_amount: Option<f64>,
}

impl ProviderSettingsPayload {
    /// Go `EffectiveModelFree`: per-model entry wins over provider-level.
    pub fn effective_model_free(&self, model: &str) -> Option<bool> {
        self.model_free.get(model).copied().or(self.free)
    }
    /// Go `EffectiveQuotaMode`: "model" only when explicitly set.
    pub fn effective_quota_mode(&self) -> &str {
        if self.quota_mode.eq_ignore_ascii_case("model") {
            "model"
        } else {
            "provider"
        }
    }
}

/// One provider row as read from the `providers` table (mirrors the column
/// set in Go `LoadSecretsAndProvidersFromDB`).
#[derive(Debug, Clone)]
pub struct ProviderRow {
    pub name: String,
    pub provider_type: String,
    pub enabled: bool,
    pub settings: ProviderSettingsPayload,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct DeviceConfigToml {
    #[serde(default)]
    routes: Vec<RouteToml>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RouteToml {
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
    targets: Vec<RouteTargetToml>,
}

/// Exception rule attached to a route target (provider and/or model wildcard).
/// Empty `provider` matches any provider; empty `model` matches any model.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RouteExceptionData {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RouteTargetToml {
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
    exceptions: Vec<RouteExceptionData>,
}

/// Stored route target (mirror of Go `RouteTarget`). Plain strings: routes
/// are few (25 in the oracle fixture) and are not the hot catalog path.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteTargetData {
    pub provider: String,
    pub model: String,
    pub free_mode: String,
    pub route: String,
    pub enabled: bool,
    pub exceptions: Vec<RouteExceptionData>,
}

/// Stored route (mirror of Go `RouteConfig` as persisted in `config.toml`).
#[derive(Debug, Clone, PartialEq)]
pub struct RouteData {
    pub id: String,
    pub description: String,
    pub strategy: String,
    pub enabled: bool,
    pub min_context: i64,
    pub targets: Vec<RouteTargetData>,
}

// ---------------------------------------------------------------------------
// Snapshot (arena ranges only — no owned strings, no Value trees)
// ---------------------------------------------------------------------------

/// `(offset,len)` into [`CatalogSnapshot::arena`].
pub type StrRef = (u32, u32);

#[derive(Clone)]
pub struct ProviderEntry {
    pub name: StrRef,
    pub label: StrRef,
    pub provider_type: StrRef,
    pub base_url: StrRef,
    pub project_id: StrRef,
    pub location: StrRef,
    pub auth_type: StrRef,
    pub source: StrRef,
    /// Secrets interned like every other string; accessors below. Kept for
    /// the router. Never derive-printed (ranges only).
    pub api_key: StrRef,
    pub credentials_json: StrRef,
    pub enabled: bool,
    /// Contiguous slice of `models` belonging to this provider.
    pub model_range: Range<usize>,
    pub models_fetched_at: i64,
    pub quota_spec: Option<QuotaSpec>,
    /// Per-model quota specs (`model_quotas`), interned model id -> spec.
    /// Kept on the provider so quota snapshots and pool-key derivation see
    /// entries for models that are not in the listed model set.
    pub model_quotas: Vec<(StrRef, QuotaSpec)>,
    pub quota_mode: StrRef,
    pub custom_headers: Vec<(StrRef, StrRef)>,
    /// Raw JSON text per custom-body entry, interned (not parsed trees).
    pub custom_body: Vec<(StrRef, StrRef)>,
    pub api_key_expires_at: StrRef,
    pub payg_amount: Option<f64>,
    pub monthly_amount: Option<f64>,
    pub free: Option<bool>,
}

#[derive(Clone)]
pub struct ModelEntry {
    pub provider_idx: u32,
    pub id: StrRef,
    pub context: Option<i64>,
    pub input_per_1m: Option<f64>,
    pub output_per_1m: Option<f64>,
    pub currency: StrRef,
    /// Effective free flag precomputed at load (model > provider > None).
    pub free: Option<bool>,
    /// Per-model `model_free` entry only (None = inherit provider level).
    /// Stored so GET /api/config can reconstruct the original map.
    pub model_free: Option<bool>,
    pub quota: Option<QuotaSpec>,
    pub available: bool,
    pub disabled: bool,
    pub latency_ms: i64,
    pub error: StrRef,
    pub updated_at: i64,
    pub supports_vision: Option<bool>,
    /// Whether a `model_status` entry existed at load (distinguishes
    /// "no health record" from a zero-valued record, like Go map lookup).
    pub has_health: bool,
    /// Whether a `model_pricing` entry existed at load.
    pub has_price: bool,
}

/// One provider's contribution to an aggregated (cross-provider) model.
/// Precomputed at snapshot build so catalog listing streams from the
/// index with no per-request HashMap grouping.
#[derive(Clone)]
pub struct AggContrib {
    pub provider_idx: u32,
    pub model_idx: u32,
    /// Provider is active AND has required credentials (Go `provActive`).
    pub prov_active: bool,
    /// Go `effAvail` for this (provider, model) pair.
    pub eff_avail: bool,
}

/// All provider contributions for one distinct model id, in first-appearance
/// order (provider order, then model order within the provider).
#[derive(Clone)]
pub struct AggregatedModel {
    pub id: StrRef,
    pub contribs: Vec<AggContrib>,
}

impl ModelEntry {
    pub fn is_serving_disabled(&self) -> bool {
        self.disabled || !self.available
    }
}

/// Precomputed indexes. Keys are FNV-1a hashes (no duplicated key strings);
/// collisions are resolved by verifying arena strings at lookup time.
#[derive(Debug, Default)]
pub struct CatalogIndex {
    by_model: HashMap<u64, Vec<u32>>,
    by_provider_models: HashMap<u64, Vec<u32>>,
    provider_by_name: HashMap<u64, Vec<u32>>,
}

pub fn fnv1a64(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub struct CatalogSnapshot {
    arena: String,
    providers: Vec<ProviderEntry>,
    models: Vec<ModelEntry>,
    routes: Vec<RouteData>,
    active_providers: Vec<StrRef>,
    /// True when ActiveProviders was nil in Go terms (all providers active).
    active_implicit_all: bool,
    /// Cross-provider aggregated models in first-appearance order.
    aggregated: Vec<AggregatedModel>,
    index: CatalogIndex,
}

/// Go `ProviderConfig.HasRequiredCredentials` on plain strings
/// (internal/config/config.go:366).
pub fn has_required_credentials(
    provider_type: &str,
    name: &str,
    auth_type: &str,
    api_key: &str,
    credentials_json: &str,
) -> bool {
    let typ = provider_type.trim().to_lowercase();
    let nm = name.trim().to_lowercase();
    let is_vertex = typ == "gcp_vertex_ai" || typ == "vertex_ai" || typ == "gcp" || nm == "gcp" || nm.starts_with("gcp-");
    if is_vertex {
        if effective_auth_type_str(auth_type, api_key, credentials_json) == "credentials_json" {
            return !credentials_json.trim().is_empty();
        }
        return !api_key.trim().is_empty();
    }
    true
}

/// Go `ProviderConfig.EffectiveAuthType` on plain strings.
pub fn effective_auth_type_str(auth_type: &str, api_key: &str, credentials_json: &str) -> &'static str {
    if auth_type.trim().eq_ignore_ascii_case("credentials_json") {
        "credentials_json"
    } else if auth_type.trim().eq_ignore_ascii_case("api_key") {
        "api_key"
    } else if !credentials_json.trim().is_empty() && api_key.trim().is_empty() {
        "credentials_json"
    } else {
        "api_key"
    }
}

impl fmt::Debug for CatalogSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Counts only: the arena holds secrets, never dump it.
        f.debug_struct("CatalogSnapshot")
            .field("providers", &self.providers.len())
            .field("models", &self.models.len())
            .field("routes", &self.routes.len())
            .field("arena_bytes", &self.arena.len())
            .finish()
    }
}

struct ArenaBuilder {
    buf: String,
}

impl ArenaBuilder {
    fn intern(&mut self, s: &str) -> StrRef {
        let start = self.buf.len() as u32;
        self.buf.push_str(s);
        (start, s.len() as u32)
    }
}

impl CatalogSnapshot {
    pub fn empty() -> Self {
        Self::build(Vec::new(), Vec::new(), Vec::new())
    }

    pub fn build(rows: Vec<ProviderRow>, active_providers: Vec<String>, routes: Vec<RouteData>) -> Self {
        Self::build_with_active(rows, Some(active_providers), routes)
    }

    /// `active_providers = None` means Go-nil ActiveProviders (all providers
    /// implicitly active); `Some(list)` is the explicit list (possibly empty).
    pub fn build_with_active(
        rows: Vec<ProviderRow>,
        active_providers: Option<Vec<String>>,
        routes: Vec<RouteData>,
    ) -> Self {
        let mut arena = ArenaBuilder { buf: String::new() };
        let mut providers: Vec<ProviderEntry> = Vec::with_capacity(rows.len());
        let mut models: Vec<ModelEntry> = Vec::new();
        let mut index = CatalogIndex::default();

        for (pidx, row) in rows.iter().enumerate() {
            let s = &row.settings;
            let name = arena.intern(&row.name);
            let label = arena.intern(&s.label);
            let provider_type = arena.intern(&row.provider_type);
            let base_url = arena.intern(&s.base_url);
            let project_id = arena.intern(&s.project_id);
            let location = arena.intern(&s.location);
            let auth_type = arena.intern(&s.auth_type);
            let source = arena.intern(&s.source);
            let api_key = arena.intern(&s.api_key);
            let credentials_json = arena.intern(&s.credentials_json);
            let quota_mode = arena.intern(s.effective_quota_mode());
            let api_key_expires_at = arena.intern(&s.api_key_expires_at);

            // Deterministic order for header/body hash maps.
            let mut headers: Vec<(&String, &String)> = s.custom_headers.iter().collect();
            headers.sort();
            let custom_headers: Vec<(StrRef, StrRef)> =
                headers.iter().map(|(k, v)| (arena.intern(k), arena.intern(v))).collect();
            let mut body: Vec<(&String, &Box<RawValue>)> = s.custom_body.iter().collect();
            body.sort_by(|a, b| a.0.cmp(b.0));
            let custom_body: Vec<(StrRef, StrRef)> =
                body.iter().map(|(k, v)| (arena.intern(k), arena.intern(v.get()))).collect();

            let start = models.len();
            let name_str = &row.name;
            for model_id in &s.models {
                let midx = models.len() as u32;
                let health = s.model_status.get(model_id);
                let price = s.model_pricing.get(model_id);
                let entry = ModelEntry {
                    provider_idx: pidx as u32,
                    id: arena.intern(model_id),
                    context: s.model_context.get(model_id).copied(),
                    input_per_1m: price.and_then(|p| p.input_per_1m),
                    output_per_1m: price.and_then(|p| p.output_per_1m),
                    currency: arena.intern(price.map(|p| p.currency.as_str()).unwrap_or("")),
                    free: s.effective_model_free(model_id),
                    model_free: s.model_free.get(model_id).copied(),
                    quota: s.model_quotas.get(model_id).cloned(),
                    available: health.map(|h| h.available).unwrap_or(false),
                    disabled: health.map(|h| h.disabled).unwrap_or(false),
                    latency_ms: health.map(|h| h.latency_ms).unwrap_or(0),
                    error: arena.intern(health.map(|h| h.error.as_str()).unwrap_or("")),
                    updated_at: health.map(|h| h.updated_at).unwrap_or(0),
                    supports_vision: health.and_then(|h| h.supports_vision),
                    has_health: health.is_some(),
                    has_price: price.is_some(),
                };
                models.push(entry);
                index.by_model.entry(fnv1a64(model_id)).or_default().push(midx);
                index.by_provider_models.entry(fnv1a64(name_str)).or_default().push(midx);
            }
            index.provider_by_name.entry(fnv1a64(name_str)).or_default().push(pidx as u32);

            providers.push(ProviderEntry {
                name,
                label,
                provider_type,
                base_url,
                project_id,
                location,
                auth_type,
                source,
                api_key,
                credentials_json,
                enabled: row.enabled,
                model_range: start..models.len(),
                models_fetched_at: s.models_fetched_at,
                quota_spec: s.quota_spec.clone(),
                model_quotas: {
                    let mut mq: Vec<(&String, &QuotaSpec)> = s.model_quotas.iter().collect();
                    mq.sort_by(|a, b| a.0.cmp(b.0));
                    mq.iter()
                        .map(|(k, v)| (arena.intern(k), (*v).clone()))
                        .collect()
                },
                quota_mode,
                custom_headers,
                custom_body,
                api_key_expires_at,
                payg_amount: s.payg_amount,
                monthly_amount: s.monthly_amount,
                free: s.free,
            });
        }

        let active: Vec<StrRef> = active_providers
            .as_ref()
            .map(|list| list.iter().map(|a| arena.intern(a)).collect())
            .unwrap_or_default();

        // Cross-provider aggregation (build-time grouping into CatalogIndex;
        // request handlers stream from this with no per-request HashMap).
        // Mirrors Go handleModels aggregation inputs: provActive (active +
        // credentials) and effAvail (multimodal vs verified-available).
        let mut aggregated: Vec<AggregatedModel> = Vec::new();
        let mut group_index: HashMap<u64, Vec<usize>> = HashMap::new();
        for (midx, m) in models.iter().enumerate() {
            let (off, len) = (m.id.0 as usize, m.id.1 as usize);
            let id_str: &str = arena.buf.get(off..off + len).unwrap_or("");
            let prov = &providers[m.provider_idx as usize];
            let (poff, plen) = (prov.name.0 as usize, prov.name.1 as usize);
            let pname: &str = arena.buf.get(poff..poff + plen).unwrap_or("");
            let is_active = match &active_providers {
                None => true,
                Some(list) => list.iter().any(|a| a.trim().eq_ignore_ascii_case(pname.trim())),
            };
            let (toff, tlen) = (prov.provider_type.0 as usize, prov.provider_type.1 as usize);
            let (aoff, alen) = (prov.auth_type.0 as usize, prov.auth_type.1 as usize);
            let (koff, klen) = (prov.api_key.0 as usize, prov.api_key.1 as usize);
            let (coff, clen) = (prov.credentials_json.0 as usize, prov.credentials_json.1 as usize);
            let prov_active = is_active
                && has_required_credentials(
                    arena.buf.get(toff..toff + tlen).unwrap_or(""),
                    pname,
                    arena.buf.get(aoff..aoff + alen).unwrap_or(""),
                    arena.buf.get(koff..koff + klen).unwrap_or(""),
                    arena.buf.get(coff..coff + clen).unwrap_or(""),
                );
            let eff_avail = if crate::modality::is_supported_multimodal_model_name(id_str) {
                prov_active && !m.disabled
            } else {
                prov_active && m.available && !m.disabled
            };
            let contrib = AggContrib {
                provider_idx: m.provider_idx,
                model_idx: midx as u32,
                prov_active,
                eff_avail,
            };
            let h = fnv1a64(id_str);
            let mut found: Option<usize> = None;
            if let Some(cands) = group_index.get(&h) {
                for &gi in cands {
                    let g = &aggregated[gi];
                    let (goff, glen) = (g.id.0 as usize, g.id.1 as usize);
                    if arena.buf.get(goff..goff + glen).unwrap_or("") == id_str {
                        found = Some(gi);
                        break;
                    }
                }
            }
            match found {
                Some(gi) => aggregated[gi].contribs.push(contrib),
                None => {
                    let gi = aggregated.len();
                    aggregated.push(AggregatedModel { id: m.id, contribs: vec![contrib] });
                    group_index.entry(h).or_default().push(gi);
                }
            }
        }

        Self {
            arena: arena.buf,
            providers,
            models,
            routes,
            active_providers: active,
            active_implicit_all: active_providers.is_none(),
            aggregated,
            index,
        }
    }

    pub fn arena_str(&self, r: StrRef) -> &str {
        let (off, len) = (r.0 as usize, r.1 as usize);
        self.arena.get(off..off + len).unwrap_or("")
    }

    pub fn providers(&self) -> &[ProviderEntry] {
        &self.providers
    }
    pub fn models(&self) -> &[ModelEntry] {
        &self.models
    }
    /// Custom routes exactly as stored in `config.toml` (excludes the
    /// built-in `auto` unless it was stored explicitly).
    pub fn routes(&self) -> &[RouteData] {
        &self.routes
    }
    pub fn provider_count(&self) -> usize {
        self.providers.len()
    }
    pub fn model_count(&self) -> usize {
        self.models.len()
    }
    pub fn route_count(&self) -> usize {
        self.routes.len()
    }
    /// Go `EffectiveRoutes` count: stored routes + built-in `auto` (once).
    pub fn effective_route_count(&self) -> usize {
        let has_auto = self.routes.iter().any(|r| r.id.eq_ignore_ascii_case("auto"));
        self.routes.len() + if has_auto { 0 } else { 1 }
    }
    pub fn has_route(&self, id: &str) -> bool {
        self.routes.iter().any(|r| r.id.eq_ignore_ascii_case(id.trim()))
    }
    pub fn active_provider_names(&self) -> Vec<&str> {
        self.active_providers.iter().map(|r| self.arena_str(*r)).collect()
    }
    /// Go-nil ActiveProviders when implicit-all, else the explicit list.
    pub fn active_providers_opt(&self) -> Option<Vec<String>> {
        if self.active_implicit_all {
            None
        } else {
            Some(self.active_provider_names().iter().map(|s| s.to_string()).collect())
        }
    }
    pub fn active_implicit_all(&self) -> bool {
        self.active_implicit_all
    }
    /// Go `IsProviderNameActive` (case-insensitive; nil list = all active).
    pub fn is_provider_active(&self, name: &str) -> bool {
        if self.active_implicit_all {
            return true;
        }
        let target = name.trim();
        self.active_provider_names().iter().any(|a| a.trim().eq_ignore_ascii_case(target))
    }
    pub fn provider_has_required_credentials(&self, p: &ProviderEntry) -> bool {
        has_required_credentials(
            self.arena_str(p.provider_type),
            self.arena_str(p.name),
            self.arena_str(p.auth_type),
            self.arena_str(p.api_key),
            self.arena_str(p.credentials_json),
        )
    }
    pub fn provider_effective_auth_type(&self, p: &ProviderEntry) -> &'static str {
        effective_auth_type_str(
            self.arena_str(p.auth_type),
            self.arena_str(p.api_key),
            self.arena_str(p.credentials_json),
        )
    }
    /// Cross-provider aggregated models in first-appearance order.
    pub fn aggregated_models(&self) -> &[AggregatedModel] {
        &self.aggregated
    }
    pub fn aggregated_id(&self, g: &AggregatedModel) -> &str {
        self.arena_str(g.id)
    }

    pub fn model_id(&self, m: &ModelEntry) -> &str {
        self.arena_str(m.id)
    }
    pub fn provider_name(&self, p: &ProviderEntry) -> &str {
        self.arena_str(p.name)
    }

    pub fn provider_by_name(&self, name: &str) -> Option<&ProviderEntry> {
        let candidates = self.index.provider_by_name.get(&fnv1a64(name.trim()))?;
        for &idx in candidates {
            let p = &self.providers[idx as usize];
            if self.arena_str(p.name) == name.trim() {
                return Some(p);
            }
        }
        None
    }

    /// All entries whose model id matches exactly (ids are unique across
    /// providers in practice; duplicates all resolve like Go scans).
    pub fn lookup_models(&self, model_id: &str) -> Vec<&ModelEntry> {
        let mut out = Vec::new();
        if let Some(candidates) = self.index.by_model.get(&fnv1a64(model_id.trim())) {
            for &idx in candidates {
                let m = &self.models[idx as usize];
                if self.arena_str(m.id) == model_id.trim() {
                    out.push(m);
                }
            }
        }
        out
    }

    pub fn lookup_model(&self, model_id: &str) -> Option<&ModelEntry> {
        self.lookup_models(model_id).into_iter().next()
    }

    /// Contiguous model slice for a provider (empty if unknown).
    pub fn models_for_provider(&self, provider_name: &str) -> &[ModelEntry] {
        match self.provider_by_name(provider_name) {
            Some(p) => &self.models[p.model_range.clone()],
            None => &[],
        }
    }

    pub fn provider_of_model(&self, m: &ModelEntry) -> Option<&ProviderEntry> {
        self.providers.get(m.provider_idx as usize)
    }
}

/// Load routes from `$data_dir/config.toml` (Go persists routes there via
/// `SaveConfig`; providers/secrets stay in SQLite). Missing file → empty.
/// Malformed file → error (fail closed, like Go `LoadConfig`).
pub fn load_routes_from_config(data_dir: &Path) -> StorageResult<Vec<RouteData>> {
    let path = crate::paths::config_path(data_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Box::new(e)),
    };
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let parsed: DeviceConfigToml = toml::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
    Ok(parsed
        .routes
        .into_iter()
        .map(|r| RouteData {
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
                        .map(|e| RouteExceptionData {
                            provider: e.provider.trim().to_string(),
                            model: e.model.trim().to_string(),
                        })
                        .filter(|e| !e.provider.is_empty() || !e.model.is_empty())
                        .collect(),
                })
                .collect(),
        })
        .collect())
}

/// Load a fresh snapshot from the SQLite providers table (+ routes from
/// `config.toml`). A row whose `settings_config` fails to parse yields an
/// empty settings payload, mirroring Go's ignored `json.Unmarshal` error.
pub fn load_from_pool(pool: &StoragePool, data_dir: &Path) -> StorageResult<Arc<CatalogSnapshot>> {
    let rows = pool.with_reader(|conn| {
        let mut stmt = conn.prepare(
            "SELECT name, provider_type, enabled, settings_config FROM providers ORDER BY sort_order ASC",
        )?;
        let mapped = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for item in mapped {
            if let Ok((name, provider_type, enabled, settings_raw)) = item {
                let settings: ProviderSettingsPayload =
                    serde_json::from_str(&settings_raw).unwrap_or_default();
                out.push(ProviderRow {
                    name,
                    provider_type,
                    enabled: enabled != 0,
                    settings,
                });
            }
        }
        Ok(out)
    })?;

    // ActiveProviders resolution mirrors Go LoadSecretsAndProvidersFromDB
    // (store.go:329-345): a parseable `active_providers` secret wins
    // (filtered to existing provider names, exact match; JSON null ->
    // empty list), otherwise the enabled-column fallback is used, and an
    // empty fallback means Go-nil (implicit all-active).
    let enabled_fallback: Vec<String> = rows.iter().filter(|r| r.enabled).map(|r| r.name.clone()).collect();
    let active: Option<Vec<String>> = {
        let raw: Option<String> = pool
            .with_reader(|conn| {
                let v: Result<String, _> = conn.query_row(
                    "SELECT value FROM gateway_secrets WHERE key = 'active_providers'",
                    [],
                    |row| row.get(0),
                );
                Ok(v.ok())
            })
            .unwrap_or(None);
        match raw {
            Some(raw) if !raw.is_empty() => match serde_json::from_str::<Option<Vec<String>>>(&raw) {
                Ok(Some(list)) => Some(
                    list.into_iter()
                        .filter(|a| rows.iter().any(|r| &r.name == a))
                        .collect(),
                ),
                Ok(None) => Some(Vec::new()), // JSON "null": Go filtered empty slice
                Err(_) => {
                    if enabled_fallback.is_empty() {
                        None
                    } else {
                        Some(enabled_fallback.clone())
                    }
                }
            },
            _ => {
                if enabled_fallback.is_empty() {
                    None
                } else {
                    Some(enabled_fallback.clone())
                }
            }
        }
    };

    let routes = load_routes_from_config(data_dir)?;
    Ok(Arc::new(CatalogSnapshot::build_with_active(rows, active, routes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_row(name: &str, models: &[&str]) -> ProviderRow {
        let mut settings = ProviderSettingsPayload {
            base_url: "http://127.0.0.1:18500/v1".into(),
            api_key: "sk-test-fake".into(),
            models: models.iter().map(|m| m.to_string()).collect(),
            ..Default::default()
        };
        for m in models {
            settings.model_status.insert(
                m.to_string(),
                ModelHealth {
                    available: true,
                    latency_ms: 10,
                    updated_at: 1700000000,
                    ..Default::default()
                },
            );
        }
        ProviderRow {
            name: name.into(),
            provider_type: "openai_compatible".into(),
            enabled: true,
            settings,
        }
    }

    #[test]
    fn snapshot_lookup_and_arena() {
        let mut row = sample_row("oracle-openai", &["oracle-chat-model", "other-model"]);
        row.settings.model_context.insert("oracle-chat-model".into(), 128000);
        row.settings.model_pricing.insert(
            "oracle-chat-model".into(),
            ModelPrice {
                input_per_1m: Some(1.5),
                output_per_1m: Some(3.0),
                currency: "USD".into(),
            },
        );
        row.settings
            .custom_body
            .insert("k".into(), serde_json::value::RawValue::from_string("\"v\"".into()).unwrap());
        let snap = CatalogSnapshot::build(
            vec![row, sample_row("oracle-gemini", &["gemini-oracle-flash"])],
            vec!["oracle-openai".into()],
            vec![RouteData {
                id: "r1".into(),
                description: String::new(),
                strategy: "priority".into(),
                enabled: true,
                min_context: 0,
                targets: vec![],
            }],
        );
        assert_eq!(snap.provider_count(), 2);
        assert_eq!(snap.model_count(), 3);
        assert_eq!(snap.route_count(), 1);
        assert_eq!(snap.effective_route_count(), 2);

        let m = snap.lookup_model("oracle-chat-model").expect("known model");
        assert_eq!(m.context, Some(128000));
        assert_eq!(m.input_per_1m, Some(1.5));
        assert!(!m.is_serving_disabled());
        let prov = snap.provider_of_model(m).unwrap();
        assert_eq!(snap.provider_name(prov), "oracle-openai");
        assert_eq!(snap.arena_str(prov.api_key), "sk-test-fake");
        // Custom body is raw interned text, not a parsed tree.
        assert_eq!(snap.arena_str(prov.custom_body[0].1), "\"v\"");

        assert_eq!(snap.models_for_provider("oracle-gemini").len(), 1);
        assert_eq!(snap.models_for_provider("oracle-gemini")[0].id, snap.lookup_model("gemini-oracle-flash").unwrap().id);
        assert!(snap.lookup_model("no-such-model").is_none());
        assert!(snap.provider_by_name(" oracle-openai ").is_some());
        // Debug must not leak arena secrets.
        let dbg = format!("{snap:?}");
        assert!(!dbg.contains("sk-test-fake"), "debug leaked secret: {dbg}");
    }
}
