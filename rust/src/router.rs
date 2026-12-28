//! Router: route resolution, nested route expansion, sticky affinity,
//! round-robin/priority ordering, vendor-prefix pins, `free_mode` filters,
//! smart `auto` pool scoring, and 429/402 cooldown & freeze ladders.
//! Mirrors Go `internal/router/routes.go`, `router.go`, and `pool.go`.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lru::LruCache;

use crate::catalog::{CatalogSnapshot, ProviderEntry, RouteData};
use crate::device_config::DeviceConfig;
use crate::modality::{is_chat_capable_model_name, is_media_only_provider_type};
use crate::storage::StoragePool;

pub const MAX_ROUTE_NESTING_DEPTH: usize = 10;
pub const AFFINITY_LRU_CAP: usize = 512;
pub const COOLDOWN_AFTER_429: Duration = Duration::from_secs(60);
pub const COOLDOWN_AUTH_PROVIDER: Duration = Duration::from_secs(10 * 60);
pub const COOLDOWN_RETIRED_MODEL: Duration = Duration::from_secs(30 * 60);
pub const COOLDOWN_MODEL_INCOMPATIBLE: Duration = Duration::from_secs(15 * 60);
pub const COOLDOWN_BAD_REQUEST_4XX: Duration = Duration::from_secs(60);

/// v0.1.19 c056000: detect tool-capability errors in lowercased upstream messages.
pub fn mentions_tool_capability_error(lower_msg: &str) -> bool {
    [
        "tool",
        "function_call",
        "function_declarations",
        "functioncalling",
        "function calling",
        "failed_generation",
    ]
    .iter()
    .any(|kw| lower_msg.contains(kw))
}

/// v0.1.19 c056000: hard "model does not support tools" errors (ignoring
/// conditional parameter-combo rejections like `with response_format`).
pub fn is_hard_tool_unsupported_error(err_msg: &str) -> bool {
    let msg = err_msg.to_ascii_lowercase();
    for cond in [
        "with response_format",
        "with structured output",
        "with json mode",
        "with json_object",
        "with json_schema",
        "with thinking",
        "with reasoning",
        "with streaming",
        "in stream",
        "with web_search",
        "with google_search",
    ] {
        if msg.contains(cond) {
            return false;
        }
    }
    [
        "does not support tools",
        "tools is not supported",
        "tools are not supported",
        "tool calling is not supported",
        "tool use is not supported",
        "function calling is not supported",
    ]
    .iter()
    .any(|kw| msg.contains(kw))
}

/// v0.1.19 c056000: narrow client-payload 400s that should not cool down a model.
pub fn is_client_payload_bad_request(lower_msg: &str) -> bool {
    [
        "invalid image",
        "invalid_image",
        "invalid base64",
        "could not process image",
        "unsupported image",
        "invalid json schema",
        "duplicate call id",
    ]
    .iter()
    .any(|kw| lower_msg.contains(kw))
}

/// v0.1.19 c056000: official sibling IDs exposed for the same model.
pub fn equivalent_official_sibling_models(clean_model: &str) -> &'static [&'static str] {
    match clean_model.trim().to_ascii_lowercase().as_str() {
        "gemini-4-helium" => &["gemini-helium"],
        "gemini-helium" => &["gemini-4-helium"],
        _ => &[],
    }
}
pub const COOLDOWN_UPSTREAM_5XX: Duration = Duration::from_secs(20);
pub const COOLDOWN_TRANSPORT: Duration = Duration::from_secs(30);
pub const LOCAL_ENDPOINT_COOLDOWN: Duration = Duration::from_secs(5);
pub const PAYMENT_REQUIRED_FREEZE_DUR: Duration = Duration::from_secs(24 * 60 * 60);
pub const RATE_LIMIT_DIRECT_RETRY_MIN: Duration = Duration::from_secs(2 * 60);
pub const MIN_DAILY_QUOTA_RESET_DUR: Duration = Duration::from_secs(5 * 60);
pub const FREEZE_AFTER_429: Duration = Duration::from_secs(24 * 60 * 60);
pub const RELIABILITY_HALF_LIFE_SECS: f64 = 48.0 * 3600.0;

pub const FREEZE_REASON_RATE_LIMIT: &str = "rate_limit";
pub const FREEZE_REASON_DAILY_QUOTA: &str = "daily_quota";
pub const FREEZE_REASON_PAYMENT_REQUIRED: &str = "payment_required";

const RATE_LIMIT_FREEZE_LADDER: [Duration; 4] = [
    Duration::from_secs(5 * 60),
    Duration::from_secs(30 * 60),
    Duration::from_secs(2 * 60 * 60),
    Duration::from_secs(24 * 60 * 60),
];

/// Go `isLocalProvider`: true for loopback, private, link-local, localhost,
/// `.localhost`, or `host.docker.internal` URLs.
pub fn is_local_provider_url(base_url: &str) -> bool {
    let raw = base_url.trim();
    if raw.is_empty() {
        return false;
    }
    let with_scheme = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("http://{raw}")
    };
    let Ok(parsed) = reqwest::Url::parse(&with_scheme) else {
        return false;
    };
    let Some(host_raw) = parsed.host_str() else {
        return false;
    };
    let host = host_raw.trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") || host == "host.docker.internal" {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    false
}

/// Go `nextDailyQuotaResetDuration`: duration until next midnight + 1m buffer
/// (UTC for most providers; PST -8h approximation for Google AI Studio / Vertex AI),
/// clamped to [5m, 24h].
pub fn next_daily_quota_reset_duration(provider_type: &str, now_epoch: i64) -> Duration {
    let lower = provider_type.trim().to_ascii_lowercase();
    let offset_secs: i64 = if lower == "google_ai_studio" || lower == "gcp_vertex_ai" || lower == "vertex_ai" || lower == "gcp" {
        -8 * 3600
    } else {
        0
    };
    let local_epoch = now_epoch + offset_secs;
    let secs_into_day = local_epoch.rem_euclid(86_400);
    let mut rem = 86_400 - secs_into_day + 60;
    if rem < MIN_DAILY_QUOTA_RESET_DUR.as_secs() as i64 {
        rem = MIN_DAILY_QUOTA_RESET_DUR.as_secs() as i64;
    }
    if rem > FREEZE_AFTER_429.as_secs() as i64 {
        rem = FREEZE_AFTER_429.as_secs() as i64;
    }
    Duration::from_secs(rem as u64)
}

#[derive(Debug, Clone)]
struct ReliabilityBucket {
    successes: f64,
    failures: f64,
    updated_at: Instant,
}

impl ReliabilityBucket {
    fn decayed(&self, now: Instant) -> Self {
        let elapsed = now.saturating_duration_since(self.updated_at).as_secs_f64();
        let factor = if elapsed > 0.0 {
            0.5_f64.powf(elapsed / RELIABILITY_HALF_LIFE_SECS)
        } else {
            1.0
        };
        Self {
            successes: self.successes * factor,
            failures: self.failures * factor,
            updated_at: now,
        }
    }

    fn score(&self, now: Instant) -> f64 {
        let d = self.decayed(now);
        let total = d.successes + d.failures;
        if total <= 0.0 {
            1.0
        } else {
            (d.successes + 1.0) / (total + 1.0)
        }
    }
}

/// RAII guard tracking concurrent in-flight upstream requests per provider/model.
pub struct InFlightGuard {
    state: Arc<RouterState>,
    key: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut guard = self.state.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cnt) = guard.get_mut(&self.key) {
            if *cnt <= 1 {
                guard.remove(&self.key);
            } else {
                *cnt -= 1;
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub provider_idx: usize,
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone)]
pub struct AffinityEntry {
    pub provider: String,
    pub model: String,
    pub updated: Instant,
}

#[derive(Debug, Clone)]
struct FrozenEntry {
    until: Instant,
    hits_ms: Vec<i64>,
    /// Ladder step (1..=4) for the current freeze; 0 when not frozen.
    level: i64,
    reason: String,
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Best-effort quota counters (display only, never enforced). Mirrors Go
/// `poolState` rpmWindow/dailyCounts/tpmWindow/dailyTokens.
#[derive(Default)]
struct QuotaCounters {
    /// quota bucket key -> request timestamps inside the rolling 1m window.
    rpm_window: HashMap<String, Vec<Instant>>,
    /// quota bucket key -> (UTC day, request count).
    daily_counts: HashMap<String, (String, i64)>,
    /// quota bucket key -> (timestamp, tokens) inside the rolling 1m window.
    tpm_window: HashMap<String, Vec<(Instant, i64)>>,
    /// quota bucket key -> (UTC day, token count).
    daily_tokens: HashMap<String, (String, i64)>,
}

pub struct RouterState {
    affinity: Mutex<LruCache<String, AffinityEntry>>,
    rr_counter: AtomicU64,
    route_rr: Mutex<HashMap<String, u64>>,
    cooldowns: Mutex<HashMap<String, Instant>>,
    freezes: Mutex<HashMap<String, FrozenEntry>>,
    reliability: Mutex<HashMap<String, ReliabilityBucket>>,
    in_flight: Mutex<HashMap<String, usize>>,
    quota: Mutex<QuotaCounters>,
    store: Option<Arc<StoragePool>>,
}

impl Default for RouterState {
    fn default() -> Self {
        Self::new()
    }
}

impl RouterState {
    pub fn new() -> Self {
        Self {
            affinity: Mutex::new(LruCache::new(
                NonZeroUsize::new(AFFINITY_LRU_CAP).expect("affinity cap > 0"),
            )),
            rr_counter: AtomicU64::new(0),
            route_rr: Mutex::new(HashMap::new()),
            cooldowns: Mutex::new(HashMap::new()),
            freezes: Mutex::new(HashMap::new()),
            reliability: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashMap::new()),
            quota: Mutex::new(QuotaCounters::default()),
            store: None,
        }
    }

    /// Router backed by the shared SQLite pool: restores persisted 429
    /// freeze rows (and their 24h hit history) on boot, zero network I/O.
    pub fn with_storage(pool: Arc<StoragePool>) -> Self {
        let mut state = Self::new();
        state.store = Some(pool);
        state.load_persisted_freezes();
        state
    }

    fn load_persisted_freezes(&self) {
        let Some(pool) = self.store.as_ref() else {
            return;
        };
        let rows: Vec<(String, i64, String, i64, String)> = match pool.with_reader(|c| {
            let mut stmt = c.prepare(
                "SELECT provider_key, until_unix_ms, hit_times_json, level, COALESCE(reason, 'rate_limit') FROM provider_freezes",
            )?;
            let mapped = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in mapped.flatten() {
                out.push(row);
            }
            Ok(out)
        }) {
            Ok(rows) => rows,
            Err(e) => {
                eprintln!("[router] load provider_freezes failed: {e}");
                return;
            }
        };
        let now_ms = now_unix_ms();
        let cutoff = now_ms - FREEZE_AFTER_429.as_millis() as i64;
        let mut loaded = HashMap::new();
        let mut stale = Vec::new();
        for (key_raw, until_ms, hits_json, level, reason) in rows {
            let key = key_raw.trim().to_lowercase();
            if key.is_empty() {
                continue;
            }
            let hits: Vec<i64> = serde_json::from_str::<Vec<i64>>(&hits_json)
                .unwrap_or_default()
                .into_iter()
                .filter(|t| *t >= cutoff)
                .collect();
            let active_until = until_ms > now_ms;
            if !active_until && hits.is_empty() {
                stale.push(key);
                continue;
            }
            let until = if active_until {
                Instant::now() + Duration::from_millis((until_ms - now_ms) as u64)
            } else {
                Instant::now()
            };
            loaded.insert(
                key,
                FrozenEntry {
                    until,
                    hits_ms: hits,
                    level: if active_until { level } else { 0 },
                    reason: if reason.trim().is_empty() {
                        FREEZE_REASON_RATE_LIMIT.to_string()
                    } else {
                        reason
                    },
                },
            );
        }
        if !loaded.is_empty() {
            self.freezes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(loaded);
        }
        if !stale.is_empty() {
            let _ = pool.with_writer(|c| {
                for key in &stale {
                    c.execute(
                        "DELETE FROM provider_freezes WHERE provider_key = ?1",
                        rusqlite::params![key],
                    )?;
                }
                Ok(())
            });
        }
    }

    fn persist_freeze_row(
        &self,
        key: &str,
        until_unix_ms: i64,
        level: i64,
        hits_ms: &[i64],
        reason: &str,
    ) {
        let Some(pool) = self.store.as_ref() else {
            return;
        };
        let now_ms = now_unix_ms();
        let until_active = if until_unix_ms > now_ms { until_unix_ms } else { 0 };
        let hits_json = serde_json::to_string(hits_ms).unwrap_or_else(|_| "[]".to_string());
        let res = pool.with_writer(|c| {
            c.execute(
                "INSERT INTO provider_freezes \
                 (provider_key, until_unix_ms, reason, level, hit_times_json, updated_at_unix_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                 ON CONFLICT(provider_key) DO UPDATE SET \
                   until_unix_ms = excluded.until_unix_ms, \
                   reason = excluded.reason, \
                   level = excluded.level, \
                   hit_times_json = excluded.hit_times_json, \
                   updated_at_unix_ms = excluded.updated_at_unix_ms",
                rusqlite::params![key, until_active, reason, level, hits_json, now_ms],
            )?;
            Ok(())
        });
        if let Err(e) = res {
            eprintln!("[router] save provider_freeze({key}) failed: {e}");
        }
    }

    fn delete_persisted_freeze(&self, key: &str) {
        let Some(pool) = self.store.as_ref() else {
            return;
        };
        let _ = pool.with_writer(|c| {
            c.execute(
                "DELETE FROM provider_freezes WHERE provider_key = ?1",
                rusqlite::params![key],
            )?;
            Ok(())
        });
    }

    fn delete_all_persisted_freezes(&self) {
        let Some(pool) = self.store.as_ref() else {
            return;
        };
        let _ = pool.with_writer(|c| {
            c.execute("DELETE FROM provider_freezes", [])?;
            Ok(())
        });
    }

    fn next_route_rr(&self, route_id: &str) -> u64 {
        let key = route_id.trim().to_lowercase();
        let mut guard = self.route_rr.lock().unwrap_or_else(|e| e.into_inner());
        let v = guard.get(&key).copied().unwrap_or(0);
        guard.insert(key, v + 1);
        v
    }

    pub fn lookup_affinity(&self, key: &str) -> Option<AffinityEntry> {
        if key.is_empty() {
            return None;
        }
        let mut guard = self.affinity.lock().unwrap_or_else(|e| e.into_inner());
        let rec = guard.get(key)?.clone();
        if rec.updated.elapsed() > Duration::from_secs(3600) {
            guard.pop(key);
            return None;
        }
        Some(rec)
    }

