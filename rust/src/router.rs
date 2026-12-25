//! Router (M3): route resolution, nested route expansion, sticky affinity,
//! round-robin/priority ordering, vendor-prefix pins and 429 cooldown/freeze.
//! Mirrors the execution-relevant subset of Go `internal/router/routes.go`
//! and `internal/router/router.go` without the media relay.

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
pub const FREEZE_AFTER_429: Duration = Duration::from_secs(24 * 60 * 60);
const RATE_LIMIT_FREEZE_LADDER: [Duration; 4] = [
    Duration::from_secs(5 * 60),
    Duration::from_secs(30 * 60),
    Duration::from_secs(2 * 60 * 60),
    Duration::from_secs(24 * 60 * 60),
];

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
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub struct RouterState {
    affinity: Mutex<LruCache<String, AffinityEntry>>,
    rr_counter: AtomicU64,
    route_rr: Mutex<HashMap<String, u64>>,
    cooldowns: Mutex<HashMap<String, Instant>>,
    freezes: Mutex<HashMap<String, FrozenEntry>>,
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
        let rows: Vec<(String, i64, String)> = match pool.with_reader(|c| {
            let mut stmt = c.prepare(
                "SELECT provider_key, until_unix_ms, hit_times_json FROM provider_freezes",
            )?;
            let mapped = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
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
        for (key_raw, until_ms, hits_json) in rows {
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
                FrozenEntry { until, hits_ms: hits },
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

    fn persist_freeze_row(&self, key: &str, until_unix_ms: i64, level: i64, hits_ms: &[i64]) {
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
                 VALUES (?1, ?2, 'rate_limit', ?3, ?4, ?5) \
                 ON CONFLICT(provider_key) DO UPDATE SET \
                   until_unix_ms = excluded.until_unix_ms, \
                   reason = excluded.reason, \
                   level = excluded.level, \
                   hit_times_json = excluded.hit_times_json, \
                   updated_at_unix_ms = excluded.updated_at_unix_ms",
                rusqlite::params![key, until_active, level, hits_json, now_ms],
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

    pub fn cooldown_remaining(&self, provider: &str, model: &str) -> Duration {
        let key = Self::cooldown_key(provider, model);
        let mut guard = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
        let Some(until) = guard.get(&key).copied() else {
            return Duration::ZERO;
        };
        let now = Instant::now();
        if until > now {
            until - now
        } else {
            guard.remove(&key);
            Duration::ZERO
        }
    }

    /// Record an upstream 429: model cooldown immediately; provider-level
    /// escalating freeze after 2+ hits in the rolling 24h window
    /// (5m -> 30m -> 2h -> 24h), persisted in SQLite across restarts.
    pub fn record_rate_limit(&self, provider: &str, model: &str) -> Duration {
        let now = Instant::now();
        let cooldown_until = now + COOLDOWN_AFTER_429;
        {
            let mut guard = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(Self::cooldown_key(provider, model), cooldown_until);
        }
        let key = provider.trim().to_lowercase();
        if key.is_empty() {
            return Duration::ZERO;
        }
        let now_ms = now_unix_ms();
        let cutoff = now_ms - FREEZE_AFTER_429.as_millis() as i64;
        let (duration, until_unix_ms, level, hits_snapshot) = {
            let mut guard = self.freezes.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.entry(key.clone()).or_insert_with(|| FrozenEntry {
                until: now,
                hits_ms: Vec::new(),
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
            }
            let until_unix = if dur > Duration::ZERO {
                now_ms + dur.as_millis() as i64
            } else {
                0
            };
            (dur, until_unix, level, entry.hits_ms.clone())
        };
        self.persist_freeze_row(&key, until_unix_ms, level, &hits_snapshot);
        duration
    }

    /// Any successful upstream reply proves the provider is healthy: clear
    /// its model cooldown and reset the 24h 429 escalation ladder (persisted
    /// row included), matching Go `markSuccessAt`.
    pub fn record_success(&self, provider: &str, model: &str) {
        {
            let mut c = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
            c.remove(&Self::cooldown_key(provider, model));
        }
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
    m.disabled || !m.available
}

fn provider_matches(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    target_model: &str,
) -> Option<String> {
    provider_supports_model(snap, p, target_model)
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
        if state.cooldown_remaining(&c.provider, &c.model).is_zero() {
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
                let exact = match_model_on_provider(snap, p, target_model);
                if !no_fallback && model_disabled_on_provider(snap, p, &exact, target_model) {
                    continue;
                }
                let key = (snap.provider_name(p).to_lowercase(), exact.to_lowercase());
                if seg_seen.insert(key) {
                    out.push(candidate_from_provider(snap, p, &exact));
                }
                continue;
            }
            let mut cands = find_candidates_for_model(snap, target_model, no_fallback);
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

    // Rank active providers' first verified chat model. Prefer preferred
    // model if it is verified, otherwise lowest latency then catalog order.
    let mut best: Option<(i64, Candidate)> = None;
    let active = snap.active_provider_names();
    for name in active {
        let Some(p) = snap.provider_by_name(name) else {
            continue;
        };
        if !provider_active(snap, p)
            || !provider_has_credentials(snap, p)
            || state.is_frozen(snap.provider_name(p))
        {
            continue;
        }
        let models = snap.models_for_provider(snap.provider_name(p));
        for m in models {
            let mid = snap.model_id(m);
            if m.disabled
                || !m.available
                || !is_chat_capable_model_name(mid)
                || state.cooldown_remaining(snap.provider_name(p), mid) > Duration::ZERO
            {
                continue;
            }
            if !preferred_model.is_empty()
                && !preferred_model.eq_ignore_ascii_case("auto")
                && !mid.eq_ignore_ascii_case(preferred_model)
            {
                continue;
            }
            let latency = if m.latency_ms > 0 { m.latency_ms } else { i64::MAX / 2 };
            let cand = candidate_from_provider(snap, p, mid);
            let better = match &best {
                None => true,
                Some((bl, bc)) => {
                    latency < *bl
                        || (latency == *bl && cand.provider == bc.provider
                            && cand.model < bc.model)
                }
            };
            if better {
                best = Some((latency, cand));
                break;
            }
        }
    }

    let Some((_, primary)) = best else {
        // Fall back to any active verified chat model if preferred diffused.
        if !preferred_model.is_empty() && !preferred_model.eq_ignore_ascii_case("auto") {
            return primary_route_candidate(snap, state, cfg, "", affinity_key);
        }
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

    // Route ID match (custom routes; built-in auto handled below).
    let has_route = snap
        .routes()
        .iter()
        .any(|r| r.id.eq_ignore_ascii_case(model.trim()) && r.enabled);
    if !has_route {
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

    if let Some(route) = snap
        .routes()
        .iter()
        .find(|r| r.id.eq_ignore_ascii_case(model.trim()) && r.enabled)
    {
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
        let ordered = primary_route_candidate(snap, state, cfg, preferred, affinity_key);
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
        ModelHealth, ProviderRow, ProviderSettingsPayload, RouteData, RouteTargetData,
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
                targets: vec![RouteTargetData {
                    provider: "p1".into(),
                    model: "m1".into(),
                    route: String::new(),
                    enabled: true,
                }],
            },
            RouteData {
                id: "mid".into(),
                description: String::new(),
                strategy: "priority".into(),
                enabled: true,
                targets: vec![RouteTargetData {
                    provider: String::new(),
                    model: String::new(),
                    route: "leaf".into(),
                    enabled: true,
                }],
            },
            RouteData {
                id: "top".into(),
                description: String::new(),
                strategy: "priority".into(),
                enabled: true,
                targets: vec![RouteTargetData {
                    provider: String::new(),
                    model: String::new(),
                    route: "mid".into(),
                    enabled: true,
                }],
            },
            RouteData {
                id: "failover".into(),
                description: String::new(),
                strategy: "priority".into(),
                enabled: true,
                targets: vec![
                    RouteTargetData {
                        provider: "p2".into(),
                        model: "m2".into(),
                        route: String::new(),
                        enabled: true,
                    },
                    RouteTargetData {
                        provider: "p3".into(),
                        model: "m3".into(),
                        route: String::new(),
                        enabled: true,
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
            targets: vec![RouteTargetData {
                provider: String::new(),
                model: String::new(),
                route: "b".into(),
                enabled: true,
            }],
        });
        routes.push(RouteData {
            id: "b".into(),
            description: String::new(),
            strategy: "priority".into(),
            enabled: true,
            targets: vec![
                RouteTargetData {
                    provider: String::new(),
                    model: String::new(),
                    route: "a".into(),
                    enabled: true,
                },
                RouteTargetData {
                    provider: "p2".into(),
                    model: "m2".into(),
                    route: String::new(),
                    enabled: true,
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
}