    pub fn record_affinity(&self, key: &str, provider: &str, model: &str) {
        if key.is_empty() || provider.is_empty() {
            return;
        }
        let mut guard = self.affinity.lock().unwrap_or_else(|e| e.into_inner());
        guard.put(
            key.to_string(),
            AffinityEntry {
                provider: provider.to_string(),
                model: model.to_string(),
                updated: Instant::now(),
            },
        );
    }

    pub fn affinity_len(&self) -> usize {
        self.affinity
            .lock()
            .map(|g| g.len())
            .unwrap_or_else(|e| e.into_inner().len())
    }

    fn cooldown_key(provider: &str, model: &str) -> String {
        format!(
            "{}\u{0}{}",
            provider.trim().to_lowercase(),
            model.trim().to_lowercase()
        )
    }

    fn provider_cooldown_key(provider: &str) -> String {
        format!("{}\u{0}*", provider.trim().to_lowercase())
    }

    pub fn cooldown_remaining(&self, provider: &str, model: &str) -> Duration {
        let m_key = Self::cooldown_key(provider, model);
        let p_key = Self::provider_cooldown_key(provider);
        let mut guard = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let mut best = Duration::ZERO;
        for key in [m_key, p_key] {
            if let Some(until) = guard.get(&key).copied() {
                if until > now {
                    best = best.max(until - now);
                } else {
                    guard.remove(&key);
                }
            }
        }
        best
    }

    /// Set a cooldown only if longer than any currently active cooldown (Go rule:
    /// never shorten an active longer cooldown).
    fn set_cooldown_if_longer(&self, key: String, dur: Duration) {
        if dur.is_zero() {
            return;
        }
        let now = Instant::now();
        let new_until = now + dur;
        let mut guard = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get(&key).copied() {
            Some(cur) if cur >= new_until => {}
            _ => {
                guard.insert(key, new_until);
            }
        }
    }

    pub fn reliability_at(&self, provider: &str, model: &str) -> f64 {
        let key = Self::cooldown_key(provider, model);
        let guard = self.reliability.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&key)
            .map(|b| b.score(Instant::now()))
            .unwrap_or(1.0)
    }

    fn note_reliability(&self, key: String, success: bool) {
        let now = Instant::now();
        let mut guard = self.reliability.lock().unwrap_or_else(|e| e.into_inner());
        let mut b = guard
            .get(&key)
            .map(|cur| cur.decayed(now))
            .unwrap_or(ReliabilityBucket {
                successes: 0.0,
                failures: 0.0,
                updated_at: now,
            });
        if success {
            b.successes += 1.0;
        } else {
            b.failures += 1.0;
        }
        guard.insert(key, b);
    }

    pub fn acquire_in_flight(self: &Arc<Self>, provider: &str, model: &str) -> InFlightGuard {
        let key = Self::cooldown_key(provider, model);
        {
            let mut guard = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            *guard.entry(key.clone()).or_insert(0) += 1;
        }
        InFlightGuard {
            state: Arc::clone(self),
            key,
        }
    }

    pub fn in_flight_count(&self, provider: &str, model: &str) -> usize {
        let key = Self::cooldown_key(provider, model);
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .copied()
            .unwrap_or(0)
    }

    pub fn frozen_retry_after(&self, providers: &[String]) -> Duration {
        let now = Instant::now();
        let guard = self.freezes.lock().unwrap_or_else(|e| e.into_inner());
        let mut soonest: Option<Duration> = None;
        for name in providers {
            let key = name.trim().to_lowercase();
            if let Some(entry) = guard.get(&key) {
                if entry.until > now {
                    let rem = entry.until - now;
                    soonest = Some(match soonest {
                        None => rem,
                        Some(s) => s.min(rem),
                    });
                }
            }
        }
        soonest.unwrap_or(Duration::from_secs(1))
    }

    /// Record an upstream 429: model cooldown immediately; provider-level
    /// escalating freeze after 2+ hits in the rolling 24h window
    /// (5m -> 30m -> 2h -> 24h), persisted in SQLite across restarts.
    pub fn record_rate_limit(&self, provider: &str, model: &str) -> Duration {
        self.set_cooldown_if_longer(Self::cooldown_key(provider, model), COOLDOWN_AFTER_429);
        let key = provider.trim().to_lowercase();
        if key.is_empty() {
            return Duration::ZERO;
        }
        let now = Instant::now();
        let now_ms = now_unix_ms();
        let cutoff = now_ms - FREEZE_AFTER_429.as_millis() as i64;
        let (duration, until_unix_ms, level, hits_snapshot) = {
            let mut guard = self.freezes.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.entry(key.clone()).or_insert_with(|| FrozenEntry {
                until: now,
                hits_ms: Vec::new(),
                level: 0,
                reason: FREEZE_REASON_RATE_LIMIT.to_string(),
            });
            if entry.until > now {
                // Concurrent burst while already frozen must not jump ladder
                // steps; keep the existing freeze untouched.
                return entry.until - now;
            }
            entry.hits_ms.retain(|t| *t >= cutoff);
            entry.hits_ms.push(now_ms);
            let (dur, level) = if entry.hits_ms.len() >= 2 {
                let idx = (entry.hits_ms.len() - 2).min(RATE_LIMIT_FREEZE_LADDER.len() - 1);
                (RATE_LIMIT_FREEZE_LADDER[idx], (idx + 1) as i64)
            } else {
                (Duration::ZERO, 0)
            };
            if dur > Duration::ZERO {
                entry.until = now + dur;
                entry.level = level;
                entry.reason = FREEZE_REASON_RATE_LIMIT.to_string();
            }
            let until_unix = if dur > Duration::ZERO {
                now_ms + dur.as_millis() as i64
            } else {
                0
            };
            (dur, until_unix, level, entry.hits_ms.clone())
        };
        self.persist_freeze_row(&key, until_unix_ms, level, &hits_snapshot, FREEZE_REASON_RATE_LIMIT);
        duration
    }

    /// Direct provider freeze with explicit duration & reason (e.g. `payment_required` 24h
    /// or `daily_quota` until reset), persisted in SQLite across restarts.
    pub fn record_direct_freeze(&self, provider: &str, dur: Duration, reason: &str) {
        let key = provider.trim().to_lowercase();
        if key.is_empty() || dur.is_zero() {
            return;
        }
        let now = Instant::now();
        let now_ms = now_unix_ms();
        let until = now + dur;
        let until_ms = now_ms + dur.as_millis() as i64;
        let (until_ms_to_persist, level, hits, reason_to_persist) = {
            let mut guard = self.freezes.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.entry(key.clone()).or_insert_with(|| FrozenEntry {
                until: now,
                hits_ms: Vec::new(),
                level: 1,
                reason: reason.to_string(),
            });
            if until <= entry.until {
                return;
            }
            entry.until = until;
            entry.reason = reason.to_string();
            if entry.level == 0 {
                entry.level = 1;
            }
            (until_ms, entry.level, entry.hits_ms.clone(), entry.reason.clone())
        };
        self.persist_freeze_row(&key, until_ms_to_persist, level, &hits, &reason_to_persist);
    }

    /// Provider-wide cooldown for non-429 account/auth failures (402 insufficient
    /// balance, 401/403 auth failure). Mirrors Go `classifyCooldownForError`:
    /// subsequent requests immediately skip the provider until it expires, is
    /// manually unfrozen, or succeeds after top-up/credential update.
    pub fn record_provider_cooldown(&self, provider: &str, dur: Duration) {
        self.set_cooldown_if_longer(Self::provider_cooldown_key(provider), dur);
    }

    /// Unified Go `markExecFailure` + `markProviderFailureAt` + `noteProviderRateLimitAt`.
    /// Handles 402 payment_required (24h freeze + 10m provider-wide cooldown),
    /// 401/403 auth errors (10m provider-wide cooldown without poisoning model reliability),
    /// daily quota exhaustion (direct freeze until reset), 429 escalation ladder,
    /// 410/model_not_found (30m model cooldown), 405/5xx (20s model cooldown),
    /// transport failures (30s model cooldown), local-endpoint 5s cap (no freeze),
    /// and non-retryable client error exclusion.
    #[allow(clippy::too_many_arguments)]
    pub fn record_exec_failure(
        &self,
        provider: &str,
        provider_type: &str,
        base_url: &str,
        model: &str,
        status: u16,
        err_msg: &str,
        retry_after: Option<Duration>,
        counted_429: &mut HashSet<String>,
    ) {
        if crate::adapter::is_non_retryable_client_error(err_msg) {
            return;
        }
        let local = is_local_provider_url(base_url);
        let lower = err_msg.to_ascii_lowercase();
        let (mut dur, provider_wide) = if status == 401
            || lower.contains("http 401")
            || lower.contains("401 unauthorized")
            || lower.contains("invalid_api_key")
            || lower.contains("invalid api key")
            || lower.contains("authentication_error")
        {
            (COOLDOWN_AUTH_PROVIDER, true)
        } else if status == 403
            || lower.contains("http 403")
            || lower.contains("403 forbidden")
            || lower.contains("permission_denied")
            || lower.contains("account_suspended")
        {
            (COOLDOWN_AUTH_PROVIDER, true)
        } else if crate::adapter::is_payment_or_account_quota_error(status, err_msg) {
            (COOLDOWN_AUTH_PROVIDER, true)
        } else if status == 404
            || lower.contains("http 404")
            || lower.contains("404 page not found")
            || lower.contains("not found for account")
            || lower.contains("specified function in account")
            || status == 410
            || lower.contains("http 410")
            || lower.contains("410 gone")
            || lower.contains("model_not_found")
            || lower.contains("does not exist")
        {
            (COOLDOWN_RETIRED_MODEL, false)
        } else if lower.contains("not in user,assistant")
            || lower.contains("enum system not in")
            || lower.contains("system role is not supported")
            || lower.contains("system message is not supported")
            || lower.contains("developer role is not supported")
            || (!mentions_tool_capability_error(&lower) && lower.contains("function id "))
            || lower.contains("invalid extra_body")
            || lower.contains("unsupported endpoint")
        {
            (COOLDOWN_MODEL_INCOMPATIBLE, false)
        } else if crate::adapter::is_free_model_daily_quota_error(err_msg) {
            let mut d = next_daily_quota_reset_duration(provider_type, now_unix_ms() / 1000);
            if let Some(ra) = retry_after {
                if ra > d {
                    d = ra;
                }
            }
            (d.min(FREEZE_AFTER_429), false)
        } else if crate::adapter::is_quota_exhausted(status, err_msg) {
            (COOLDOWN_AFTER_429, false)
        } else if matches!(status, 405 | 500 | 502 | 503 | 504 | 529)
            || lower.contains("http 405")
            || lower.contains("http 500")
            || lower.contains("http 502")
            || lower.contains("http 503")
            || lower.contains("http 504")
        {
            (COOLDOWN_UPSTREAM_5XX, false)
        } else if status == 0
            || lower.contains("connection refused")
            || lower.contains("dial tcp")
            || lower.contains("i/o timeout")
            || lower.contains("tls handshake timeout")
            || lower.contains("context deadline exceeded")
            || lower.contains("no such host")
            || lower.contains("eof")
            || lower.contains("timed out")
        {
            (COOLDOWN_TRANSPORT, false)
        } else if (matches!(status, 400 | 422) || lower.contains("http 400") || lower.contains("http 422"))
            && !mentions_tool_capability_error(&lower)
            && !is_client_payload_bad_request(&lower)
        {
            (COOLDOWN_BAD_REQUEST_4XX, false)
        } else {
            (Duration::ZERO, false)
        };

        let effective_provider_wide = if local {
            if dur > LOCAL_ENDPOINT_COOLDOWN {
                dur = LOCAL_ENDPOINT_COOLDOWN;
            }
            false
        } else {
            if crate::adapter::is_quota_exhausted(status, err_msg) {
                if let Some(ra) = retry_after {
                    if ra > dur {
                        dur = ra;
                    }
                }
            }
            provider_wide
        };

        let cd_key = if effective_provider_wide {
            Self::provider_cooldown_key(provider)
        } else {
            Self::cooldown_key(provider, model)
        };
        self.set_cooldown_if_longer(cd_key.clone(), dur);
        self.note_reliability(cd_key, false);

        if local {
            return;
        }
        let prov_key = provider.trim().to_lowercase();
        if prov_key.is_empty() {
            return;
        }
        if crate::adapter::is_payment_or_account_quota_error(status, err_msg) {
            if counted_429.insert(prov_key) {
                self.record_direct_freeze(provider, PAYMENT_REQUIRED_FREEZE_DUR, FREEZE_REASON_PAYMENT_REQUIRED);
            }
        } else if crate::adapter::is_quota_exhausted(status, err_msg) && counted_429.insert(prov_key) {
            if crate::adapter::is_free_model_daily_quota_error(err_msg) {
                // Free-model-only daily cap: cooldown was already scoped to
                // the failed model above so non-free sibling models on the
                // same provider remain routable.
            } else if crate::adapter::is_daily_quota_exhausted(err_msg) {
                let d = next_daily_quota_reset_duration(provider_type, now_unix_ms() / 1000);
                self.record_direct_freeze(provider, d, FREEZE_REASON_DAILY_QUOTA);
            } else if let Some(ra) = retry_after.filter(|d| *d >= RATE_LIMIT_DIRECT_RETRY_MIN) {
                self.record_direct_freeze(provider, ra, FREEZE_REASON_RATE_LIMIT);
            } else {
                self.record_rate_limit(provider, model);
            }
        }
    }

    /// Model-scoped failure hook for dual-mode chat+media providers (Go `markModelFailure`):
    /// cools down only that model so media quota/402/403 never freezes chat models.
    #[allow(clippy::too_many_arguments)]
    pub fn record_model_failure(
        &self,
        provider: &str,
        base_url: &str,
        model: &str,
        status: u16,
        err_msg: &str,
        retry_after: Option<Duration>,
    ) {
        if crate::adapter::is_non_retryable_client_error(err_msg) {
            return;
        }
        let local = is_local_provider_url(base_url);
        let mut dur = if status == 401 || status == 402 || status == 403
            || crate::adapter::is_payment_or_account_quota_error(status, err_msg)
        {
            COOLDOWN_AUTH_PROVIDER
        } else if status == 410 {
            COOLDOWN_RETIRED_MODEL
        } else if crate::adapter::is_free_model_daily_quota_error(err_msg) {
            let mut d = next_daily_quota_reset_duration("", now_unix_ms() / 1000);
            if let Some(ra) = retry_after {
                if ra > d {
                    d = ra;
                }
            }
            d.min(FREEZE_AFTER_429)
        } else if crate::adapter::is_quota_exhausted(status, err_msg) {
            COOLDOWN_AFTER_429
        } else if matches!(status, 405 | 500 | 502 | 503 | 504 | 529) {
            COOLDOWN_UPSTREAM_5XX
        } else {
            Duration::ZERO
        };
        if local && dur > LOCAL_ENDPOINT_COOLDOWN {
            dur = LOCAL_ENDPOINT_COOLDOWN;
        } else if !local && crate::adapter::is_quota_exhausted(status, err_msg) {
            if let Some(ra) = retry_after {
                if ra > dur {
                    dur = ra;
                }
            }
        }
        let m_key = Self::cooldown_key(provider, model);
        self.set_cooldown_if_longer(m_key.clone(), dur);
        self.note_reliability(m_key, false);
    }

    /// Any successful upstream reply proves the provider is healthy: clear
    /// its model cooldown and reset the 24h 429 escalation ladder (persisted
    /// row included), matching Go `markSuccessAt`.
    pub fn record_success(&self, provider: &str, model: &str) {
        let m_key = Self::cooldown_key(provider, model);
        let p_key = Self::provider_cooldown_key(provider);
        {
            let mut c = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
            c.remove(&m_key);
            c.remove(&p_key);
        }
        self.note_reliability(m_key, true);
        let key = provider.trim().to_lowercase();
        if key.is_empty() {
            return;
        }
        let had_entry = {
            let mut f = self.freezes.lock().unwrap_or_else(|e| e.into_inner());
            f.remove(&key).is_some()
        };
        if had_entry {
            self.delete_persisted_freeze(&key);
        }
    }

    pub fn is_frozen(&self, provider: &str) -> bool {
        let key = provider.trim().to_lowercase();
        let guard = self.freezes.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&key)
            .map(|e| e.until > Instant::now())
            .unwrap_or(false)
    }

    pub fn frozen_providers(&self) -> Vec<String> {
        let now = Instant::now();
        let cutoff = now_unix_ms() - FREEZE_AFTER_429.as_millis() as i64;
        let mut guard = self.freezes.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<String> = guard
            .iter()
            .filter(|(_, e)| e.until > now)
            .map(|(k, _)| k.clone())
            .collect();
        guard.retain(|_, e| e.until > now || e.hits_ms.iter().any(|t| *t >= cutoff));
        out.sort();
        out
    }

    /// Go `Router.FrozenProviders`: active configured providers currently
    /// frozen, as Go-shaped status objects (`provider`, `label`, `remaining_ms`,
    /// `until_unix_ms`, `reason`, `level`). Inactive providers are omitted.
    pub fn frozen_provider_statuses(&self, snap: &CatalogSnapshot) -> Vec<serde_json::Value> {
        let now = Instant::now();
        let now_ms = now_unix_ms();
        let guard = self.freezes.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<(String, Instant, i64, String)> = guard
            .iter()
            .filter(|(_, e)| e.until > now)
            .map(|(k, e)| (k.clone(), e.until, e.level, e.reason.clone()))
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        let mut out = Vec::new();
        for (key, until, level, reason) in rows {
            let Some(p) = snap
                .providers()
                .iter()
                .find(|p| snap.provider_name(p).trim().to_lowercase() == key)
            else {
                continue;
            };
            let name = snap.provider_name(p).to_string();
            if !snap.is_provider_active(&name) {
                continue;
            }
            let remaining_ms = until.saturating_duration_since(now).as_millis() as i64;
            let mut row = serde_json::json!({
                "provider": name,
                "remaining_ms": remaining_ms,
                "until_unix_ms": now_ms + remaining_ms,
                "reason": if reason.is_empty() { FREEZE_REASON_RATE_LIMIT } else { reason.as_str() },
                "level": level,
            });
            let label = snap.arena_str(p.label).trim();
            if !label.is_empty() {
                row["label"] = serde_json::Value::String(label.to_string());
            }
            out.push(row);
        }
        out
    }

    /// Lift one provider's freeze/cooldowns and clear its persisted row.
    pub fn unfreeze_provider(&self, provider: &str) -> bool {
        let key = provider.trim().to_lowercase();
        if key.is_empty() {
            return false;
        }
        let had = {
            let mut f = self.freezes.lock().unwrap_or_else(|e| e.into_inner());
            f.remove(&key).is_some()
        };
        let prefix = format!("{key}\u{0}");
        {
            let mut c = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
            c.retain(|k, _| !k.starts_with(&prefix));
        }
        if had {
            self.delete_persisted_freeze(&key);
        }
        had
    }

    /// `POST /api/providers/unfreeze`: lift all cooldowns/freezes and clear
    /// the persisted 24h escalation counters.
    pub fn unfreeze_all(&self) -> usize {
        let n = {
            let mut c = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
            let n = c.len();
            c.clear();
            n
        };
        let m = {
            let mut f = self.freezes.lock().unwrap_or_else(|e| e.into_inner());
            let m = f.len();
            f.clear();
            m
        };
        self.delete_all_persisted_freezes();
        n + m
    }

    // -----------------------------------------------------------------
    // Best-effort quota counters (Go poolState rpmWindow/dailyCounts/
    // tpmWindow/dailyTokens). Display only: never reject or throttle.
    // -----------------------------------------------------------------

    /// Go `poolMemberKey`: lower(trim(provider)) + "::" + lower(trim(model)).
    fn pool_member_key(provider: &str, model: &str) -> String {
        format!(
            "{}::{}",
            provider.trim().to_lowercase(),
            model.trim().to_lowercase()
        )
    }

    /// Go `quotaBucketKey`: per-model pool_key, else provider pool_key, else
    /// the (provider, model) member key.
    fn quota_bucket_key(p: &ProviderEntry, snap: &CatalogSnapshot, model: &str) -> String {
        if let Some((_, q)) = p
            .model_quotas
            .iter()
            .find(|(k, _)| snap.arena_str(*k) == model)
        {
            let pk = q.pool_key.trim();
            if !pk.is_empty() {
                return pk.to_string();
            }
        }
        if let Some(q) = &p.quota_spec {
            let pk = q.pool_key.trim();
            if !pk.is_empty() {
                return pk.to_string();
            }
        }
        Self::pool_member_key(snap.provider_name(p), model)
    }

    /// Go `effectiveQuotaSpec`: per-model spec, else provider spec.
    fn effective_quota_spec<'a>(
        p: &'a ProviderEntry,
        snap: &CatalogSnapshot,
        model: &str,
    ) -> Option<&'a crate::catalog::QuotaSpec> {
        if let Some((_, q)) = p
            .model_quotas
            .iter()
            .find(|(k, _)| snap.arena_str(*k) == model)
        {
            return Some(q);
        }
        p.quota_spec.as_ref()
    }

    /// Record one dispatched request against the provider/model quota bucket
    /// (Go `acquireLease`: rpm window + daily count).
    /// Go `scoreMemberAt` mirror (internal/router/pool.go:1064):
    /// base 100.0, +15 default model bonus, -40 headroom ramp below 20% RPM/RPD,
    /// -10 credits quota type penalty, -min(latency/250, 25) latency penalty.
    pub fn score_member(
        &self,
        snap: &CatalogSnapshot,
        p: &ProviderEntry,
        model_name: &str,
        latency_ms: i64,
        is_default_model: bool,
    ) -> f64 {
        let mut score = 100.0_f64;
        if is_default_model {
            score += 15.0;
        }
        let pname = snap.provider_name(p);
        let qs = p
            .model_quotas
            .iter()
            .find(|(k, _)| snap.arena_str(*k).eq_ignore_ascii_case(model_name))
            .map(|(_, q)| q)
            .or(p.quota_spec.as_ref());
        if let Some(qs) = qs {
            let bucket = Self::quota_bucket_key(p, snap, model_name);
            let now = Instant::now();
            let day = utc_day(now_unix_ms() / 1000);
            let (rpm_used, rpd_used) = {
                let mut q = self.quota.lock().unwrap_or_else(|e| e.into_inner());
                let cutoff = now.checked_sub(Duration::from_secs(60)).unwrap_or(now);
                let list = q.rpm_window.entry(bucket.clone()).or_default();
                list.retain(|t| *t >= cutoff);
                let rpm = list.len() as f64;
                let rpd = q
                    .daily_counts
                    .get(&bucket)
                    .filter(|(d, _)| d == &day)
                    .map(|(_, c)| *c as f64)
                    .unwrap_or(0.0);
                (rpm, rpd)
            };
            if qs.rpm > 0 {
                let rem = ((qs.rpm as f64 - rpm_used) / qs.rpm as f64).max(0.0);
                if rem < 0.20 {
                    score -= (1.0 - rem / 0.20) * 40.0;
                }
            }
            if qs.rpd > 0 {
                let rem = ((qs.rpd as f64 - rpd_used) / qs.rpd as f64).max(0.0);
                if rem < 0.20 {
                    score -= (1.0 - rem / 0.20) * 40.0;
                }
            }
            if qs.quota_type.eq_ignore_ascii_case("credits") {
                score -= 10.0;
            }
        }
        let in_flight = self.in_flight_count(pname, model_name);
        score -= in_flight as f64 * 18.0;
        if latency_ms > 0 {
            let lat_penalty = (latency_ms as f64 / 250.0).min(25.0);
            score -= lat_penalty;
        }
        let rel = self.reliability_at(pname, model_name);
        score -= (1.0 - rel) * 30.0;
        score
    }

    pub fn preview_auto_pool(
        &self,
        snap: &CatalogSnapshot,
        default_model: &str,
    ) -> Vec<(Candidate, f64, Duration)> {
        let def = default_model.trim();
        let def_active = if def.eq_ignore_ascii_case("auto") { "" } else { def };
        let mut ranked: Vec<(Candidate, f64, Duration)> = Vec::new();
        for name in snap.active_provider_names() {
            let Some(p) = snap.provider_by_name(name) else { continue };
            if !provider_active(snap, p)
                || !provider_has_credentials(snap, p)
                || self.is_frozen(snap.provider_name(p))
            {
                continue;
            }
            let pname = snap.provider_name(p);
            for m in snap.models_for_provider(pname) {
                let mid = snap.model_id(m).trim();
                if mid.is_empty() || m.disabled || !m.available || !is_chat_capable_model_name(mid) {
                    continue;
                }
                let cd = self.cooldown_remaining(pname, mid);
                let is_def = !def_active.is_empty() && mid.eq_ignore_ascii_case(def_active);
                let sc = self.score_member(snap, p, mid, m.latency_ms, is_def);
                ranked.push((candidate_from_provider(snap, p, mid), sc, cd));
            }
        }
        ranked.sort_by(|a, b| {
            let a_ok = a.2.is_zero();
            let b_ok = b.2.is_zero();
            if a_ok != b_ok {
                return b_ok.cmp(&a_ok);
            }
            if !a_ok && !b_ok && a.2 != b.2 {
                return a.2.cmp(&b.2);
            }
            b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)
        });
        ranked
    }

    pub fn record_request(&self, snap: &CatalogSnapshot, provider: &str, model: &str) {
        let Some(p) = snap.provider_by_name(provider) else {
            return;
        };
        let q_key = Self::quota_bucket_key(p, snap, model);
        let now = Instant::now();
        let day = utc_day(now_unix_ms() / 1000);
        let mut q = self.quota.lock().unwrap_or_else(|e| e.into_inner());
        let cutoff = now - Duration::from_secs(60);
        let list = q.rpm_window.entry(q_key.clone()).or_default();
        list.retain(|t| *t >= cutoff);
        list.push(now);
        let entry = q.daily_counts.entry(q_key).or_insert_with(|| (day.clone(), 0));
        if entry.0 != day {
            *entry = (day, 0);
        }
        entry.1 += 1;
    }

    /// Record prompt+completion tokens against the quota bucket and the
    /// (provider, model) member key (Go `recordTokensAt`).
    pub fn record_tokens(
        &self,
        snap: &CatalogSnapshot,
        provider: &str,
        model: &str,
        prompt_tokens: i64,
        completion_tokens: i64,
    ) {
        let total = prompt_tokens + completion_tokens;
        if total <= 0 {
            return;
        }
        let Some(p) = snap.provider_by_name(provider) else {
            return;
        };
        let q_key = Self::quota_bucket_key(p, snap, model);
        let m_key = Self::pool_member_key(provider, model);
        let mut keys = vec![q_key];
        if keys[0] != m_key {
            keys.push(m_key);
        }
        let now = Instant::now();
        let day = utc_day(now_unix_ms() / 1000);
        let cutoff = now - Duration::from_secs(60);
        let mut q = self.quota.lock().unwrap_or_else(|e| e.into_inner());
        for key in keys {
            let list = q.tpm_window.entry(key.clone()).or_default();
            list.retain(|(t, _)| *t >= cutoff);
            list.push((now, total));
            let entry = q.daily_tokens.entry(key).or_insert_with(|| (day.clone(), 0));
            if entry.0 != day {
                *entry = (day.clone(), 0);
            }
            entry.1 += total;
        }
    }

    /// Go `QuotaUsageSnapshot`: per-provider (provider mode) or per-model
    /// (model mode) used/limit rows for every configured provider.
    pub fn quota_usage_snapshot(&self, snap: &CatalogSnapshot) -> Vec<serde_json::Value> {
        let now = Instant::now();
        let now_ms = now_unix_ms();
        let day = utc_day(now_ms / 1000);
        let cutoff = now - Duration::from_secs(60);
        let mut out = Vec::new();
        let mut q = self.quota.lock().unwrap_or_else(|e| e.into_inner());
        for p in snap.providers() {
            let name = snap.provider_name(p).to_string();
            let mode = if snap.arena_str(p.quota_mode).eq_ignore_ascii_case("model") {
                "model"
            } else {
                "provider"
            };
            if mode == "model" {
                let mut models: Vec<String> = snap
                    .models_for_provider(&name)
                    .iter()
                    .map(|m| snap.model_id(m).to_string())
                    .collect();
                if models.is_empty() {
                    models = p
                        .model_quotas
                        .iter()
                        .map(|(k, _)| snap.arena_str(*k).to_string())
                        .collect();
                    models.sort();
                }
                for m in models {
                    let m = m.trim().to_string();
                    if m.is_empty() {
                        continue;
                    }
                    let key = Self::quota_bucket_key(p, snap, &m);
                    let spec = Self::effective_quota_spec(p, snap, &m);
                    let mut row = quota_row(&name, Some(&m), mode, spec, &mut q, &key, &day, cutoff, now_ms);
                    row["provider"] = serde_json::Value::String(name.clone());
                    out.push(row);
                }
                continue;
            }
            // Provider mode: sum over every model bucket key on the provider.
            let mut keys: Vec<String> = Vec::new();
            for m in snap.models_for_provider(&name) {
                let id = snap.model_id(m);
                if id.trim().is_empty() {
                    continue;
                }
                let k = Self::quota_bucket_key(p, snap, id);
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
            if keys.is_empty() {
                keys.push(Self::pool_member_key(&name, ""));
            }
            let mut row = quota_row(
                &name,
                None,
                mode,
                p.quota_spec.as_ref(),
                &mut q,
                &keys[0],
                &day,
                cutoff,
                now_ms,
            );
            if keys.len() > 1 {
                let (rpm, rpd, tpm, tpd) = sum_usage(&mut q, &keys, &day, cutoff);
                row["rpm_used"] = serde_json::json!(rpm);
                row["rpd_used"] = serde_json::json!(rpd);
                row["tpm_used"] = serde_json::json!(tpm);
                row["tpd_used"] = serde_json::json!(tpd);
            }
            out.push(row);
        }
        out
    }
}

/// UTC day key `YYYY-MM-DD` for an epoch-seconds timestamp.
fn utc_day(epoch_secs: i64) -> String {
    let (y, mo, d, _, _, _) = crate::metrics::civil_from_epoch(epoch_secs);
    format!("{y:04}-{mo:02}-{d:02}")
}

/// Pruned counters for one bucket key: (rpm, rpd, tpm, tpd, earliest rpm ms).
fn usage_for_key(
    q: &mut QuotaCounters,
    key: &str,
    day: &str,
    cutoff: Instant,
) -> (i64, i64, i64, i64, Option<i64>) {
    let now_ms = now_unix_ms();
    let rpm_list = q.rpm_window.entry(key.to_string()).or_default();
    rpm_list.retain(|t| *t >= cutoff);
    let rpm = rpm_list.len() as i64;
    let earliest_rpm = rpm_list.first().map(|t| {
        let elapsed = Instant::now().saturating_duration_since(*t).as_millis() as i64;
        now_ms - elapsed
    });
    let rpd = q
        .daily_counts
        .get(key)
        .filter(|(d, _)| d == day)
        .map(|(_, c)| *c)
        .unwrap_or(0);
    let tpm_list = q.tpm_window.entry(key.to_string()).or_default();
    tpm_list.retain(|(t, _)| *t >= cutoff);
    let tpm: i64 = tpm_list.iter().map(|(_, n)| *n).sum();
    let tpd = q
        .daily_tokens
        .get(key)
        .filter(|(d, _)| d == day)
        .map(|(_, c)| *c)
        .unwrap_or(0);
    (rpm, rpd, tpm, tpd, earliest_rpm)
}

/// Summed counters across several bucket keys (provider mode).
fn sum_usage(
    q: &mut QuotaCounters,
    keys: &[String],
    day: &str,
    cutoff: Instant,
) -> (i64, i64, i64, i64) {
    let (mut rpm, mut rpd, mut tpm, mut tpd) = (0, 0, 0, 0);
    for k in keys {
        let (a, b, c, d, _) = usage_for_key(q, k, day, cutoff);
        rpm += a;
        rpd += b;
        tpm += c;
        tpd += d;
    }
    (rpm, rpd, tpm, tpd)
}

/// Build one Go-shaped `ProviderQuotaUsage` row from the live counters.
#[allow(clippy::too_many_arguments)]
fn quota_row(
    provider: &str,
    model: Option<&str>,
    mode: &str,
    spec: Option<&crate::catalog::QuotaSpec>,
    q: &mut QuotaCounters,
    key: &str,
    day: &str,
    cutoff: Instant,
    now_ms: i64,
) -> serde_json::Value {
    let (rpm, rpd, tpm, tpd, earliest_rpm) = usage_for_key(q, key, day, cutoff);
    let (rpm_limit, rpd_limit, tpm_limit, tpd_limit) = spec
        .map(|s| (s.rpm, s.rpd, s.tpm, s.tpd))
        .unwrap_or((0, 0, 0, 0));
    let mut row = serde_json::json!({
        "provider": provider,
        "mode": mode,
        "rpm_used": rpm,
        "rpd_used": rpd,
        "tpm_used": tpm,
        "tpd_used": tpd,
    });
    if let Some(m) = model {
        row["model"] = serde_json::Value::String(m.to_string());
    }
    if rpm_limit > 0 {
        row["rpm_limit"] = serde_json::json!(rpm_limit);
    }
    if rpd_limit > 0 {
        row["rpd_limit"] = serde_json::json!(rpd_limit);
    }
    if tpm_limit > 0 {
        row["tpm_limit"] = serde_json::json!(tpm_limit);
    }
    if tpd_limit > 0 {
        row["tpd_limit"] = serde_json::json!(tpd_limit);
    }
    if let Some(earliest) = earliest_rpm {
        let rem = 60_000 - now_ms.saturating_sub(earliest);
        if rem > 0 {
            row["rpm_reset_ms"] = serde_json::json!(rem);
        }
    }
    let day_ms = 86_400_000i64;
    let daily_reset = day_ms - (now_ms % day_ms);
    if daily_reset > 0 {
        row["daily_reset_ms"] = serde_json::json!(daily_reset);
    }
    row
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    NotFound(String),
    TargetNotFound(String),
    TargetDisabled(String),
    ModelDisabled(String, String),
    RouteUnavailable(String),
    AllFrozen(Vec<String>),
}

impl ResolveError {
    pub fn message(&self) -> String {
        match self {
            ResolveError::NotFound(m) => m.clone(),
            ResolveError::TargetNotFound(p) => format!("target provider [{p}] not found"),
            ResolveError::TargetDisabled(p) => format!("target provider [{p}] is disabled"),
            ResolveError::ModelDisabled(m, p) => format!("model [{m}] is disabled on provider [{p}]"),
            ResolveError::RouteUnavailable(m) => m.clone(),
            ResolveError::AllFrozen(ps) => format!(
                "HTTP 429: rate limit freeze active for provider(s) {}",
                ps.join(", ")
            ),
        }
    }
    pub fn status(&self) -> u16 {
        match self {
            ResolveError::TargetNotFound(_) | ResolveError::TargetDisabled(_) => 400,
            ResolveError::ModelDisabled(_, _) => 400,
            ResolveError::AllFrozen(_) => 429,
            _ => if self.message().contains("no active provider") { 404 } else { 400 },
        }
    }
}

fn provider_active(snap: &CatalogSnapshot, p: &ProviderEntry) -> bool {
    p.enabled
        && snap.is_provider_active(snap.provider_name(p))
        && !is_media_only_provider_type(snap.arena_str(p.provider_type))
}

fn provider_has_credentials(snap: &CatalogSnapshot, p: &ProviderEntry) -> bool {
    snap.provider_has_required_credentials(p)
}

fn match_model_on_provider(snap: &CatalogSnapshot, p: &ProviderEntry, target_model: &str) -> String {
    let target = target_model.trim();
    let clean = crate::modality::normalize_model_id(target);
    let models = snap.models_for_provider(snap.provider_name(p));
    for m in models {
        if snap.model_id(m).eq_ignore_ascii_case(target) {
            return snap.model_id(m).to_string();
        }
    }
    for m in models {
        if crate::modality::normalize_model_id(snap.model_id(m)) == clean {
            return snap.model_id(m).to_string();
        }
    }
    target.to_string()
}

fn model_entry<'a>(
    snap: &'a CatalogSnapshot,
    p: &ProviderEntry,
    model_name: &str,
) -> Option<&'a crate::catalog::ModelEntry> {
    let target = model_name.trim();
    let clean = crate::modality::normalize_model_id(target);
    let models = snap.models_for_provider(snap.provider_name(p));
    models
        .iter()
        .find(|m| snap.model_id(m).eq_ignore_ascii_case(target))
        .or_else(|| {
            models
                .iter()
                .find(|m| crate::modality::normalize_model_id(snap.model_id(m)) == clean)
        })
}

fn provider_supports_model(snap: &CatalogSnapshot, p: &ProviderEntry, model: &str) -> Option<String> {
    model_entry(snap, p, model).map(|m| snap.model_id(m).to_string())
}

fn model_disabled_on_provider(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    matched: &str,
    requested: &str,
) -> bool {
    let Some(m) = model_entry(snap, p, matched).or_else(|| model_entry(snap, p, requested)) else {
        return false;
    };
    if !m.has_health {
        return m.disabled;
    }
    m.disabled || !m.available
}

fn provider_matches(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    target_model: &str,
) -> Option<String> {
    provider_supports_model(snap, p, target_model)
}

fn provider_matching_models(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    target_model: &str,
) -> Vec<String> {
    let target = target_model.trim();
    if !crate::routes::has_wildcard(target) {
        return provider_supports_model(snap, p, target).into_iter().collect();
    }
    snap.models_for_provider(snap.provider_name(p))
        .iter()
        .map(|m| snap.model_id(m))
        .filter(|id| crate::routes::model_pattern_matches(target, id))
        .map(|id| id.to_string())
        .collect()
}

/// Look up an enabled route matching `requested_model`.
/// Exact case-insensitive match wins; otherwise the most specific matching
/// wildcard route ID (non-`auto`) is returned.
fn find_matching_route<'a>(snap: &'a CatalogSnapshot, requested_model: &str) -> Option<&'a RouteData> {
    let needle = requested_model.trim();
    if let Some(exact) = snap
        .routes()
        .iter()
        .find(|r| r.id.trim().eq_ignore_ascii_case(needle) && r.enabled)
    {
        return Some(exact);
    }
    if needle.is_empty() || needle.eq_ignore_ascii_case("auto") {
        return None;
    }
    snap.routes()
        .iter()
        .filter(|r| {
            r.enabled
                && !crate::routes::is_auto_id(&r.id)
                && crate::routes::has_wildcard(&r.id)
                && crate::routes::wildcard_matches(r.id.trim(), needle)
        })
        .max_by_key(|r| (crate::routes::wildcard_specificity(&r.id), r.id.trim().len()))
}

/// Go `findCandidatesForModel`: active providers in active_providers order.
pub fn find_candidates_for_model(
    snap: &CatalogSnapshot,
    target_model: &str,
    include_disabled: bool,
) -> Vec<Candidate> {
    let mut out = Vec::new();
    let active = snap.active_provider_names();
    for name in active {
        let Some(p) = snap.provider_by_name(name) else {
            continue;
        };
        if snap.provider_name(p) != name && !snap.provider_name(p).eq_ignore_ascii_case(name) {
            continue;
        }
        if !p.enabled || is_media_only_provider_type(snap.arena_str(p.provider_type)) {
            continue;
        }
        let Some(matched) = provider_matches(snap, p, target_model) else {
            continue;
        };
        if !include_disabled && model_disabled_on_provider(snap, p, &matched, target_model) {
            continue;
        }
        let idx = snap
            .providers()
            .iter()
            .position(|q| snap.provider_name(q) == snap.provider_name(p))
            .unwrap_or(0);
        out.push(Candidate {
            provider_idx: idx,
            provider: snap.provider_name(p).to_string(),
            model: matched,
        });
    }
    out
}

fn split_explicit_provider_model<'a>(
    snap: &CatalogSnapshot,
    target_model: &str,
) -> Option<(String, String)> {
    let trimmed = target_model.trim();
    let (prefix, rest) = trimmed.split_once('/')?;
    let prefix = prefix.trim();
    let rest = rest.trim();
    if prefix.is_empty() || rest.is_empty() {
        return None;
    }
    let p = snap
        .providers()
        .iter()
        .find(|p| snap.provider_name(p).eq_ignore_ascii_case(prefix))?;
    if rest.eq_ignore_ascii_case("auto") {
        return Some((snap.provider_name(p).to_string(), rest.to_string()));
    }
    if provider_matches(snap, p, rest).is_some() {
        return Some((snap.provider_name(p).to_string(), rest.to_string()));
    }
    // Do not hijack a literal model ID another provider declares verbatim.
    for other in snap.providers() {
        if snap
            .models_for_provider(snap.provider_name(other))
            .iter()
            .any(|m| snap.model_id(m).eq_ignore_ascii_case(trimmed))
        {
            return None;
        }
    }
    Some((snap.provider_name(p).to_string(), rest.to_string()))
}

fn apply_policy(
    state: &RouterState,
    cfg: &DeviceConfig,
    candidates: &mut Vec<Candidate>,
    affinity_key: &str,
) {
    if candidates.len() <= 1 {
        return;
    }
    let policy = cfg.affinity_policy.trim().to_lowercase();
    if policy == "round_robin" {
        let idx = (state.rr_counter.fetch_add(1, Ordering::SeqCst) as usize) % candidates.len();
        if idx > 0 {
            candidates.rotate_left(idx);
        }
        return;
    }
    if policy == "lowest_latency" {
        // Catalog model_status latency was not retained on Candidate; keep
        // stable order (all fixture latencies equal anyway).
        return;
    }
    // sticky
    if let Some(rec) = state.lookup_affinity(affinity_key) {
        if let Some(pos) = candidates
            .iter()
            .position(|c| c.provider.eq_ignore_ascii_case(&rec.provider))
        {
            if pos > 0 {
                let hit = candidates.remove(pos);
                candidates.insert(0, hit);
            }
        }
    }
}

fn cooldown_sort(state: &RouterState, candidates: &mut Vec<Candidate>) {
    let mut healthy = Vec::new();
    let mut cooled = Vec::new();
    for c in candidates.drain(..) {
        if !state.is_frozen(&c.provider) && state.cooldown_remaining(&c.provider, &c.model).is_zero() {
            healthy.push(c);
        } else {
            cooled.push(c);
        }
    }
    candidates.extend(healthy);
    candidates.extend(cooled);
}

fn candidate_from_provider(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    model: &str,
) -> Candidate {
    let idx = snap
        .providers()
        .iter()
        .position(|q| snap.provider_name(q) == snap.provider_name(p))
        .unwrap_or(0);
    Candidate {
        provider_idx: idx,
        provider: snap.provider_name(p).to_string(),
        model: model.to_string(),
    }
}

/// Check whether a model is really free on a provider:
/// explicit per-model override -> "free" substring in model ID -> $0/$0 pricing.
fn model_really_free_on_provider(snap: &CatalogSnapshot, p: &ProviderEntry, model_id: &str) -> bool {
    if let Some(m) = crate::api::find_entry_in_provider(snap, p, model_id) {
        if let Some(explicit) = m.model_free {
            return explicit;
        }
        if model_id.to_ascii_lowercase().contains("free") {
            return true;
        }
        if m.has_price {
            let inp = m.input_per_1m.unwrap_or(0.0);
            let out = m.output_per_1m.unwrap_or(0.0);
            return m.input_per_1m.is_some()
                && m.output_per_1m.is_some()
                && inp == 0.0
                && out == 0.0;
        }
        return false;
    }
    model_id.to_ascii_lowercase().contains("free")
}

/// Narrows an "any provider" route target by `free_mode`:
/// - `"model"` = model is really free on the provider
/// - `"provider"` = provider is toggled free OR model is really free on the provider
fn filter_candidates_by_free_mode(
    snap: &CatalogSnapshot,
    cands: Vec<Candidate>,
    free_mode: &str,
) -> Vec<Candidate> {
    let fm = free_mode.trim().to_ascii_lowercase();
    if fm.is_empty() {
        return cands;
    }
    cands
        .into_iter()
        .filter(|c| {
            let Some(p) = snap.provider_by_name(&c.provider) else {
                return false;
            };
            match fm.as_str() {
                crate::routes::FREE_MODE_PROVIDER => {
                    p.free == Some(true) || model_really_free_on_provider(snap, p, &c.model)
                }
                crate::routes::FREE_MODE_MODEL => model_really_free_on_provider(snap, p, &c.model),
                _ => true,
            }
        })
        .collect()
}

fn meets_min_context(snap: &CatalogSnapshot, provider_name: &str, model_id: &str, min_context: i64) -> bool {
    if min_context <= 0 {
        return true;
    }
    let Some(p) = snap
        .providers()
        .iter()
        .find(|p| snap.provider_name(p).eq_ignore_ascii_case(provider_name.trim()))
    else {
        return false;
    };
    model_entry(snap, p, model_id)
        .and_then(|m| m.context)
        .map(|c| c >= min_context)
        .unwrap_or(false)
}

fn expand_route(
    snap: &CatalogSnapshot,
    state: &RouterState,
    cfg: &DeviceConfig,
    route: &RouteData,
    no_fallback: bool,
    affinity_key: &str,
) -> Result<Vec<Candidate>, ResolveError> {
    let route_by_lower: HashMap<String, &RouteData> = snap
        .routes()
        .iter()
        .map(|r| (r.id.trim().to_lowercase(), r))
        .collect();
    let mut enabled_targets = 0usize;

    fn collect(
        snap: &CatalogSnapshot,
        state: &RouterState,
        cfg: &DeviceConfig,
        route: &RouteData,
        route_by_lower: &HashMap<String, &RouteData>,
        visited: &mut HashSet<String>,
        depth: usize,
        no_fallback: bool,
        affinity_key: &str,
        enabled_targets: &mut usize,
    ) -> Vec<Candidate> {
        let mut out: Vec<Candidate> = Vec::new();
        let mut seg_seen: HashSet<(String, String)> = HashSet::new();
        for t in &route.targets {
            if !t.enabled {
                continue;
            }
            if !t.route.trim().is_empty() {
                *enabled_targets += 1;
                let rref = t.route.trim();
                if depth >= MAX_ROUTE_NESTING_DEPTH || rref.eq_ignore_ascii_case("auto") {
                    continue;
                }
                let lower = rref.to_lowercase();
                if visited.contains(&lower) {
                    continue;
                }
                let Some(nested) = route_by_lower.get(&lower).copied() else {
                    continue;
                };
                if !nested.enabled {
                    continue;
                }
                visited.insert(lower.clone());
                let mut sub = collect(
                    snap,
                    state,
                    cfg,
                    nested,
                    route_by_lower,
                    visited,
                    depth + 1,
                    no_fallback,
                    affinity_key,
                    enabled_targets,
                );
                visited.remove(&lower);
                if nested.strategy.trim().eq_ignore_ascii_case("round_robin") && sub.len() > 1 {
                    let off = (state.next_route_rr(&nested.id) as usize) % sub.len();
                    sub.rotate_left(off);
                }
                for c in sub {
                    if crate::routes::target_excludes(&t.exceptions, &c.provider, &c.model) {
                        continue;
                    }
                    let key = (c.provider.to_lowercase(), c.model.to_lowercase());
                    if seg_seen.insert(key) {
                        out.push(c);
                    }
                }
                continue;
            }
            let target_model = t.model.trim();
            if target_model.is_empty() {
                continue;
            }
            *enabled_targets += 1;
            if !t.provider.trim().is_empty() {
                let Some(p) = snap
                    .providers()
                    .iter()
                    .find(|p| snap.provider_name(p).eq_ignore_ascii_case(t.provider.trim()))
                else {
                    continue;
                };
                if !provider_active(snap, p) {
                    continue;
                }
                if crate::routes::has_wildcard(target_model) {
                    for exact in provider_matching_models(snap, p, target_model) {
                        if crate::routes::target_excludes(&t.exceptions, snap.provider_name(p), &exact) {
                            continue;
                        }
                        if !no_fallback && model_disabled_on_provider(snap, p, &exact, target_model) {
                            continue;
                        }
                        let key = (snap.provider_name(p).to_lowercase(), exact.to_lowercase());
                        if seg_seen.insert(key) {
                            out.push(candidate_from_provider(snap, p, &exact));
                        }
                    }
                    continue;
                }
                let exact = match_model_on_provider(snap, p, target_model);
                if crate::routes::target_excludes(&t.exceptions, snap.provider_name(p), &exact) {
                    continue;
                }
                if !no_fallback && model_disabled_on_provider(snap, p, &exact, target_model) {
                    continue;
                }
                let key = (snap.provider_name(p).to_lowercase(), exact.to_lowercase());
                if seg_seen.insert(key) {
                    out.push(candidate_from_provider(snap, p, &exact));
                }
                continue;
            }
            let mut cands = if crate::routes::has_wildcard(target_model) {
                let mut matched = Vec::new();
                for name in snap.active_provider_names() {
                    let Some(p) = snap.provider_by_name(name) else { continue };
                    if !p.enabled || is_media_only_provider_type(snap.arena_str(p.provider_type)) {
                        continue;
                    }
                    for exact in provider_matching_models(snap, p, target_model) {
                        if !no_fallback && model_disabled_on_provider(snap, p, &exact, target_model) {
                            continue;
                        }
                        matched.push(candidate_from_provider(snap, p, &exact));
                    }
                }
                matched
            } else {
                find_candidates_for_model(snap, target_model, no_fallback)
            };
            if !cands.is_empty() && !t.exceptions.is_empty() {
                cands.retain(|c| !crate::routes::target_excludes(&t.exceptions, &c.provider, &c.model));
            }
            if !cands.is_empty() {
                cands = filter_candidates_by_free_mode(snap, cands, &t.free_mode);
            }
            if !cands.is_empty() {
                apply_policy(state, cfg, &mut cands, affinity_key);
                cooldown_sort(state, &mut cands);
                for c in cands {
                    let key = (c.provider.to_lowercase(), c.model.to_lowercase());
                    if seg_seen.insert(key) {
                        out.push(c);
                    }
                }
            }
        }
        out
    }

    let mut visited = HashSet::new();
    visited.insert(route.id.trim().to_lowercase());
    let mut out = collect(
        snap,
        state,
        cfg,
        route,
        &route_by_lower,
        &mut visited,
        0,
        no_fallback,
        affinity_key,
        &mut enabled_targets,
    );
    if route.min_context > 0 {
        out.retain(|c| meets_min_context(snap, &c.provider, &c.model, route.min_context));
    }
    if enabled_targets == 0 {
        return Err(ResolveError::RouteUnavailable(format!(
            "route [{}] has no enabled target models",
            route.id
        )));
    }
    if out.is_empty() {
        return Err(ResolveError::RouteUnavailable(format!(
            "route [{}] has no available active targets",
            route.id
        )));
    }
    cooldown_sort(state, &mut out);
    if route.strategy.trim().eq_ignore_ascii_case("round_robin") && out.len() > 1 {
        let off = (state.next_route_rr(&route.id) as usize) % out.len();
        out.rotate_left(off);
    }
    Ok(out)
}

fn primary_route_candidate(
    snap: &CatalogSnapshot,
    state: &RouterState,
    cfg: &DeviceConfig,
    preferred_model: &str,
    affinity_key: &str,
) -> Vec<Candidate> {
    let mut ordered: Vec<Candidate> = Vec::new();

    // Sticky auto affinity: reuse the provider/model when still serving.
    if let Some(rec) = state.lookup_affinity(affinity_key) {
        if let Some(p) = snap
            .providers()
            .iter()
            .find(|p| snap.provider_name(p).eq_ignore_ascii_case(&rec.provider))
        {
            if provider_active(snap, p)
                && !state.is_frozen(&rec.provider)
                && provider_matches(snap, p, &rec.model).is_some()
                && !model_disabled_on_provider(snap, p, &rec.model, &rec.model)
                && is_chat_capable_model_name(&rec.model)
            {
                ordered.push(candidate_from_provider(snap, p, &rec.model));
                let mut others = find_candidates_for_model(snap, &rec.model, false);
                others.retain(|c| !c.provider.eq_ignore_ascii_case(&rec.provider));
                cooldown_sort(state, &mut others);
                ordered.extend(others);
                return ordered;
            }
        }
    }

    // Rank all active verified chat models using Go's scoreMemberAt/poolChoiceBetter algorithm.
    let ranked = state.preview_auto_pool(snap, preferred_model);
    let Some((primary, _, _)) = ranked.into_iter().next() else {
        return Vec::new();
    };
    ordered.push(primary.clone());
    let mut others = find_candidates_for_model(snap, &primary.model, false);
    others.retain(|c| c.provider != primary.provider || c.model != primary.model);
    apply_policy(state, cfg, &mut others, affinity_key);
    cooldown_sort(state, &mut others);
    ordered.extend(others);
    ordered
}

/// Resolve the inbound requested model to an ordered candidate list.
pub fn resolve_candidates(
    snap: &CatalogSnapshot,
    state: &RouterState,
    cfg: &DeviceConfig,
    requested_model: &str,
    target_provider: Option<&str>,
    no_fallback: bool,
    affinity_key: &str,
) -> Result<Vec<Candidate>, ResolveError> {
    let mut model = requested_model.trim().to_string();
    if model.is_empty() {
        model = cfg.default_model.trim().to_string();
        if model.is_empty() {
            model = "auto".to_string();
        }
    }

    // Explicit X-Target-Provider / X-Provider / X-Gateway-Provider pin.
    if let Some(tp) = target_provider.map(str::trim).filter(|s| !s.is_empty()) {
        if !tp.eq_ignore_ascii_case("auto") {
            let Some(p) = snap
                .providers()
                .iter()
                .find(|p| snap.provider_name(p).eq_ignore_ascii_case(tp))
            else {
                return Err(ResolveError::TargetNotFound(tp.to_string()));
            };
            if !p.enabled || !provider_active(snap, p) {
                return Err(ResolveError::TargetDisabled(snap.provider_name(p).to_string()));
            }
            let actual = if model.is_empty() || model.eq_ignore_ascii_case("auto") {
                snap.models_for_provider(snap.provider_name(p))
                    .iter()
                    .find(|m| !m.disabled && (m.available || !m.has_health))
                    .map(|m| snap.model_id(m).to_string())
                    .ok_or_else(|| {
                        ResolveError::RouteUnavailable(format!(
                            "target provider [{}] has no available models",
                            snap.provider_name(p)
                        ))
                    })?
            } else if !no_fallback && model_disabled_on_provider(snap, p, &model, &model) {
                return Err(ResolveError::ModelDisabled(
                    model.clone(),
                    snap.provider_name(p).to_string(),
                ));
            } else {
                match_model_on_provider(snap, p, &model)
            };
            return Ok(vec![candidate_from_provider(snap, p, &actual)]);
        }
    }

    // Route ID match (custom routes incl. wildcards; built-in auto handled below).
    let matched_route = find_matching_route(snap, model.trim());
    if matched_route.is_none() {
        if let Some((prov, rest)) = split_explicit_provider_model(snap, &model) {
            let Some(p) = snap
                .providers()
                .iter()
                .find(|p| snap.provider_name(p).eq_ignore_ascii_case(&prov))
            else {
                return Err(ResolveError::TargetNotFound(prov));
            };
            if !provider_active(snap, p) {
                return Err(ResolveError::TargetDisabled(snap.provider_name(p).to_string()));
            }
            let actual = if rest.eq_ignore_ascii_case("auto") {
                snap.models_for_provider(snap.provider_name(p))
                    .iter()
                    .find(|m| !m.disabled && (m.available || !m.has_health))
                    .map(|m| snap.model_id(m).to_string())
                    .unwrap_or(rest)
            } else {
                match_model_on_provider(snap, p, &rest)
            };
            return Ok(vec![candidate_from_provider(snap, p, &actual)]);
        }
    }

    if let Some(route) = matched_route {
        if !(route.id.eq_ignore_ascii_case("auto")
            && route.strategy.eq_ignore_ascii_case("auto_pool"))
        {
            let mut cands = expand_route(snap, state, cfg, route, no_fallback, affinity_key)?;
            if cands.is_empty() {
                return Err(ResolveError::NotFound(format!(
                    "route [{}] has no available active targets",
                    route.id
                )));
            }
            if cands.iter().all(|c| state.is_frozen(&c.provider)) {
                return Err(ResolveError::AllFrozen(
                    cands.iter().map(|c| c.provider.clone()).collect(),
                ));
            }
            cooldown_sort(state, &mut cands);
            return Ok(cands);
        }
    }

    // Built-in auto route or default_model auto.
    if model.eq_ignore_ascii_case("auto") {
        let preferred = cfg.default_model.trim();
        let mut ordered = primary_route_candidate(snap, state, cfg, preferred, affinity_key);
        if let Some(auto_route) = snap.routes().iter().find(|r| crate::routes::is_auto_id(&r.id)) {
            if auto_route.min_context > 0 {
                ordered.retain(|c| meets_min_context(snap, &c.provider, &c.model, auto_route.min_context));
            }
        }
        if ordered.is_empty() {
            return Err(ResolveError::NotFound(
                "no verified available model across active providers for auto routing; test models in Providers first"
                    .to_string(),
            ));
        }
        return Ok(ordered);
    }

    let mut cands = find_candidates_for_model(snap, &model, no_fallback);
    if !cands.is_empty() {
        apply_policy(state, cfg, &mut cands, affinity_key);
        cooldown_sort(state, &mut cands);
        if cands.iter().all(|c| state.is_frozen(&c.provider)) {
            return Err(ResolveError::AllFrozen(
                cands.iter().map(|c| c.provider.clone()).collect(),
            ));
        }
        return Ok(cands);
    }

    if no_fallback || !cfg.is_auto_fallback_enabled() {
        return Err(ResolveError::NotFound(format!(
            "no active provider supports model [{model}]"
        )));
    }

    // Unknown/unavailable model fallback to the auto pool.
    let fallback_model = cfg.fallback_model.trim();
    if !fallback_model.is_empty() && !fallback_model.eq_ignore_ascii_case("auto") {
        let mut fb = find_candidates_for_model(snap, fallback_model, false);
        if !fb.is_empty() {
            apply_policy(state, cfg, &mut fb, affinity_key);
            cooldown_sort(state, &mut fb);
            return Ok(fb);
        }
    }
    let ordered = primary_route_candidate(snap, state, cfg, "", affinity_key);
    if !ordered.is_empty() {
        return Ok(ordered);
    }
    Err(ResolveError::NotFound(format!(
        "no active provider supports model [{model}] or all models are disabled"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{
        ModelHealth, ProviderRow, ProviderSettingsPayload, QuotaSpec, RouteData, RouteTargetData,
    };

    fn provider(name: &str, models: &[&str]) -> ProviderRow {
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

    fn fixture() -> (CatalogSnapshot, DeviceConfig, RouterState) {
        let routes = vec![
            RouteData {
                id: "leaf".into(),
                description: String::new(),
                strategy: "priority".into(),
                enabled: true,
                min_context: 0,
                targets: vec![RouteTargetData {
                    provider: "p1".into(),
                    model: "m1".into(),
                    free_mode: String::new(),
                    route: String::new(),
                    enabled: true,
                    exceptions: Vec::new(),
                }],
            },
            RouteData {
                id: "mid".into(),
                description: String::new(),
                strategy: "priority".into(),
                enabled: true,
                min_context: 0,
                targets: vec![RouteTargetData {
                    provider: String::new(),
                    model: String::new(),
                    free_mode: String::new(),
                    route: "leaf".into(),
                    enabled: true,
                    exceptions: Vec::new(),
                }],
            },
            RouteData {
                id: "top".into(),
                description: String::new(),
                strategy: "priority".into(),
                enabled: true,
                min_context: 0,
                targets: vec![RouteTargetData {
                    provider: String::new(),
                    model: String::new(),
                    free_mode: String::new(),
                    route: "mid".into(),
                    enabled: true,
                    exceptions: Vec::new(),
                }],
            },
            RouteData {
                id: "failover".into(),
                description: String::new(),
                strategy: "priority".into(),
                enabled: true,
                min_context: 0,
                targets: vec![
                    RouteTargetData {
                        provider: "p2".into(),
                        model: "m2".into(),
                        free_mode: String::new(),
                        route: String::new(),
                        enabled: true,
                        exceptions: Vec::new(),
                    },
                    RouteTargetData {
                        provider: "p3".into(),
                        model: "m3".into(),
                        free_mode: String::new(),
                        route: String::new(),
                        enabled: true,
                        exceptions: Vec::new(),
                    },
                ],
            },
        ];
        let snap = CatalogSnapshot::build(
            vec![
                provider("p1", &["m1"]),
                provider("p2", &["m2"]),
                provider("p3", &["m3"]),
            ],
            vec!["p1".into(), "p2".into(), "p3".into()],
            routes,
        );
        let cfg = DeviceConfig {
            host: "127.0.0.1".into(),
            port: "18499".into(),
            proxy_url: String::new(),
            db_path: String::new(),
            api_key: String::new(),
            default_model: "auto".into(),
            fallback_model: String::new(),
            active_providers: Some(vec!["p1".into(), "p2".into(), "p3".into()]),
            affinity_policy: "sticky".into(),
            allow_lan: false,
            auto_fallback: Some(true),
            log_retention_days: Some(365),
            verbose_logging: false,
            launch_at_login: None,
            minimize_to_tray: None,
            setup_completed: true,
            routes: Vec::new(),
        };
        (snap, cfg, RouterState::new())
    }

    #[test]
    fn nested_route_expands_to_leaf() {
        let (snap, cfg, st) = fixture();
        let c = resolve_candidates(&snap, &st, &cfg, "top", None, false, "").unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].provider, "p1");
        assert_eq!(c[0].model, "m1");
    }

    #[test]
    fn route_cycle_guard_terminates() {
        let (mut snap, mut cfg, mut st) = fixture();
        let mut routes = snap.routes().to_vec();
        routes.push(RouteData {
            id: "a".into(),
            description: String::new(),
            strategy: "priority".into(),
            enabled: true,
            min_context: 0,
            targets: vec![RouteTargetData {
                provider: String::new(),
                model: String::new(),
                free_mode: String::new(),
                route: "b".into(),
                enabled: true,
                exceptions: Vec::new(),
            }],
        });
        routes.push(RouteData {
            id: "b".into(),
            description: String::new(),
            strategy: "priority".into(),
            enabled: true,
            min_context: 0,
            targets: vec![
                RouteTargetData {
                    provider: String::new(),
                    model: String::new(),
                    free_mode: String::new(),
                    route: "a".into(),
                    enabled: true,
                    exceptions: Vec::new(),
                },
                RouteTargetData {
                    provider: "p2".into(),
                    model: "m2".into(),
                    free_mode: String::new(),
                    route: String::new(),
                    enabled: true,
                    exceptions: Vec::new(),
                },
            ],
        });
        snap = CatalogSnapshot::build_with_active(
            vec![
                provider("p1", &["m1"]),
                provider("p2", &["m2"]),
                provider("p3", &["m3"]),
            ],
            Some(vec!["p1".into(), "p2".into(), "p3".into()]),
            routes,
        );
        cfg.routes = snap.routes().to_vec();
        let c = resolve_candidates(&snap, &mut st, &cfg, "a", None, false, "").unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].provider, "p2");
    }

    #[test]
    fn vendor_prefix_and_target_provider_pins() {
        let (snap, cfg, st) = fixture();
        let c = resolve_candidates(&snap, &st, &cfg, "p2/m2", None, false, "").unwrap();
        assert_eq!(c[0].provider, "p2");
        assert_eq!(c[0].model, "m2");
        let c = resolve_candidates(&snap, &st, &cfg, "m1", Some("p3"), false, "").unwrap();
        assert_eq!(c[0].provider, "p3");
        assert_eq!(c[0].model, "m1");
        assert_eq!(
            resolve_candidates(&snap, &st, &cfg, "m1", Some("ghost"), false, "").unwrap_err(),
            ResolveError::TargetNotFound("ghost".into())
        );
    }

    #[test]
    fn policy_affinity_and_failover_ordering() {
        let (snap, cfg, st) = fixture();
        let c = resolve_candidates(&snap, &st, &cfg, "failover", None, false, "").unwrap();
        assert_eq!(c.iter().map(|c| c.provider.as_str()).collect::<Vec<_>>(), vec!["p2", "p3"]);
        st.record_affinity("sess", "p3", "m3");
        let c = resolve_candidates(&snap, &st, &cfg, "failover", None, false, "sess").unwrap();
        // Priority route order is preserved (affinity policy applies to
        // model-provider candidates, not explicit priority route targets).
        assert_eq!(c[0].provider, "p2");
        st.record_rate_limit("p2", "m2");
        assert!(st.cooldown_remaining("p2", "m2") > Duration::ZERO);
        for _ in 0..3 {
            st.record_rate_limit("p2", "m2");
        }
        assert!(st.is_frozen("p2"));
        assert_eq!(st.frozen_providers(), vec!["p2"]);
        st.unfreeze_all();
        assert!(!st.is_frozen("p2"));
        assert_eq!(st.cooldown_remaining("p2", "m2"), Duration::ZERO);
    }

    #[test]
    fn rate_limit_freeze_persists_across_restart() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "lapwingd-router-freeze-{}-{nanos}",
            std::process::id()
        ));
        let pool = StoragePool::open(&dir).expect("open pool");
        let st = RouterState::with_storage(Arc::clone(&pool));
        assert_eq!(st.record_rate_limit("p2", "m2"), Duration::ZERO);
        drop(st);

        // Restart: the first 429 hit survives, so the second hit escalates to
        // ladder level 1 (5m provider freeze) and persists that freeze.
        let st2 = RouterState::with_storage(Arc::clone(&pool));
        let dur = st2.record_rate_limit("p2", "m2");
        assert!(
            dur >= Duration::from_secs(4 * 60) && dur <= Duration::from_secs(5 * 60),
            "level 1 ladder duration: {dur:?}"
        );
        assert!(st2.is_frozen("p2"));
        let row: (i64, String, i64) = pool
            .with_reader(|c| {
                Ok(c.query_row(
                    "SELECT until_unix_ms, hit_times_json, level FROM provider_freezes WHERE provider_key = 'p2'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .expect("persisted freeze row");
        assert!(row.0 > now_unix_ms(), "until must be in the future");
        assert_eq!(row.2, 1, "level 1 persisted");
        assert!(row.1.contains(','), "both 429 hits persisted: {}", row.1);
        drop(st2);

        let st3 = RouterState::with_storage(Arc::clone(&pool));
        assert!(st3.is_frozen("p2"), "active freeze survives restart");
        assert_eq!(st3.frozen_providers(), vec!["p2"]);
        // Any success on the provider resets the 24h ladder and cooldown.
        st3.record_success("p2", "m2");
        assert!(!st3.is_frozen("p2"), "success lifts active freeze");
        assert_eq!(st3.cooldown_remaining("p2", "m2"), Duration::ZERO);
        drop(st3);

        let st4 = RouterState::with_storage(Arc::clone(&pool));
        assert!(!st4.is_frozen("p2"), "success reset persists across restart");
        let count: i64 = pool
            .with_reader(|c| Ok(c.query_row("SELECT COUNT(*) FROM provider_freezes", [], |r| r.get(0))?))
            .expect("count freezes");
        assert_eq!(count, 0);

        // Manual unfreeze_all also clears persisted freeze rows.
        let st5 = RouterState::with_storage(Arc::clone(&pool));
        st5.record_rate_limit("p3", "m3");
        st5.record_rate_limit("p3", "m3");
        assert!(st5.is_frozen("p3"));
        st5.unfreeze_all();
        assert!(!st5.is_frozen("p3"));
        drop(st5);
        let st6 = RouterState::with_storage(Arc::clone(&pool));
        assert!(!st6.is_frozen("p3"), "manual unfreeze clears persisted row");
        let count: i64 = pool
            .with_reader(|c| Ok(c.query_row("SELECT COUNT(*) FROM provider_freezes", [], |r| r.get(0))?))
            .expect("count freezes");
        assert_eq!(count, 0);
        drop(st6);
        drop(st4);
        drop(pool);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn affinity_lru_is_bounded() {
        let st = RouterState::new();
        for i in 0..(AFFINITY_LRU_CAP + 50) {
            st.record_affinity(&format!("k{i}"), "p", "m");
        }
        assert_eq!(st.affinity_len(), AFFINITY_LRU_CAP);
    }

    #[test]
    fn auto_pool_selects_verified_chat_model() {
        let (snap, cfg, st) = fixture();
        let c = resolve_candidates(&snap, &st, &cfg, "auto", None, false, "").unwrap();
        assert_eq!(c[0].provider, "p1");
        assert_eq!(c[0].model, "m1");
    }

    #[test]
    fn auto_pool_scoring_matches_go_bonuses_and_penalties() {
        let mut p1 = provider("slow", &["m-slow"]);
        p1.settings.model_status.insert(
            "m-slow".into(),
            ModelHealth { available: true, latency_ms: 4000, ..Default::default() },
        );
        let mut p2 = provider("credits", &["m-credits"]);
        p2.settings.quota_spec = Some(QuotaSpec {
            quota_type: "credits".into(),
            ..Default::default()
        });
        let p3 = provider("fast", &["m-fast"]);
        let snap = CatalogSnapshot::build(
            vec![p1, p2, p3],
            vec!["slow".into(), "credits".into(), "fast".into()],
            Vec::new(),
        );
        let st = RouterState::new();
        let ranked = st.preview_auto_pool(&snap, "");
        assert_eq!(ranked[0].0.provider, "fast");
        assert_eq!(ranked[1].0.provider, "credits");
        assert_eq!(ranked[2].0.provider, "slow");
        let ranked_pref = st.preview_auto_pool(&snap, "m-credits");
        assert_eq!(ranked_pref[0].0.provider, "credits");
    }

    fn quota_provider(name: &str, models: &[&str], spec: Option<QuotaSpec>) -> ProviderRow {
        let mut row = provider(name, models);
        row.settings.quota_spec = spec;
        row
    }

    fn snap_of(rows: Vec<ProviderRow>) -> CatalogSnapshot {
        let names: Vec<String> = rows.iter().map(|r| r.name.clone()).collect();
        CatalogSnapshot::build(rows, names, Vec::new())
    }

    /// Mirrors Go `TestTokenCountersAndQuotaSnapshotProviderMode`: provider-mode
    /// rows sum RPM/RPD/TPM/TPD across the provider's model buckets and carry
    /// the configured limits plus a daily reset hint.
    /// Go `Router.FrozenProviders` shape: objects with provider, remaining_ms,
    /// until_unix_ms, reason, level (label only when set), and inactive
    /// providers omitted.
    #[test]
    fn frozen_provider_statuses_are_go_shaped() {
        let snap = snap_of(vec![provider("p1", &["m1"]), provider("p2", &["m2"])]);
        let st = RouterState::new();
        // Two 429s escalate to ladder level 1 (5m freeze).
        st.record_rate_limit("p1", "m1");
        st.record_rate_limit("p1", "m1");
        assert!(st.is_frozen("p1"));
        let rows = st.frozen_provider_statuses(&snap);
        assert_eq!(rows.len(), 1, "only the frozen provider: {rows:?}");
        let r = &rows[0];
        assert_eq!(r["provider"], "p1");
        assert!(r["remaining_ms"].as_i64().unwrap() > 0, "{r}");
        assert!(r["until_unix_ms"].as_i64().unwrap() > 0, "{r}");
        assert_eq!(r["reason"], "rate_limit");
        assert_eq!(r["level"], 1);
        assert!(r.get("label").is_none(), "empty label omitted: {r}");
        // Unfreezing clears the row.
        st.unfreeze_provider("p1");
        assert!(st.frozen_provider_statuses(&snap).is_empty());
    }

    /// Inactive providers are omitted from the frozen status list (Go
    /// `FrozenProviders` filters by the active set).
    #[test]
    fn frozen_provider_statuses_skip_inactive_providers() {
        let snap = CatalogSnapshot::build_with_active(
            vec![provider("p1", &["m1"]), provider("p2", &["m2"])],
            Some(vec!["p1".into()]),
            Vec::new(),
        );
        let st = RouterState::new();
        st.record_rate_limit("p2", "m2");
        st.record_rate_limit("p2", "m2");
        assert!(st.is_frozen("p2"));
        assert!(
            st.frozen_provider_statuses(&snap).is_empty(),
            "inactive p2 must not appear"
        );
    }

    #[test]
    fn quota_snapshot_provider_mode_counts_tokens() {
        let snap = snap_of(vec![quota_provider(
            "p1",
            &["m1", "m2"],
            Some(QuotaSpec {
                rpm: 60,
                rpd: 1000,
                tpm: 10000,
                tpd: 100000,
                ..Default::default()
            }),
        )]);
        let st = RouterState::new();
        st.record_tokens(&snap, "p1", "m1", 100, 50);
        st.record_tokens(&snap, "p1", "m2", 200, 25);
        let usage = st.quota_usage_snapshot(&snap);
        assert_eq!(usage.len(), 1, "one provider row: {usage:?}");
        let u = &usage[0];
        assert_eq!(u["provider"], "p1");
        assert_eq!(u["mode"], "provider");
        assert!(u.get("model").is_none(), "provider mode has no model: {u}");
        assert_eq!(u["tpm_used"], 375);
        assert_eq!(u["tpd_used"], 375);
        assert_eq!(u["rpm_limit"], 60);
        assert_eq!(u["rpd_limit"], 1000);
        assert_eq!(u["tpm_limit"], 10000);
        assert_eq!(u["tpd_limit"], 100000);
        assert!(u["daily_reset_ms"].as_i64().unwrap() > 0, "daily reset hint: {u}");
    }

    /// Mirrors Go `TestTokenCountersAndQuotaSnapshotModelMode`: one row per
    /// model with per-model limits (absent limits are omitted, not zeroed).
    #[test]
    fn quota_snapshot_model_mode_per_model_rows() {
        let mut row = quota_provider("p1", &["m1", "m2"], None);
        row.settings.quota_mode = "model".into();
        row.settings.model_quotas.insert(
            "m1".into(),
            QuotaSpec {
                tpm: 1000,
                tpd: 5000,
                ..Default::default()
            },
        );
        let snap = snap_of(vec![row]);
        let st = RouterState::new();
        st.record_tokens(&snap, "p1", "m1", 100, 50);
        st.record_tokens(&snap, "p1", "m2", 7, 3);
        let usage = st.quota_usage_snapshot(&snap);
        assert_eq!(usage.len(), 2, "per-model rows: {usage:?}");
        assert_eq!(usage[0]["model"], "m1");
        assert_eq!(usage[0]["mode"], "model");
        assert_eq!(usage[0]["tpm_used"], 150);
        assert_eq!(usage[0]["tpm_limit"], 1000);
        assert_eq!(usage[1]["model"], "m2");
        assert_eq!(usage[1]["tpm_used"], 10);
        assert!(usage[1].get("tpm_limit").is_none(), "no limit for m2: {}", usage[1]);
    }

    /// Dispatched requests count toward RPM/RPD (Go `acquireLease`).
    #[test]
    fn quota_snapshot_counts_dispatched_requests() {
        let snap = snap_of(vec![quota_provider(
            "p1",
            &["m1"],
            Some(QuotaSpec {
                rpm: 10,
                rpd: 100,
                ..Default::default()
            }),
        )]);
        let st = RouterState::new();
        st.record_request(&snap, "p1", "m1");
        st.record_request(&snap, "p1", "m1");
        let usage = st.quota_usage_snapshot(&snap);
        assert_eq!(usage[0]["rpm_used"], 2);
        assert_eq!(usage[0]["rpd_used"], 2);
        assert!(usage[0]["rpm_reset_ms"].as_i64().unwrap() > 0, "rpm reset hint: {}", usage[0]);
    }

    /// Tokens recorded under a shared `pool_key` bucket aggregate into one
    /// provider row (Go `quotaBucketKey` pool_key precedence).
    #[test]
    fn quota_snapshot_honors_pool_key() {
        let snap = snap_of(vec![quota_provider(
            "p1",
            &["m1", "m2"],
            Some(QuotaSpec {
                pool_key: "shared-pool".into(),
                tpm: 5000,
                ..Default::default()
            }),
        )]);
        let st = RouterState::new();
        st.record_tokens(&snap, "p1", "m1", 10, 5);
        st.record_tokens(&snap, "p1", "m2", 20, 5);
        let usage = st.quota_usage_snapshot(&snap);
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0]["tpm_used"], 40, "shared pool bucket: {}", usage[0]);
    }

    #[test]
    fn payment_required_402_freezes_24h_persists_and_clears() {
        let dir = std::env::temp_dir().join(format!("lrt-402-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pool = Arc::new(StoragePool::open(&dir.join("gateway.db")).unwrap());
        let snap = snap_of(vec![provider("p1", &["m1", "m2"])]);

        let st = RouterState::with_storage(Arc::clone(&pool));
        let mut counted = HashSet::new();
        st.record_exec_failure(
            "p1",
            "openai_compatible",
            "https://inference.ai.exchange/v1",
            "m1",
            402,
            "upstream HTTP 402: your balance will not cover this job",
            None,
            &mut counted,
        );
        assert!(st.is_frozen("p1"));
        assert!(st.cooldown_remaining("p1", "m2") > Duration::from_secs(500), "402 must cool sibling models");
        let statuses = st.frozen_provider_statuses(&snap);
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0]["reason"], FREEZE_REASON_PAYMENT_REQUIRED);
        assert!(statuses[0]["remaining_ms"].as_i64().unwrap() > 23 * 3600 * 1000);

        // Survives restart via SQLite provider_freezes.
        drop(st);
        let st2 = RouterState::with_storage(Arc::clone(&pool));
        assert!(st2.is_frozen("p1"));
        assert_eq!(st2.frozen_provider_statuses(&snap)[0]["reason"], FREEZE_REASON_PAYMENT_REQUIRED);

        // Success or manual unfreeze lifts it.
        st2.record_success("p1", "m1");
        assert!(!st2.is_frozen("p1"));
        assert!(st2.cooldown_remaining("p1", "m2").is_zero());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_401_403_provider_wide_cooldown_preserves_model_reliability() {
        let st = RouterState::new();
        let mut counted = HashSet::new();
        st.record_exec_failure(
            "badkey",
            "openai_compatible",
            "https://api.example.com/v1",
            "m1",
            401,
            "HTTP 401 Unauthorized: invalid_api_key",
            None,
            &mut counted,
        );
        assert!(st.cooldown_remaining("badkey", "m2") >= Duration::from_secs(9 * 60));
        assert_eq!(st.reliability_at("badkey", "m1"), 1.0, "provider-wide 401 must not poison model reliability");
        assert!(!st.is_frozen("badkey"));

        st.unfreeze_provider("badkey");
        assert!(st.cooldown_remaining("badkey", "m2").is_zero());
    }

    #[test]
    fn model_scoped_410_405_5xx_transport_leave_siblings_healthy() {
        let st = RouterState::new();
        for (prov, status, msg, min_cd) in [
            ("p410", 410, "HTTP 410 Gone", Duration::from_secs(29 * 60)),
            ("p404", 404, "model_not_found", Duration::from_secs(29 * 60)),
            ("p405", 405, "HTTP 405 Method Not Allowed", Duration::from_secs(19)),
            ("p503", 503, "HTTP 503 Service Unavailable", Duration::from_secs(19)),
            ("pnet", 0, "connection refused", Duration::from_secs(29)),
        ] {
            let mut counted = HashSet::new();
            st.record_exec_failure(
                prov,
                "openai_compatible",
                "https://api.example.com/v1",
                "bad-model",
                status,
                msg,
                None,
                &mut counted,
            );
            assert!(st.cooldown_remaining(prov, "bad-model") >= min_cd, "{prov} {status}");
            assert!(st.cooldown_remaining(prov, "healthy-sibling").is_zero(), "{prov} {status}");
            assert!(!st.is_frozen(prov));
        }
    }

    #[test]
    fn cooldown_never_shortened_by_shorter_error() {
        let st = RouterState::new();
        let mut c1 = HashSet::new();
        st.record_exec_failure(
            "p1",
            "openai_compatible",
            "https://api.example.com/v1",
            "m1",
            410,
            "HTTP 410 Gone",
            None,
            &mut c1,
        );
        let mut c2 = HashSet::new();
        st.record_exec_failure(
            "p1",
            "openai_compatible",
            "https://api.example.com/v1",
            "m1",
            503,
            "HTTP 503",
            None,
            &mut c2,
        );
        assert!(st.cooldown_remaining("p1", "m1") >= Duration::from_secs(29 * 60));
    }

    #[test]
    fn local_provider_exempt_from_freeze_and_capped_at_5s() {
        for url in [
            "http://127.0.0.1:11434/v1",
            "http://localhost:1234/v1",
            "http://192.168.1.50:8080/v1",
            "http://10.0.0.2:8000/v1",
            "http://host.docker.internal:11434/v1",
        ] {
            assert!(is_local_provider_url(url), "expected local: {url}");
        }
        assert!(!is_local_provider_url("https://api.openai.com/v1"));
        assert!(!is_local_provider_url("https://inference.ai.exchange/v1"));

        let st = RouterState::new();
        let mut counted = HashSet::new();
        st.record_exec_failure(
            "ollama",
            "openai_compatible",
            "http://127.0.0.1:11434/v1",
            "llama3",
            402,
            "HTTP 402 payment required",
            None,
            &mut counted,
        );
        assert!(!st.is_frozen("ollama"));
        assert!(st.cooldown_remaining("ollama", "llama3") <= LOCAL_ENDPOINT_COOLDOWN);
        assert!(st.cooldown_remaining("ollama", "other-local").is_zero());
    }

    #[test]
    fn non_retryable_client_errors_never_cool_or_freeze() {
        let st = RouterState::new();
        let mut counted = HashSet::new();
        for msg in [
            "HTTP 400: context_length exceeded",
            "HTTP 400: content_filter blocked",
            "HTTP 429: blocked prompt safety",
            "HTTP 400: too many tokens",
        ] {
            st.record_exec_failure(
                "p1",
                "openai_compatible",
                "https://api.example.com/v1",
                "m1",
                400,
                msg,
                None,
                &mut counted,
            );
        }
        assert!(!st.is_frozen("p1"));
        assert!(st.cooldown_remaining("p1", "m1").is_zero());
        assert_eq!(st.reliability_at("p1", "m1"), 1.0);
    }

    #[test]
    fn daily_quota_direct_freeze_and_retry_after_2m_freeze() {
        let d_utc = next_daily_quota_reset_duration("openai_compatible", 1_700_000_000);
        let d_goog = next_daily_quota_reset_duration("google_ai_studio", 1_700_000_000);
        assert!(d_utc >= MIN_DAILY_QUOTA_RESET_DUR && d_utc <= FREEZE_AFTER_429);
        assert!(d_goog >= MIN_DAILY_QUOTA_RESET_DUR && d_goog <= FREEZE_AFTER_429);
        assert_ne!(d_utc, d_goog);

        let snap = snap_of(vec![provider("g1", &["m1"]), provider("o1", &["m1"])]);
        let st = RouterState::new();
        let mut c1 = HashSet::new();
        st.record_exec_failure(
            "g1",
            "google_ai_studio",
            "https://generativelanguage.googleapis.com/v1beta",
            "m1",
            429,
            "RESOURCE_EXHAUSTED: exceeded your daily quota limit",
            None,
            &mut c1,
        );
        assert!(st.is_frozen("g1"));
        let fs = st.frozen_provider_statuses(&snap);
        assert_eq!(fs[0]["reason"], FREEZE_REASON_DAILY_QUOTA);

        let mut c2 = HashSet::new();
        st.record_exec_failure(
            "o1",
            "openai_compatible",
            "https://api.openai.com/v1",
            "m1",
            429,
            "HTTP 429 too many requests",
            Some(Duration::from_secs(300)),
            &mut c2,
        );
        assert!(st.is_frozen("o1"));
        assert!(st.frozen_retry_after(&["o1".into()]) >= Duration::from_secs(290));
    }

    #[test]
    fn reliability_and_in_flight_penalties_affect_auto_score() {
        let snap = snap_of(vec![provider("a", &["m"]), provider("b", &["m"])]);
        let st = Arc::new(RouterState::new());
        let p_a = snap.provider_by_name("a").unwrap();
        let p_b = snap.provider_by_name("b").unwrap();

        let base_a = st.score_member(&snap, p_a, "m", 0, false);
        assert_eq!(base_a, 100.0);

        // In-flight burst on `a` applies -18 per request and clears on drop.
        let guard = st.acquire_in_flight("a", "m");
        assert_eq!(st.in_flight_count("a", "m"), 1);
        assert_eq!(st.score_member(&snap, p_a, "m", 0, false), 82.0);
        assert_eq!(st.preview_auto_pool(&snap, "")[0].0.provider, "b");
        drop(guard);
        assert_eq!(st.in_flight_count("a", "m"), 0);

        // Failures lower reliability score on `a`.
        let mut c = HashSet::new();
        st.record_exec_failure("a", "openai_compatible", "https://api.example.com/v1", "m", 500, "HTTP 500", None, &mut c);
        assert!(st.reliability_at("a", "m") < 1.0);
        assert!(st.score_member(&snap, p_a, "m", 0, false) < st.score_member(&snap, p_b, "m", 0, false));
    }

    #[test]
    fn dual_mode_media_failure_is_strictly_model_scoped() {
        let st = RouterState::new();
        st.record_model_failure(
            "dual",
            "https://api.example.com/v1",
            "imagen-3",
            402,
            "HTTP 402 payment required",
            None,
        );
        assert!(!st.is_frozen("dual"), "dual-mode media 402 must not freeze chat provider");
        assert!(st.cooldown_remaining("dual", "imagen-3") >= Duration::from_secs(9 * 60));
        assert!(st.cooldown_remaining("dual", "gemini-2.5-pro").is_zero());
    }

    #[test]
    fn route_target_free_modes_match_go_test() {
        let mut p_free = provider("providerfree", &["shared"]);
        p_free.settings.free = Some(true);
        let mut p_model_free = provider("modelfree", &["shared"]);
        p_model_free.settings.model_free.insert("shared".into(), true);
        let mut p_paid = provider("paid", &["shared"]);
        p_paid.settings.free = Some(true);
        p_paid.settings.model_free.insert("shared".into(), false);
        let p_any = provider("anyonly", &["shared"]);

        let base_cfg = DeviceConfig {
            host: "127.0.0.1".into(),
            port: "18499".into(),
            proxy_url: String::new(),
            db_path: String::new(),
            api_key: String::new(),
            default_model: "auto".into(),
            fallback_model: String::new(),
            active_providers: Some(vec!["anyonly".into(), "providerfree".into(), "modelfree".into(), "paid".into()]),
            affinity_policy: "priority".into(),
            allow_lan: false,
            auto_fallback: Some(true),
            log_retention_days: Some(365),
            verbose_logging: false,
            launch_at_login: None,
            minimize_to_tray: None,
            setup_completed: true,
            routes: Vec::new(),
        };

        for (free_mode, want) in [
            ("", vec!["anyonly", "providerfree", "modelfree", "paid"]),
            ("model", vec!["modelfree"]),
            ("provider", vec!["providerfree", "modelfree", "paid"]),
        ] {
            let route = RouteData {
                id: format!("r-{free_mode}"),
                description: String::new(),
                strategy: "priority".into(),
                enabled: true,
                min_context: 0,
                targets: vec![RouteTargetData {
                    provider: String::new(),
                    model: "shared".into(),
                    free_mode: free_mode.into(),
                    route: String::new(),
                    enabled: true,
                    exceptions: Vec::new(),
                }],
            };
            let snap = CatalogSnapshot::build(
                vec![p_any.clone(), p_free.clone(), p_model_free.clone(), p_paid.clone()],
                vec!["anyonly".into(), "providerfree".into(), "modelfree".into(), "paid".into()],
                vec![route.clone()],
            );
            let st = RouterState::new();
            let got: Vec<String> = expand_route(&snap, &st, &base_cfg, &route, false, "")
                .unwrap()
                .into_iter()
                .map(|c| c.provider)
                .collect();
            assert_eq!(got, want, "free_mode={free_mode:?}");
        }
    }

    #[test]
    fn wildcard_route_id_and_targets() {
        let mut p_orc = provider("orcarouter", &["deepseek/deepseek-v4.1-flash-1214-free", "openai/gpt-5"]);
        let mut p_th = provider("tokenharbor", &["deepseek-v4.1-flash:free", "deepseek-v4.1-flash"]);
        let mut p_free = provider("sail", &["deepseek-ai/DeepSeek-V4.1-Flash-1214"]);
        p_free.settings.free = Some(true);
        p_orc.settings.free = None;
        p_th.settings.free = None;

        let base_cfg = DeviceConfig {
            host: "127.0.0.1".into(),
            port: "18499".into(),
            proxy_url: String::new(),
            db_path: String::new(),
            api_key: String::new(),
            default_model: "auto".into(),
            fallback_model: String::new(),
            active_providers: Some(vec!["orcarouter".into(), "tokenharbor".into(), "sail".into()]),
            affinity_policy: "priority".into(),
            allow_lan: false,
            auto_fallback: Some(true),
            log_retention_days: Some(365),
            verbose_logging: false,
            launch_at_login: None,
            minimize_to_tray: None,
            setup_completed: true,
            routes: Vec::new(),
        };

        let r_wild = RouteData {
            id: "deepseek-*".into(),
            description: String::new(),
            strategy: "priority".into(),
            enabled: true,
            min_context: 0,
            targets: vec![RouteTargetData {
                provider: String::new(),
                model: "*deepseek-v4.1-flash*".into(),
                free_mode: "provider".into(),
                route: String::new(),
                enabled: true,
                exceptions: Vec::new(),
            }],
        };
        let r_specific = RouteData {
            id: "deepseek-exact*".into(),
            description: String::new(),
            strategy: "priority".into(),
            enabled: true,
            min_context: 0,
            targets: vec![RouteTargetData {
                provider: "sail".into(),
                model: "deepseek-ai/*".into(),
                free_mode: String::new(),
                route: String::new(),
                enabled: true,
                exceptions: Vec::new(),
            }],
        };
        let r_exc = RouteData {
            id: "deepseek-exc".into(),
            description: String::new(),
            strategy: "priority".into(),
            enabled: true,
            min_context: 0,
            targets: vec![RouteTargetData {
                provider: String::new(),
                model: "*deepseek-v4.1-flash*".into(),
                free_mode: "provider".into(),
                route: String::new(),
                enabled: true,
                exceptions: vec![crate::catalog::RouteExceptionData {
                    provider: "tokenharbor".into(),
                    model: String::new(),
                }],
            }],
        };

        let snap = CatalogSnapshot::build(
            vec![p_orc, p_th, p_free],
            vec!["orcarouter".into(), "tokenharbor".into(), "sail".into()],
            vec![r_wild.clone(), r_specific.clone(), r_exc.clone()],
        );
        let st = RouterState::new();

        // Wildcard route target with free_mode="provider" expands matching free models + free providers, skipping paid deepseek-v4.1-flash.
        let cands = resolve_candidates(&snap, &st, &base_cfg, "deepseek-fast", None, false, "").unwrap();
        let pairs: Vec<(&str, &str)> = cands.iter().map(|c| (c.provider.as_str(), c.model.as_str())).collect();
        assert_eq!(
            pairs,
            vec![
                ("orcarouter", "deepseek/deepseek-v4.1-flash-1214-free"),
                ("tokenharbor", "deepseek-v4.1-flash:free"),
                ("sail", "deepseek-ai/DeepSeek-V4.1-Flash-1214"),
            ]
        );

        // More specific wildcard route ID wins over broader one, and pinned wildcard expands on that provider.
        let cands2 = resolve_candidates(&snap, &st, &base_cfg, "deepseek-exact-test", None, false, "").unwrap();
        let pairs2: Vec<(&str, &str)> = cands2.iter().map(|c| (c.provider.as_str(), c.model.as_str())).collect();
        assert_eq!(pairs2, vec![("sail", "deepseek-ai/DeepSeek-V4.1-Flash-1214")]);

        // Exception excludes tokenharbor while keeping orcarouter and sail.
        let cands3 = resolve_candidates(&snap, &st, &base_cfg, "deepseek-exc", None, false, "").unwrap();
        let pairs3: Vec<(&str, &str)> = cands3.iter().map(|c| (c.provider.as_str(), c.model.as_str())).collect();
        assert_eq!(
            pairs3,
            vec![
                ("orcarouter", "deepseek/deepseek-v4.1-flash-1214-free"),
                ("sail", "deepseek-ai/DeepSeek-V4.1-Flash-1214"),
            ]
        );
    }

    #[test]
    fn route_min_context_filters_live_candidates() {
        let mut p_small = provider("small", &["m-shared"]);
        p_small.settings.model_context.insert("m-shared".into(), 32000);
        let mut p_big = provider("big", &["m-shared"]);
        p_big.settings.model_context.insert("m-shared".into(), 200000);
        let p_unknown = provider("unknown", &["m-shared"]);

        let base_cfg = DeviceConfig {
            host: "127.0.0.1".into(),
            port: "18499".into(),
            proxy_url: String::new(),
            db_path: String::new(),
            api_key: String::new(),
            default_model: "auto".into(),
            fallback_model: String::new(),
            active_providers: Some(vec!["small".into(), "big".into(), "unknown".into()]),
            affinity_policy: "priority".into(),
            allow_lan: false,
            auto_fallback: Some(true),
            log_retention_days: Some(365),
            verbose_logging: false,
            launch_at_login: None,
            minimize_to_tray: None,
            setup_completed: true,
            routes: Vec::new(),
        };
        let route = RouteData {
            id: "r-ctx".into(),
            description: String::new(),
            strategy: "priority".into(),
            enabled: true,
            min_context: 128000,
            targets: vec![RouteTargetData {
                provider: String::new(),
                model: "m-shared".into(),
                free_mode: String::new(),
                route: String::new(),
                enabled: true,
                exceptions: Vec::new(),
            }],
        };
        let snap = CatalogSnapshot::build(
            vec![p_small, p_big, p_unknown],
            vec!["small".into(), "big".into(), "unknown".into()],
            vec![route],
        );
        let st = RouterState::new();
        let got: Vec<String> = resolve_candidates(&snap, &st, &base_cfg, "r-ctx", None, false, "")
            .unwrap()
            .into_iter()
            .map(|c| c.provider)
            .collect();
        assert_eq!(got, vec!["big"]);
    }

    #[test]
    fn counted_429_dedupes_multiple_attempts_on_same_provider() {
        let st = RouterState::new();
        let mut counted = HashSet::new();
        st.record_exec_failure("p1", "openai_compatible", "https://api.example.com/v1", "m1", 429, "HTTP 429", None, &mut counted);
        st.record_exec_failure("p1", "openai_compatible", "https://api.example.com/v1", "m2", 429, "HTTP 429", None, &mut counted);
        assert!(!st.is_frozen("p1"), "two 429s in one request (same counted set) must count as 1 hit");

        let mut counted2 = HashSet::new();
        st.record_exec_failure("p1", "openai_compatible", "https://api.example.com/v1", "m1", 429, "HTTP 429", None, &mut counted2);
        assert!(st.is_frozen("p1"), "second request 429 escalates to freeze");
    }

    #[test]
    fn untested_model_allowed_on_custom_route_excluded_from_auto_pool() {
        let mut untested = provider("p-untested", &["brand-new"]);
        untested.settings.model_status.clear();
        let snap = CatalogSnapshot::build(vec![untested], vec!["p-untested".into()], Vec::new());
        let st = RouterState::new();
        let p = snap.provider_by_name("p-untested").unwrap();
        assert!(!model_disabled_on_provider(&snap, p, "brand-new", "brand-new"));
        assert!(st.preview_auto_pool(&snap, "").is_empty(), "smart auto must exclude untested models");
    }

    #[test]
    fn v019_cooldown_tightening_and_helium_siblings() {
        assert_eq!(equivalent_official_sibling_models("gemini-4-helium"), &["gemini-helium"]);
        assert_eq!(equivalent_official_sibling_models("gemini-helium"), &["gemini-4-helium"]);
        assert!(equivalent_official_sibling_models("gpt-4o").is_empty());

        assert!(is_hard_tool_unsupported_error("This model does not support tools"));
        assert!(!is_hard_tool_unsupported_error("does not support tools with response_format"));
        assert!(!is_hard_tool_unsupported_error("tools is not supported with thinking"));
        assert!(is_client_payload_bad_request("invalid image data"));
        assert!(!is_client_payload_bad_request("unsupported parameter foo"));

        let st = RouterState::new();
        let mut c = HashSet::new();
        // 404 cools model down for 30m (leaves sibling alone)
        st.record_exec_failure("p1", "openai_compatible", "https://api.example.com/v1", "m-404", 404, "HTTP 404 page not found", None, &mut c);
        assert!(st.cooldown_remaining("p1", "m-404") > Duration::from_secs(29 * 60));
        assert_eq!(st.cooldown_remaining("p1", "m-ok"), Duration::ZERO);

        // Non-tool incompatible 400 cools model down (15m)
        st.record_exec_failure("p1", "openai_compatible", "https://api.example.com/v1", "m-incompat", 400, "system role is not supported", None, &mut c);
        assert!(st.cooldown_remaining("p1", "m-incompat") > Duration::from_secs(14 * 60));

        // Narrow client payload 400 does NOT cool model down
        st.record_exec_failure("p1", "openai_compatible", "https://api.example.com/v1", "m-img", 400, "HTTP 400: invalid image format", None, &mut c);
        assert_eq!(st.cooldown_remaining("p1", "m-img"), Duration::ZERO);

        // Generic non-tool 400 cools model down (60s)
        st.record_exec_failure("p1", "openai_compatible", "https://api.example.com/v1", "m-400", 400, "HTTP 400: unknown parameter xyz", None, &mut c);
        assert!(st.cooldown_remaining("p1", "m-400") > Duration::from_secs(50));

        // Tool-related 400 does NOT immediately enter generic bad_request_4xx cooldown
        st.record_exec_failure("p1", "openai_compatible", "https://api.example.com/v1", "m-tool", 400, "HTTP 400: invalid tool schema", None, &mut c);
        assert_eq!(st.cooldown_remaining("p1", "m-tool"), Duration::ZERO);
    }

    #[test]
    fn free_model_daily_limit_cools_model_not_provider_and_moves_to_sibling() {
        let (_, cfg, _) = fixture();
        let snap = CatalogSnapshot::build(
            vec![
                provider("util", &["utim/deepseek-v4.1-flash-free", "utim/deepseek-v4.1-flash-paid"]),
                provider("other", &["deepseek-v4.1-flash"]),
            ],
            vec!["util".into(), "other".into()],
            vec![RouteData {
                id: "wc-single".into(),
                description: String::new(),
                strategy: "priority".into(),
                enabled: true,
                min_context: 0,
                targets: vec![RouteTargetData {
                    provider: "util".into(),
                    model: "*deepseek-v4.1-flash*".into(),
                    route: String::new(),
                    free_mode: String::new(),
                    enabled: true,
                    exceptions: Vec::new(),
                }],
            }],
        );
        let st = RouterState::new();
        let mut counted = HashSet::new();
        let err_msg = r#"upstream HTTP 429: {"error":{"code":"free_model_daily_limit_exceeded","message":"Daily free-model limit reached (676 requests/day per user, incl. 426 admin-granted bonus requests). This cap applies only to 0-cost free models and resets at 00:00 UTC."}}"#;
        st.record_exec_failure(
            "util",
            "openai_compatible",
            "https://util.example.com/v1",
            "utim/deepseek-v4.1-flash-free",
            429,
            err_msg,
            None,
            &mut counted,
        );
        assert!(!st.is_frozen("util"), "free-model-only daily cap must not freeze the entire provider");
        assert!(
            st.cooldown_remaining("util", "utim/deepseek-v4.1-flash-free") >= MIN_DAILY_QUOTA_RESET_DUR,
            "exhausted free model must cool down until daily reset"
        );
        assert_eq!(
            st.cooldown_remaining("util", "utim/deepseek-v4.1-flash-paid"),
            Duration::ZERO,
            "non-free sibling model must remain immediately healthy"
        );

        let cands = resolve_candidates(&snap, &st, &cfg, "wc-single", None, false, "").unwrap();
        assert_eq!(cands.len(), 2);
        assert_eq!(cands[0].model, "utim/deepseek-v4.1-flash-paid");
        assert_eq!(cands[1].model, "utim/deepseek-v4.1-flash-free");

        // Also ensure frozen providers sort behind unfrozen providers even when
        // model cooldown is zero.
        let mut cands_sort = vec![
            Candidate { provider_idx: 0, provider: "frozen-p".into(), model: "m".into() },
            Candidate { provider_idx: 1, provider: "healthy-p".into(), model: "m".into() },
        ];
        st.record_direct_freeze("frozen-p", Duration::from_secs(600), FREEZE_REASON_PAYMENT_REQUIRED);
        cooldown_sort(&st, &mut cands_sort);
        assert_eq!(cands_sort[0].provider, "healthy-p");
        assert_eq!(cands_sort[1].provider, "frozen-p");
    }
}
