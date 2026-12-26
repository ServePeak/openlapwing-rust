//! Dashboard metrics SQL mirrors (`internal/metrics/metrics.go` +
//! `internal/model/types.go`): GetDashboardData, QueryLogsWithFilters,
//! QueryLogsAnalytics, GetChartData, ClearLogs, warmup health derivation.
//! All queries exclude `session_log` rows exactly like Go (usage comes
//! only from requests served by this gateway).

use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection};
use serde::{Deserialize, Serialize};

use crate::catalog::{CatalogSnapshot, ModelHealth};
use crate::device_config::ProviderFull;
use crate::modality::{
    is_chat_capable_model_name, is_supported_multimodal_model_name, normalize_model_id,
};
use crate::storage::StoragePool;

// ---------------------------------------------------------------------------
// Local-time helpers (Go time.Local semantics via libc localtime_r)
// ---------------------------------------------------------------------------

pub fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// (year, month, day, hour, minute, second, gmtoff_secs) in local time.
pub fn local_parts(epoch: i64) -> (i64, i64, i64, i64, i64, i64, i64) {
    #[cfg(unix)]
    unsafe {
        let t = epoch as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if !libc::localtime_r(&t, &mut tm).is_null() {
            return (
                (tm.tm_year + 1900) as i64,
                (tm.tm_mon + 1) as i64,
                tm.tm_mday as i64,
                tm.tm_hour as i64,
                tm.tm_min as i64,
                tm.tm_sec as i64,
                tm.tm_gmtoff as i64,
            );
        }
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows_sys::Win32::System::Time::{
            FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime,
        };
        const WINDOWS_TICK_EPOCH_DIFF_SECS: i64 = 11_644_473_600;
        let unix_plus = epoch.saturating_add(WINDOWS_TICK_EPOCH_DIFF_SECS);
        if unix_plus >= 0 {
            let ticks = (unix_plus as u64).saturating_mul(10_000_000);
            let ft = FILETIME {
                dwLowDateTime: (ticks & 0xFFFF_FFFF) as u32,
                dwHighDateTime: (ticks >> 32) as u32,
            };
            let mut utc_st: SYSTEMTIME = std::mem::zeroed();
            let mut loc_st: SYSTEMTIME = std::mem::zeroed();
            if FileTimeToSystemTime(&ft, &mut utc_st) != 0
                && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc_st, &mut loc_st) != 0
            {
                let (y, mo, d, h, mi, s) = (
                    loc_st.wYear as i64,
                    loc_st.wMonth as i64,
                    loc_st.wDay as i64,
                    loc_st.wHour as i64,
                    loc_st.wMinute as i64,
                    loc_st.wSecond as i64,
                );
                let loc_epoch = epoch_from_civil_utc(y, mo, d, h, mi, s);
                return (y, mo, d, h, mi, s, loc_epoch - epoch);
            }
        }
    }
    let (y, mo, d, h, mi, s) = civil_from_epoch(epoch);
    (y, mo, d, h, mi, s, 0)
}

pub fn local_offset(epoch: i64) -> i64 {
    local_parts(epoch).6
}

/// Civil-from-days (Howard Hinnant), returning UTC broken-down time.
pub fn civil_from_epoch(epoch: i64) -> (i64, i64, i64, i64, i64, i64) {
    let days = epoch.div_euclid(86_400);
    let secs = epoch.rem_euclid(86_400);
    let (h, mi, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d, h, mi, s)
}

pub fn epoch_from_civil_utc(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> i64 {
    // Days-from-civil (Howard Hinnant).
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let mp = if mo > 2 { mo - 3 } else { mo + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + h * 3600 + mi * 60 + s
}

fn fmt_offset(offset: i64) -> String {
    let sign = if offset < 0 { "-" } else { "+" };
    let a = offset.abs();
    format!("{sign}{:02}:{:02}", a / 3600, (a % 3600) / 60)
}

/// RFC3339 (Go time.Time JSON) for an instant displayed at `offset`.
/// `zulu` renders a bare `Z` (UTC location), like Go.
fn format_rfc3339_at(epoch: i64, offset: i64, frac: &str, zulu: bool) -> String {
    let (y, mo, d, h, mi, s) = civil_from_epoch(epoch + offset);
    let zone = if zulu { "Z".to_string() } else { fmt_offset(offset) };
    if frac.is_empty() {
        format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}{zone}")
    } else {
        format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{frac}{zone}")
    }
}

pub fn format_rfc3339_local(epoch: i64) -> String {
    let off = local_offset(epoch);
    format_rfc3339_at(epoch, off, "", false)
}

pub fn format_hms_local(epoch: i64) -> String {
    let (_, _, _, h, mi, s, _) = local_parts(epoch);
    format!("{h:02}:{mi:02}:{s:02}")
}

pub fn format_local_date(epoch: i64) -> String {
    let (y, mo, d, _, _, _, _) = local_parts(epoch);
    format!("{y:04}-{mo:02}-{d:02}")
}

/// `2006-01-02 15:00` slot key in local time.
pub fn format_local_slot(epoch: i64) -> String {
    let (y, mo, d, h, _, _, _) = local_parts(epoch);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:00")
}

/// `2006-01-02 15:04:05` in UTC for SQLite `timestamp` storage and comparisons
/// (matches Go `.UTC().Format("2006-01-02 15:04:05")`).
pub fn format_sqlite_utc(epoch: i64) -> String {
    let (y, mo, d, h, mi, s) = civil_from_epoch(epoch);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

pub fn local_hour_of(epoch: i64) -> i64 {
    local_parts(epoch).3
}

/// Start-of-current-local-hour epoch (absolute; DST transitions use Go's
/// absolute-hour arithmetic too, modulo wall-clock label shifts).
pub fn current_hour_start(epoch: i64) -> i64 {
    let (_, _, _, _, mi, s, _) = local_parts(epoch);
    epoch - mi * 60 - s
}

struct ParsedTs {
    epoch: i64,
    offset: i64,
    frac: String,
    zulu: bool,
}

fn parse_ints(s: &str, widths: &[usize]) -> Option<Vec<i64>> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    let bytes = s.as_bytes();
    for (i, &w) in widths.iter().enumerate() {
        if idx + w > bytes.len() {
            return None;
        }
        let part = &s[idx..idx + w];
        out.push(part.parse::<i64>().ok()?);
        idx += w;
        if i + 1 < widths.len() {
            if idx >= bytes.len() || (bytes[idx] != b'-' && bytes[idx] != b':') {
                return None;
            }
            idx += 1;
        }
    }
    if idx != bytes.len() {
        return None;
    }
    Some(out)
}

fn split_frac(time_part: &str) -> (&str, String) {
    if let Some(idx) = time_part.find('.') {
        let (a, b) = time_part.split_at(idx);
        let digits: String = b[1..].chars().take_while(|c| c.is_ascii_digit()).collect();
        let trimmed = digits.trim_end_matches('0').to_string();
        (a, trimmed)
    } else {
        (time_part, String::new())
    }
}

/// Mirror of Go `parseSQLiteTimestamp`: tries the space layout (parsed as
/// UTC, converted to Local), RFC3339(Nano), and zone-suffixed variants.
/// Returns None when Go would return the zero time.
fn parse_sqlite_timestamp(raw: &str) -> Option<ParsedTs> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    // Strip a trailing zone-abbreviation token (" MST") if present.
    let mut s: &str = raw;
    if let Some(idx) = raw.rfind(' ') {
        let tail = &raw[idx + 1..];
        if tail.len() >= 3 && tail.chars().all(|c| c.is_ascii_alphabetic()) {
            s = raw[..idx].trim_end();
        }
    }
    // Optional trailing numeric offset: -0700, -07:00, +09, Z (RFC3339 uses T).
    let is_rfc = s.contains('T');
    let (main, offset_opt, zulu) = if is_rfc {
        if let Some(stripped) = s.strip_suffix('Z') {
            (stripped.to_string(), Some(0), true)
        } else {
            // Find +/- offset after the time part.
            let tpos = s.find('T').unwrap_or(0);
            let mut found: Option<(usize, i64)> = None;
            for (i, c) in s.char_indices().skip(tpos + 1) {
                if c == '+' || c == '-' {
                    let tail = &s[i + 1..];
                    let digits: String = tail.chars().filter(|c| c.is_ascii_digit()).collect();
                    if digits.len() >= 2 {
                        let sign: i64 = if c == '-' { -1 } else { 1 };
                        let oh: i64 = digits[..2].parse().ok()?;
                        let om: i64 = if digits.len() >= 4 { digits[2..4].parse().ok()? } else { 0 };
                        found = Some((i, sign * (oh * 3600 + om * 60)));
                    }
                    break;
                }
            }
            match found {
                Some((i, off)) => (s[..i].to_string(), Some(off), false),
                None => (s.to_string(), None, false),
            }
        }
    } else {
        // Space layout may end with -0700 / -07:00 after the seconds.
        let mut off: Option<i64> = None;
        let mut main_s = s.to_string();
        if let Some(idx) = s.rfind(|c| c == '+' || c == '-') {
            // Only treat as offset when the tail is all digits/colons and
            // there's a space-separated time before it (avoid date dashes).
            let tail = &s[idx + 1..];
            let cleaned: String = tail.chars().filter(|c| c.is_ascii_digit()).collect();
            if (cleaned.len() == 4 || cleaned.len() == 2)
                && tail.chars().all(|c| c.is_ascii_digit() || c == ':')
                && s[..idx].contains(' ')
            {
                let sign: i64 = if s.as_bytes()[idx] == b'-' { -1 } else { 1 };
                let oh: i64 = cleaned[..2].parse().ok()?;
                let om: i64 = if cleaned.len() == 4 { cleaned[2..4].parse().ok()? } else { 0 };
                off = Some(sign * (oh * 3600 + om * 60));
                main_s = s[..idx].trim_end().to_string();
            }
        }
        (main_s, off, false)
    };

    let (date_part, time_part) = if is_rfc {
        let tp = main.find('T')?;
        (&main[..tp], &main[tp + 1..])
    } else {
        let sp = main.find(' ')?;
        (&main[..sp], &main[sp + 1..])
    };
    let dparts = parse_ints(date_part, &[4, 2, 2])?;
    let (time_clean, frac) = split_frac(time_part);
    let tparts = parse_ints(time_clean, &[2, 2, 2])?;
    let wall_epoch = epoch_from_civil_utc(dparts[0], dparts[1], dparts[2], tparts[0], tparts[1], tparts[2]);
    match offset_opt {
        Some(off) => Some(ParsedTs { epoch: wall_epoch - off, offset: off, frac, zulu }),
        None => {
            // Layout "2006-01-02 15:04:05" in UTC, then .Local().
            let off = local_offset(wall_epoch);
            Some(ParsedTs { epoch: wall_epoch, offset: off, frac, zulu: false })
        }
    }
}

/// Go `parseSQLiteTimestamp(ts).Format(...)`-equivalent RFC3339 JSON.
pub fn sqlite_ts_to_rfc3339(raw: &str) -> String {
    match parse_sqlite_timestamp(raw) {
        Some(p) => format_rfc3339_at(p.epoch, p.offset, &p.frac, p.zulu),
        None => "0001-01-01T00:00:00Z".to_string(),
    }
}

fn sqlite_ts_hms_local(raw: &str) -> String {
    match parse_sqlite_timestamp(raw) {
        Some(p) => {
            let (_, _, _, h, mi, s) = civil_from_epoch(p.epoch + p.offset);
            format!("{h:02}:{mi:02}:{s:02}")
        }
        None => "00:00:00".to_string(),
    }
}

// ---------------------------------------------------------------------------
// JSON types (mirror internal/model/types.go)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttemptRecord {
    pub ordinal: i64,
    pub provider: String,
    pub model: String,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub status_code: i64,
    pub duration_ms: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error_summary: String,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}
fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

#[derive(Debug, Clone, Serialize)]
pub struct RequestMetric {
    pub id: i64,
    pub timestamp: String,
    pub date: String,
    pub hour: String,
    pub client: String,
    pub requested_model: String,
    pub provider: String,
    pub model: String,
    pub prompt_tokens: i64,
    pub uncached_input_tokens: i64,
    pub completion_tokens: i64,
    pub reasoning_tokens: i64,
    pub total_tokens: i64,
    pub cached_tokens: i64,
    pub cache_hit: bool,
    pub duration_ms: i64,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub ttft_ms: i64,
    #[serde(skip_serializing_if = "is_zero_f64")]
    pub output_tps: f64,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub status_code: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source: String,
    pub success: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error_msg: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<AttemptRecord>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub modality: String,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub media_count: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub task_id: String,
}

/// Go `computeOutputTPS`.
pub fn compute_output_tps(completion_tokens: i64, duration_ms: i64, ttft_ms: i64) -> f64 {
    if completion_tokens <= 0 || ttft_ms <= 0 {
        return 0.0;
    }
    let gen_ms = duration_ms - ttft_ms;
    if gen_ms < 200 {
        return 0.0;
    }
    completion_tokens as f64 * 1000.0 / gen_ms as f64
}

/// Go `populateDerivedMetricFields`.
fn finalize_metric(mut r: RequestMetric) -> RequestMetric {
    r.total_tokens = r.prompt_tokens + r.completion_tokens;
    let mut uncached = r.prompt_tokens - r.cached_tokens;
    if uncached < 0 {
        uncached = 0;
    }
    r.uncached_input_tokens = uncached;
    if r.status_code == 0 {
        r.status_code = if r.success { 200 } else { 500 };
    }
    if r.source.is_empty() {
        r.source = "gateway".to_string();
    }
    r.output_tps = compute_output_tps(r.completion_tokens, r.duration_ms, r.ttft_ms);
    r
}

fn row_to_metric(
    row: &rusqlite::Row<'_>,
    with_attempts_modality: bool,
) -> rusqlite::Result<RequestMetric> {
    let ts_raw: String = row.get(1)?;
    let cache_hit: i64 = row.get(11)?;
    let success: i64 = row.get(14)?;
    let mut attempts: Vec<AttemptRecord> = Vec::new();
    let mut modality = String::new();
    let mut media_count: i64 = 0;
    let mut task_id = String::new();
    if with_attempts_modality {
        let attempts_raw: String = row.get(19).unwrap_or_default();
        if !attempts_raw.is_empty() {
            if let Ok(parsed) = serde_json::from_str::<Vec<AttemptRecord>>(&attempts_raw) {
                if !parsed.is_empty() {
                    attempts = parsed;
                }
            }
        }
        modality = row.get(20).unwrap_or_default();
        media_count = row.get(21).unwrap_or_default();
        task_id = row.get(22).unwrap_or_default();
    }
    Ok(finalize_metric(RequestMetric {
        id: row.get(0)?,
        timestamp: sqlite_ts_to_rfc3339(&ts_raw),
        date: row.get(2)?,
        hour: row.get(3)?,
        client: row.get(4)?,
        requested_model: row.get(5)?,
        provider: row.get(6)?,
        model: row.get(7)?,
        prompt_tokens: row.get(8)?,
        uncached_input_tokens: 0,
        completion_tokens: row.get(9)?,
        reasoning_tokens: row.get(12)?,
        total_tokens: 0,
        cached_tokens: row.get(10)?,
        cache_hit: cache_hit == 1,
        duration_ms: row.get(13)?,
        ttft_ms: row.get(16)?,
        output_tps: 0.0,
        status_code: row.get(17)?,
        source: row.get(18)?,
        success: success == 1,
        error_msg: row.get(15)?,
        attempts,
        modality,
        media_count,
        task_id,
    }))
}

#[derive(Debug, Clone, Serialize)]
pub struct LogsQueryResult {
    pub total: i64,
    pub page: i64,
    pub page_size: i64,
    pub items: Vec<RequestMetric>,
    pub clients: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct UsageSummary {
    pub total_requests: i64,
    pub success_requests: i64,
    pub success_rate: f64,
    pub total_tokens: i64,
    pub prompt_tokens: i64,
    pub uncached_input_tokens: i64,
    pub completion_tokens: i64,
    pub cached_tokens: i64,
    pub reasoning_tokens: i64,
    pub cache_hit_rate: f64,
    pub avg_tps: f64,
    pub avg_ttft_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct UsageSeriesPoint {
    pub label: String,
    pub requests: i64,
    pub success_requests: i64,
    pub success_rate: f64,
    pub tokens: i64,
    pub prompt_tokens: i64,
    pub cached_tokens: i64,
    pub cache_hit_rate: f64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ClientUsageStat {
    pub client: String,
    pub requests: i64,
    pub success_requests: i64,
    pub success_rate: f64,
    pub total_tokens: i64,
    pub prompt_tokens: i64,
    pub cached_tokens: i64,
    pub cache_hit_rate: f64,
    pub avg_tps: f64,
    pub avg_ttft_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ProviderUsageStat {
    pub provider: String,
    pub requests: i64,
    pub success_requests: i64,
    pub success_rate: f64,
    pub total_tokens: i64,
    pub prompt_tokens: i64,
    pub cached_tokens: i64,
    pub cache_hit_rate: f64,
    pub avg_tps: f64,
    pub avg_ttft_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ModelUsageStat {
    pub model: String,
    pub requests: i64,
    pub success_requests: i64,
    pub success_rate: f64,
    pub total_tokens: i64,
    pub prompt_tokens: i64,
    pub cached_tokens: i64,
    pub cache_hit_rate: f64,
    pub avg_tps: f64,
    pub avg_ttft_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct LogsAnalyticsFilters {
    pub clients: Vec<String>,
    pub providers: Vec<String>,
    pub models: Vec<String>,
    pub status_codes: Vec<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogsAnalyticsResult {
    pub summary: UsageSummary,
    pub series: Vec<UsageSeriesPoint>,
    pub clients: Vec<ClientUsageStat>,
    pub providers: Vec<ProviderUsageStat>,
    pub models: Vec<ModelUsageStat>,
    pub filters: LogsAnalyticsFilters,
}

#[derive(Debug, Clone, Serialize)]
pub struct DailySummary {
    pub date: String,
    pub total_calls: i64,
    pub success_calls: i64,
    pub success_rate: f64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cached_tokens: i64,
    pub cache_hits: i64,
    pub cache_hit_rate: f64,
    pub total_tokens: i64,
    pub avg_latency_ms: i64,
    pub by_provider: BTreeMap<String, i64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct HourlyPoint {
    pub hour: String,
    pub total_calls: i64,
    pub total_tokens: i64,
    pub cached_tokens: i64,
    pub avg_latency_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderHealth {
    pub name: String,
    #[serde(rename = "type")]
    pub provider_type: String,
    pub active: bool,
    pub status: String,
    pub total_calls: i64,
    pub success_calls: i64,
    pub success_rate: f64,
    pub cached_tokens: i64,
    pub cache_hits: i64,
    pub cache_hit_rate: f64,
    pub avg_latency_ms: i64,
    pub last_latency_ms: i64,
    pub last_check: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub last_error: String,
    pub models: Vec<String>,
    #[serde(skip_serializing_if = "is_false")]
    pub frozen: bool,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub frozen_remaining_ms: i64,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub frozen_until_unix_ms: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub frozen_reason: String,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub frozen_level: i64,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Serialize)]
pub struct ChartPoint {
    pub prompt_tokens: i64,
    pub failed_calls: i64,
    pub duration_sum_ms: i64,
    pub timed_calls: i64,
    pub label: String,
    pub total_calls: i64,
    pub total_tokens: i64,
    pub cached_tokens: i64,
    pub avg_latency_ms: i64,
    pub by_provider: BTreeMap<String, i64>,
    pub by_model: BTreeMap<String, i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChartData {
    pub range: String,
    pub points: Vec<ChartPoint>,
    pub all_providers: Vec<String>,
    pub all_models: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SetupActivity {
    pub playground_succeeded: bool,
    pub client_succeeded: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DashboardData {
    pub prompt_tokens_today: i64,
    pub gateway_requests: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup_activity: Option<SetupActivity>,
    pub total_requests: i64,
    pub total_tokens: i64,
    pub requests_today: i64,
    pub tokens_today: i64,
    pub cached_tokens_today: i64,
    pub cached_tokens: i64,
    pub reasoning_tokens: i64,
    pub cache_hits: i64,
    pub cache_hit_rate: f64,
    pub avg_latency_ms: i64,
    pub success_rate: f64,
    pub providers: Vec<ProviderHealth>,
    pub daily_stats: Vec<DailySummary>,
    pub hourly_stats: Vec<HourlyPoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chart: Option<ChartData>,
    pub recent_logs: Vec<RequestMetric>,
}

// ---------------------------------------------------------------------------
// Model-status lookup helpers (config.LookupModelStatus mirror)
// ---------------------------------------------------------------------------

/// Go `LookupModelStatus` over a status map.
pub fn lookup_model_status<'a>(
    status: &'a BTreeMap<String, ModelHealth>,
    candidates: &[&str],
) -> Option<&'a ModelHealth> {
    if status.is_empty() {
        return None;
    }
    for raw in candidates {
        if raw.is_empty() {
            continue;
        }
        if let Some(st) = status.get(*raw) {
            return Some(st);
        }
        let trimmed = raw.trim();
        if trimmed != *raw {
            if let Some(st) = status.get(trimmed) {
                return Some(st);
            }
        }
        let norm = normalize_model_id(trimmed);
        if !norm.is_empty() && norm != trimmed {
            if let Some(st) = status.get(norm.as_str()) {
                return Some(st);
            }
        }
        let lower = trimmed.to_lowercase();
        if lower != trimmed {
            if let Some(st) = status.get(lower.as_str()) {
                return Some(st);
            }
        }
        if !norm.is_empty() {
            let lower_norm = norm.to_lowercase();
            if lower_norm != norm {
                if let Some(st) = status.get(lower_norm.as_str()) {
                    return Some(st);
                }
            }
        }
        // BTreeMap iteration is key-sorted, matching Go's smallest-key tiebreak.
        let mut trim_match: Option<(&String, &ModelHealth)> = None;
        let mut norm_match: Option<(&String, &ModelHealth)> = None;
        for (k, st) in status.iter() {
            if k.trim().eq_ignore_ascii_case(trimmed) {
                if trim_match.map(|(bk, _)| k < bk).unwrap_or(true) {
                    trim_match = Some((k, st));
                }
                continue;
            }
            if !norm.is_empty() && normalize_model_id(k.trim()).eq_ignore_ascii_case(&norm) {
                if norm_match.map(|(bk, _)| k < bk).unwrap_or(true) {
                    norm_match = Some((k, st));
                }
            }
        }
        if let Some((_, st)) = trim_match {
            return Some(st);
        }
        if let Some((_, st)) = norm_match {
            return Some(st);
        }
    }
    None
}

fn serving_disabled_for_model(st: &ModelHealth, model_name: &str) -> bool {
    if is_supported_multimodal_model_name(model_name) {
        st.disabled
    } else {
        st.disabled || !st.available
    }
}

/// Go `isProviderModelDisabled` (routes_api.go:122) over ProviderFull.
pub fn provider_model_disabled(p: &ProviderFull, model_name: &str) -> bool {
    let Some(status) = &p.model_status else { return false };
    if let Some(st) = status.get(model_name) {
        if serving_disabled_for_model(st, model_name) {
            return true;
        }
    }
    let clean = normalize_model_id(model_name);
    for (k, st) in status.iter() {
        if serving_disabled_for_model(st, model_name)
            && (k.eq_ignore_ascii_case(model_name) || normalize_model_id(k) == clean)
        {
            return true;
        }
    }
    false
}

/// Go `isProviderModelVerifiedAvailable` (server.go:1545).
pub fn verified_available(p: &ProviderFull, model_name: &str) -> bool {
    let Some(status) = &p.model_status else { return false };
    match lookup_model_status(status, &[model_name]) {
        Some(st) => st.available && !st.disabled,
        None => false,
    }
}

/// Go `deriveProviderHealthFromModelStatus` (metrics.go:1548).
pub fn derive_provider_health(p: &ProviderFull) -> ProviderHealth {
    let mut hp = ProviderHealth {
        name: p.name.clone(),
        provider_type: p.provider_type.clone(),
        active: false,
        status: "idle".to_string(),
        total_calls: 0,
        success_calls: 0,
        success_rate: 100.0,
        cached_tokens: 0,
        cache_hits: 0,
        cache_hit_rate: 0.0,
        avg_latency_ms: 0,
        last_latency_ms: 0,
        last_check: "-".to_string(),
        last_error: String::new(),
        models: p.models.clone(),
        frozen: false,
        frozen_remaining_ms: 0,
        frozen_until_unix_ms: 0,
        frozen_reason: String::new(),
        frozen_level: 0,
    };
    let Some(status) = &p.model_status else { return hp };
    if status.is_empty() || p.models.is_empty() {
        return hp;
    }
    let mut any_healthy = false;
    let mut any_error = false;
    let mut any_untested_chat = false;
    let mut min_healthy_lat: i64 = 0;
    let mut latest_err = String::new();
    let mut latest_updated: i64 = 0;
    let mut latest_err_updated: i64 = 0;
    for mdl in &p.models {
        let Some(st) = status.get(mdl) else {
            if is_chat_capable_model_name(mdl) {
                any_untested_chat = true;
            }
            continue;
        };
        if st.disabled {
            continue;
        }
        if st.updated_at > latest_updated {
            latest_updated = st.updated_at;
        }
        if st.available {
            any_healthy = true;
            if st.latency_ms > 0 && (min_healthy_lat == 0 || st.latency_ms < min_healthy_lat) {
                min_healthy_lat = st.latency_ms;
            }
        } else {
            any_error = true;
            if !st.error.is_empty() && (latest_err.is_empty() || st.updated_at >= latest_err_updated) {
                latest_err = st.error.clone();
                latest_err_updated = st.updated_at;
            }
        }
    }
    if any_healthy {
        hp.status = "healthy".to_string();
        hp.last_latency_ms = min_healthy_lat;
        hp.last_error.clear();
    } else if any_error && !any_untested_chat {
        hp.status = "degraded".to_string();
        hp.last_error = latest_err;
    }
    if latest_updated > 0 {
        hp.last_check = format_hms_local(latest_updated);
    }
    hp
}

/// Go `warmupHealthMap` query: per-provider aggregates from request rows.
fn warmup_health_map(conn: &Connection) -> HashMap<String, ProviderHealth> {
    let mut map: HashMap<String, ProviderHealth> = HashMap::new();
    let mut stmt = match conn.prepare(
        r#"WITH ranked AS (
             SELECT provider, success, cached_tokens, cache_hit, duration_ms, timestamp, error_msg,
                    ROW_NUMBER() OVER (PARTITION BY provider ORDER BY timestamp DESC, id DESC) AS recent,
                    ROW_NUMBER() OVER (PARTITION BY provider, success ORDER BY timestamp DESC, id DESC) AS recent_result
             FROM requests WHERE COALESCE(source, 'gateway') != 'session_log' AND provider != ''
         )
         SELECT provider, COUNT(*), SUM(CASE WHEN success=1 THEN 1 ELSE 0 END),
                COALESCE(SUM(cached_tokens), 0), COALESCE(SUM(cache_hit), 0),
                CAST(COALESCE(AVG(CASE WHEN success=1 THEN duration_ms END), 0) AS INTEGER),
                MAX(timestamp), MAX(CASE WHEN recent=1 THEN success END),
                COALESCE(MAX(CASE WHEN recent=1 AND success=0 THEN error_msg END), ''),
                COALESCE(MAX(CASE WHEN recent_result=1 AND success=1 THEN duration_ms END), 0)
         FROM ranked
         GROUP BY provider"#,
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[lapwingd] warmup health prepare failed: {e}");
            return map;
        }
    };
    let rows = match stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2).unwrap_or(0),
            row.get::<_, i64>(3).unwrap_or(0),
            row.get::<_, i64>(4).unwrap_or(0),
            row.get::<_, i64>(5).unwrap_or(0),
            row.get::<_, String>(6).unwrap_or_default(),
            row.get::<_, i64>(7).unwrap_or(0),
            row.get::<_, String>(8).unwrap_or_default(),
            row.get::<_, i64>(9).unwrap_or(0),
        ))
    }) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[lapwingd] warmup health query failed: {e}");
            return map;
        }
    };
    for r in rows {
        let r = match r {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[lapwingd] warmup health row failed: {e}");
                continue;
            }
        };
        let (prov, total, success, cached, hits, avg_lat, last_raw, last_success, last_error, last_lat) = r;
        let mut rate = 100.0f64;
        let mut cache_rate = 0.0f64;
        if total > 0 {
            rate = success as f64 * 100.0 / total as f64;
            cache_rate = hits as f64 * 100.0 / total as f64;
        }
        map.insert(
            prov.clone(),
            ProviderHealth {
                name: prov,
                provider_type: String::new(),
                active: false,
                status: if last_success == 1 { "healthy" } else { "degraded" }.to_string(),
                total_calls: total,
                success_calls: success,
                success_rate: rate,
                cached_tokens: cached,
                cache_hits: hits,
                cache_hit_rate: cache_rate,
                avg_latency_ms: avg_lat,
                last_latency_ms: last_lat,
                last_check: sqlite_ts_hms_local(&last_raw),
                last_error,
                models: Vec::new(),
                frozen: false,
                frozen_remaining_ms: 0,
                frozen_until_unix_ms: 0,
                frozen_reason: String::new(),
                frozen_level: 0,
            },
        );
    }
    map
}

// ---------------------------------------------------------------------------
// Where-clause builder (Go buildLogsWhereClause)
// ---------------------------------------------------------------------------

fn append_where(base: &str, cond: &str) -> String {
    if base.trim().is_empty() {
        format!(" WHERE {cond}")
    } else {
        format!("{base} AND {cond}")
    }
}

/// Exact mirror of upstream `f5b3305` `knownAgentClients` (`internal/metrics/metrics.go:912`).
pub const KNOWN_AGENT_CLIENTS: &[&str] = &[
    "Claude Code",
    "Codex",
    "Antigravity",
    "OpenCode",
    "OpenClaw",
    "Hermes Agent",
    "Pi",
];

fn canonical_agent_client(client: &str) -> Option<&'static str> {
    let trimmed = client.trim();
    KNOWN_AGENT_CLIENTS
        .iter()
        .copied()
        .find(|known| trimmed.eq_ignore_ascii_case(known))
}

fn normalize_client_filter_list(raw: &[String]) -> Vec<String> {
    let mut seen: HashSet<&'static str> = HashSet::with_capacity(KNOWN_AGENT_CLIENTS.len());
    let mut out: Vec<String> = Vec::with_capacity(KNOWN_AGENT_CLIENTS.len() + 1);
    let mut has_other = false;
    for c in raw {
        let trimmed = c.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(canonical) = canonical_agent_client(trimmed) {
            if seen.insert(canonical) {
                out.push(canonical.to_string());
            }
            continue;
        }
        has_other = true;
    }
    if has_other {
        out.push("Other".to_string());
    }
    out
}

pub struct LogFilters<'a> {
    pub client: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub status: &'a str,
    pub status_code: &'a str,
    pub modality: &'a str,
    pub time_range: &'a str,
    pub keyword: &'a str,
}

fn build_where(f: &LogFilters<'_>) -> (String, Vec<Value>) {
    let mut clauses: Vec<String> = vec!["COALESCE(source, 'gateway') != 'session_log'".to_string()];
    let mut args: Vec<Value> = Vec::new();
    match f.time_range.trim().to_lowercase().as_str() {
        "today" => clauses.push("date = date('now', 'localtime')".to_string()),
        "1h" => clauses.push("timestamp >= datetime('now', '-1 hours')".to_string()),
        "24h" => clauses.push("timestamp >= datetime('now', '-24 hours')".to_string()),
        "7d" => clauses.push("timestamp >= datetime('now', '-7 days')".to_string()),
        "30d" => clauses.push("timestamp >= datetime('now', '-30 days')".to_string()),
        _ => {}
    }
    if !f.client.is_empty() && f.client != "all" {
        if f.client.trim().eq_ignore_ascii_case("other") {
            let placeholders = vec!["?"; KNOWN_AGENT_CLIENTS.len()].join(", ");
            for known in KNOWN_AGENT_CLIENTS {
                args.push(Value::Text(known.to_ascii_lowercase()));
            }
            clauses.push(format!(
                "LOWER(COALESCE(client, '')) NOT IN ({placeholders})"
            ));
        } else {
            clauses.push("client = ?".to_string());
            args.push(Value::Text(f.client.to_string()));
        }
    }
    if !f.provider.is_empty() && f.provider != "all" {
        clauses.push("provider = ?".to_string());
        args.push(Value::Text(f.provider.to_string()));
    }
    if !f.model.is_empty() && f.model != "all" {
        clauses.push("(model = ? OR requested_model = ?)".to_string());
        args.push(Value::Text(f.model.to_string()));
        args.push(Value::Text(f.model.to_string()));
    }
    match f.status {
        "success" | "200" => clauses.push("success = 1".to_string()),
        "failed" | "error" => clauses.push("success = 0".to_string()),
        _ => {}
    }
    let sc = f.status_code.trim().to_lowercase();
    if !sc.is_empty() && sc != "all" {
        match sc.as_str() {
            "2xx" => clauses.push(
                "((status_code BETWEEN 200 AND 299) OR (COALESCE(status_code, 0) = 0 AND success = 1))"
                    .to_string(),
            ),
            "4xx" => clauses.push("(status_code BETWEEN 400 AND 499)".to_string()),
            "5xx" => clauses.push(
                "((status_code BETWEEN 500 AND 599) OR (COALESCE(status_code, 0) = 0 AND success = 0))"
                    .to_string(),
            ),
            "success" => clauses.push("success = 1".to_string()),
            "failed" | "error" => clauses.push("success = 0".to_string()),
            _ => {
                if let Ok(code) = sc.parse::<i64>() {
                    if code > 0 {
                        clauses.push(
                            "COALESCE(NULLIF(status_code, 0), CASE WHEN success=1 THEN 200 ELSE 500 END) = ?"
                                .to_string(),
                        );
                        args.push(Value::Integer(code));
                    }
                }
            }
        }
    }
    let kw = f.keyword.trim();
    if !kw.is_empty() {
        let pat = format!("%{kw}%");
        clauses.push(
            "(CAST(id AS TEXT) LIKE ? OR model LIKE ? OR requested_model LIKE ? OR error_msg LIKE ? OR client LIKE ?)"
                .to_string(),
        );
        for _ in 0..5 {
            args.push(Value::Text(pat.clone()));
        }
    }
    let mut where_sql = format!(" WHERE {}", clauses.join(" AND "));
    let mf = f.modality.trim().to_lowercase();
    if !mf.is_empty() && mf != "all" {
        where_sql = append_where(&where_sql, "COALESCE(NULLIF(modality, ''), 'chat') = ?");
        args.push(Value::Text(mf));
    }
    (where_sql, args)
}

// ---------------------------------------------------------------------------
// QueryLogsWithFilters
// ---------------------------------------------------------------------------

pub fn query_logs(pool: &StoragePool, page_in: i64, page_size_in: i64, f: &LogFilters<'_>) -> LogsQueryResult {
    let mut page = page_in;
    let mut page_size = page_size_in;
    if page <= 0 {
        page = 1;
    }
    if page_size <= 0 {
        page_size = 20;
    } else if page_size > 100 {
        page_size = 100;
    }
    let mut res = LogsQueryResult {
        total: 0,
        page,
        page_size,
        items: Vec::new(),
        clients: Vec::new(),
    };
    let (where_sql, args) = build_where(f);
    let time_only = LogFilters {
        client: "",
        provider: "",
        model: "",
        status: "",
        status_code: "",
        modality: "",
        time_range: f.time_range,
        keyword: "",
    };
    let (time_where, time_args) = build_where(&time_only);
    let offset = (page - 1) * page_size;
    let _ = pool.with_reader(|conn| {
        let count_sql = format!("SELECT COUNT(*) FROM requests{where_sql}");
        if let Ok(total) = conn.query_row(&count_sql, params_from_iter(args.iter().cloned()), |r| r.get::<_, i64>(0)) {
            res.total = total;
        }
        let client_sql = format!(
            "SELECT DISTINCT client FROM requests{} ORDER BY client ASC",
            append_where(&time_where, "client IS NOT NULL AND client != ''")
        );
        let mut raw_clients: Vec<String> = Vec::new();
        if let Ok(mut stmt) = conn.prepare(&client_sql) {
            if let Ok(rows) = stmt.query_map(params_from_iter(time_args.iter().cloned()), |r| r.get::<_, String>(0)) {
                for v in rows.flatten() {
                    if !v.is_empty() {
                        raw_clients.push(v);
                    }
                }
            }
        }
        res.clients = normalize_client_filter_list(&raw_clients);
        let query_sql = format!(
            "SELECT id, timestamp, date, hour, COALESCE(client, 'Unknown'), COALESCE(requested_model, ''), provider, model, prompt_tokens, completion_tokens, cached_tokens, cache_hit, reasoning_tokens, duration_ms, success, COALESCE(error_msg, ''), COALESCE(ttft_ms, 0), COALESCE(status_code, 0), COALESCE(NULLIF(source, ''), 'gateway'), COALESCE(attempts_json, ''), COALESCE(NULLIF(modality, ''), 'chat'), COALESCE(media_count, 0), COALESCE(task_id, '') \
             FROM requests {where_sql} ORDER BY timestamp DESC, id DESC LIMIT ? OFFSET ?"
        );
        let mut qargs: Vec<Value> = args.clone();
        qargs.push(Value::Integer(page_size));
        qargs.push(Value::Integer(offset));
        let mut stmt = conn.prepare(&query_sql)?;
        let rows = stmt.query_map(params_from_iter(qargs.iter().cloned()), |row| {
            row_to_metric(row, true)
        })?;
        for r in rows.flatten() {
            res.items.push(r);
        }
        Ok(())
    });
    res
}

// ---------------------------------------------------------------------------
// QueryLogsAnalytics
// ---------------------------------------------------------------------------

pub fn setup_activity(pool: &StoragePool) -> (bool, bool) {
    let mut out = (false, false);
    let _ = pool.with_reader(|conn| {
        if let Ok((pg, cl)) = conn.query_row(
            "SELECT COALESCE(MAX(CASE WHEN success=1 AND source='gateway' AND client='playground' THEN 1 ELSE 0 END), 0), \
                    COALESCE(MAX(CASE WHEN success=1 AND source='gateway' AND client NOT IN \
                        ('playground', 'health_check', 'provider_test', 'model_test') THEN 1 ELSE 0 END), 0) \
             FROM requests WHERE COALESCE(source, 'gateway') != 'session_log'",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        ) {
            out = (pg == 1, cl == 1);
        }
        Ok(())
    });
    out
}

pub fn query_logs_analytics(pool: &StoragePool, f: &LogFilters<'_>) -> LogsAnalyticsResult {
    let mut res = LogsAnalyticsResult {
        summary: UsageSummary::default(),
        series: Vec::new(),
        clients: Vec::new(),
        providers: Vec::new(),
        models: Vec::new(),
        filters: LogsAnalyticsFilters {
            clients: Vec::new(),
            providers: Vec::new(),
            models: Vec::new(),
            status_codes: Vec::new(),
        },
    };
    // Time-range-only filters (Go step 1).
    let time_only = LogFilters {
        client: "",
        provider: "",
        model: "",
        status: "",
        status_code: "",
        modality: "",
        time_range: f.time_range,
        keyword: "",
    };
    let (time_where, time_args) = build_where(&time_only);
    let (where_sql, args) = build_where(f);

    let _ = pool.with_reader(|conn| {
        // Filters.
        let distinct = |sql: &str, pargs: &[Value]| -> Vec<Value> {
            let mut vals = Vec::new();
            if let Ok(mut stmt) = conn.prepare(sql) {
                if let Ok(rows) = stmt.query_map(params_from_iter(pargs.iter().cloned()), |r| {
                    r.get::<_, Value>(0)
                }) {
                    for v in rows.flatten() {
                        vals.push(v);
                    }
                }
            }
            vals
        };
        let mut raw_clients: Vec<String> = Vec::new();
        for v in distinct(
            &format!(
                "SELECT DISTINCT client FROM requests{} ORDER BY client ASC",
                append_where(&time_where, "client IS NOT NULL AND client != ''")
            ),
            &time_args,
        ) {
            if let Value::Text(s) = v {
                if !s.is_empty() {
                    raw_clients.push(s);
                }
            }
        }
        res.filters.clients = normalize_client_filter_list(&raw_clients);
        for v in distinct(
            &format!(
                "SELECT DISTINCT provider FROM requests{} ORDER BY provider ASC",
                append_where(&time_where, "provider IS NOT NULL AND provider != ''")
            ),
            &time_args,
        ) {
            if let Value::Text(s) = v {
                if !s.is_empty() {
                    res.filters.providers.push(s);
                }
            }
        }
        let mut model_set: HashSet<String> = HashSet::new();
        for v in distinct(
            &format!(
                "SELECT DISTINCT model FROM requests{} ORDER BY model ASC",
                append_where(&time_where, "model IS NOT NULL AND model != ''")
            ),
            &time_args,
        ) {
            if let Value::Text(s) = v {
                if !s.is_empty() && model_set.insert(s.clone()) {
                    res.filters.models.push(s);
                }
            }
        }
        for v in distinct(
            &format!(
                "SELECT DISTINCT requested_model FROM requests{} ORDER BY requested_model ASC",
                append_where(&time_where, "requested_model IS NOT NULL AND requested_model != ''")
            ),
            &time_args,
        ) {
            if let Value::Text(s) = v {
                if !s.is_empty() && model_set.insert(s.clone()) {
                    res.filters.models.push(s);
                }
            }
        }
        res.filters.models.sort();
        for v in distinct(
            &format!(
                "SELECT DISTINCT COALESCE(NULLIF(status_code, 0), CASE WHEN success=1 THEN 200 ELSE 500 END) AS sc FROM requests{time_where} ORDER BY sc ASC"
            ),
            &time_args,
        ) {
            if let Value::Integer(code) = v {
                if code > 0 {
                    res.filters.status_codes.push(code);
                }
            }
        }

        // Summary.
        {
            let sql = format!(
                "SELECT COUNT(*), COALESCE(SUM(CASE WHEN success=1 THEN 1 ELSE 0 END), 0), \
                        COALESCE(SUM(total_tokens), 0), COALESCE(SUM(prompt_tokens), 0), \
                        COALESCE(SUM(CASE WHEN prompt_tokens > cached_tokens THEN prompt_tokens - cached_tokens ELSE 0 END), 0), \
                        COALESCE(SUM(completion_tokens), 0), COALESCE(SUM(cached_tokens), 0), \
                        COALESCE(SUM(reasoning_tokens), 0), \
                        COALESCE(SUM(CASE WHEN completion_tokens > 0 AND ttft_ms > 0 AND (duration_ms - ttft_ms) >= 200 THEN completion_tokens ELSE 0 END), 0), \
                        COALESCE(SUM(CASE WHEN completion_tokens > 0 AND ttft_ms > 0 AND (duration_ms - ttft_ms) >= 200 THEN (duration_ms - ttft_ms) ELSE 0 END), 0), \
                        COALESCE(AVG(CASE WHEN ttft_ms > 0 THEN ttft_ms END), 0.0) \
                 FROM requests{where_sql}"
            );
            if let Ok(row) = conn.query_row(&sql, params_from_iter(args.iter().cloned()), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, f64>(10)?,
                ))
            }) {
                let (total, succ, toks, prompt, uncached, completion, cached, reasoning, valid_out, valid_gen, avg_ttft) = row;
                res.summary.total_requests = total;
                res.summary.success_requests = succ;
                res.summary.total_tokens = toks;
                res.summary.prompt_tokens = prompt;
                res.summary.uncached_input_tokens = uncached;
                res.summary.completion_tokens = completion;
                res.summary.cached_tokens = cached;
                res.summary.reasoning_tokens = reasoning;
                if res.summary.total_requests > 0 {
                    res.summary.success_rate =
                        res.summary.success_requests as f64 * 100.0 / res.summary.total_requests as f64;
                }
                if res.summary.prompt_tokens > 0 {
                    res.summary.cache_hit_rate =
                        res.summary.cached_tokens as f64 * 100.0 / res.summary.prompt_tokens as f64;
                }
                if valid_out > 0 && valid_gen > 0 {
                    res.summary.avg_tps = valid_out as f64 * 1000.0 / valid_gen as f64;
                }
                res.summary.avg_ttft_ms = avg_ttft.round() as i64;
            }
        }

        // Series slots.
        let now = now_epoch();
        let hour_start = current_hour_start(now);
        let norm_range = f.time_range.trim().to_lowercase();
        let (bucket_expr, mut slot_keys, mut point_map): (&str, Vec<String>, HashMap<String, UsageSeriesPoint>) =
            match norm_range.as_str() {
                "today" => {
                    let mut keys = Vec::new();
                    let mut map = HashMap::new();
                    for h in 0..=local_hour_of(now) {
                        let lbl = format!("{h:02}:00");
                        keys.push(lbl.clone());
                        map.insert(lbl.clone(), UsageSeriesPoint { label: lbl, ..Default::default() });
                    }
                    ("COALESCE(strftime('%H:00', timestamp, 'localtime'), hour)", keys, map)
                }
                "24h" => {
                    let mut keys = Vec::new();
                    let mut map = HashMap::new();
                    for i in (0..=23).rev() {
                        let t = hour_start - i * 3600;
                        let key = format_local_slot(t);
                        let lbl = format!("{:02}:00", local_parts(t).3);
                        keys.push(key.clone());
                        map.insert(key, UsageSeriesPoint { label: lbl, ..Default::default() });
                    }
                    ("COALESCE(strftime('%Y-%m-%d %H:00', timestamp, 'localtime'), date || ' ' || hour)", keys, map)
                }
                "1h" => {
                    let mut keys = Vec::new();
                    let mut map = HashMap::new();
                    let start_hour = current_hour_start(now - 3600);
                    let mut t = start_hour;
                    while t <= hour_start {
                        let key = format_local_slot(t);
                        let lbl = format!("{:02}:00", local_parts(t).3);
                        keys.push(key.clone());
                        map.insert(key, UsageSeriesPoint { label: lbl, ..Default::default() });
                        t += 3600;
                    }
                    ("COALESCE(strftime('%Y-%m-%d %H:00', timestamp, 'localtime'), date || ' ' || hour)", keys, map)
                }
                "7d" | "30d" => {
                    let days = if norm_range == "7d" { 7 } else { 30 };
                    let mut keys = Vec::new();
                    let mut map = HashMap::new();
                    for i in (0..days).rev() {
                        let lbl = format_local_date(now - i * 86_400);
                        keys.push(lbl.clone());
                        map.insert(lbl.clone(), UsageSeriesPoint { label: lbl, ..Default::default() });
                    }
                    ("COALESCE(strftime('%Y-%m-%d', timestamp, 'localtime'), date)", keys, map)
                }
                _ => ("COALESCE(strftime('%Y-%m-%d', timestamp, 'localtime'), date)", Vec::new(), HashMap::new()),
            };

        let series_sql = format!(
            "SELECT {bucket_expr} AS bucket, COUNT(*), COALESCE(SUM(CASE WHEN success=1 THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(total_tokens), 0), COALESCE(SUM(prompt_tokens), 0), COALESCE(SUM(cached_tokens), 0) \
             FROM requests {where_sql} GROUP BY bucket ORDER BY bucket ASC"
        );
        let mut extra = false;
        if let Ok(mut stmt) = conn.prepare(&series_sql) {
            if let Ok(rows) = stmt.query_map(params_from_iter(args.iter().cloned()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            }) {
                for row in rows.flatten() {
                    let (bucket, reqs, succ_reqs, toks, prompt_toks, cached_toks) = row;
                    let pt = point_map.entry(bucket.clone()).or_insert_with(|| {
                        extra = true;
                        let lbl = if (norm_range == "24h" || norm_range == "1h") && bucket.len() >= 16 {
                            bucket[11..16].to_string()
                        } else {
                            bucket.clone()
                        };
                        UsageSeriesPoint { label: lbl, ..Default::default() }
                    });
                    if !slot_keys.contains(&bucket) {
                        slot_keys.push(bucket);
                    }
                    pt.requests += reqs;
                    pt.success_requests += succ_reqs;
                    pt.tokens += toks;
                    pt.prompt_tokens += prompt_toks;
                    pt.cached_tokens += cached_toks;
                }
            }
        }
        if extra {
            slot_keys.sort();
        }
        for key in &slot_keys {
            if let Some(mut pt) = point_map.get(key).cloned() {
                if pt.requests > 0 {
                    pt.success_rate = pt.success_requests as f64 * 100.0 / pt.requests as f64;
                }
                if pt.prompt_tokens > 0 {
                    pt.cache_hit_rate = pt.cached_tokens as f64 * 100.0 / pt.prompt_tokens as f64;
                }
                res.series.push(pt);
            }
        }

        // Client (Agent/harness) rollups — exact mirror of upstream `f5b3305`.
        {
            let sql = format!(
                "SELECT COALESCE(NULLIF(client, ''), 'Other'), COUNT(*), COALESCE(SUM(CASE WHEN success=1 THEN 1 ELSE 0 END), 0), \
                        COALESCE(SUM(total_tokens), 0), COALESCE(SUM(prompt_tokens), 0), COALESCE(SUM(cached_tokens), 0), \
                        COALESCE(SUM(CASE WHEN completion_tokens > 0 AND ttft_ms > 0 AND (duration_ms - ttft_ms) >= 200 THEN completion_tokens ELSE 0 END), 0), \
                        COALESCE(SUM(CASE WHEN completion_tokens > 0 AND ttft_ms > 0 AND (duration_ms - ttft_ms) >= 200 THEN (duration_ms - ttft_ms) ELSE 0 END), 0), \
                        COALESCE(AVG(CASE WHEN ttft_ms > 0 THEN ttft_ms END), 0.0) \
                 FROM requests {where_sql} \
                 GROUP BY COALESCE(NULLIF(client, ''), 'Other') \
                 ORDER BY COUNT(*) DESC, COALESCE(SUM(total_tokens), 0) DESC"
            );
            if let Ok(mut stmt) = conn.prepare(&sql) {
                if let Ok(rows) = stmt.query_map(params_from_iter(args.iter().cloned()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, f64>(8)?,
                    ))
                }) {
                    for row in rows.flatten() {
                        let (client, reqs, succ, toks, prompt, cached, valid_out, valid_gen, avg_ttft) = row;
                        let mut st = ClientUsageStat {
                            client,
                            requests: reqs,
                            success_requests: succ,
                            total_tokens: toks,
                            prompt_tokens: prompt,
                            cached_tokens: cached,
                            ..Default::default()
                        };
                        if st.requests > 0 {
                            st.success_rate = st.success_requests as f64 * 100.0 / st.requests as f64;
                        }
                        if st.prompt_tokens > 0 {
                            st.cache_hit_rate = st.cached_tokens as f64 * 100.0 / st.prompt_tokens as f64;
                        }
                        if valid_out > 0 && valid_gen > 0 {
                            st.avg_tps = valid_out as f64 * 1000.0 / valid_gen as f64;
                        }
                        st.avg_ttft_ms = avg_ttft.round() as i64;
                        res.clients.push(st);
                    }
                }
            }
        }

        // Provider rollups.
        {
            let prov_where = append_where(&where_sql, "provider != ''");
            let sql = format!(
                "SELECT provider, COUNT(*), COALESCE(SUM(CASE WHEN success=1 THEN 1 ELSE 0 END), 0), \
                        COALESCE(SUM(total_tokens), 0), COALESCE(SUM(prompt_tokens), 0), COALESCE(SUM(cached_tokens), 0), \
                        COALESCE(SUM(CASE WHEN completion_tokens > 0 AND ttft_ms > 0 AND (duration_ms - ttft_ms) >= 200 THEN completion_tokens ELSE 0 END), 0), \
                        COALESCE(SUM(CASE WHEN completion_tokens > 0 AND ttft_ms > 0 AND (duration_ms - ttft_ms) >= 200 THEN (duration_ms - ttft_ms) ELSE 0 END), 0), \
                        COALESCE(AVG(CASE WHEN ttft_ms > 0 THEN ttft_ms END), 0.0) \
                 FROM requests {prov_where} GROUP BY provider ORDER BY COUNT(*) DESC, COALESCE(SUM(total_tokens), 0) DESC"
            );
            if let Ok(mut stmt) = conn.prepare(&sql) {
                if let Ok(rows) = stmt.query_map(params_from_iter(args.iter().cloned()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, f64>(8)?,
                    ))
                }) {
                    for row in rows.flatten() {
                        let (provider, reqs, succ, toks, prompt, cached, valid_out, valid_gen, avg_ttft) = row;
                        let mut st = ProviderUsageStat {
                            provider,
                            requests: reqs,
                            success_requests: succ,
                            total_tokens: toks,
                            prompt_tokens: prompt,
                            cached_tokens: cached,
                            ..Default::default()
                        };
                        if st.requests > 0 {
                            st.success_rate = st.success_requests as f64 * 100.0 / st.requests as f64;
                        }
                        if st.prompt_tokens > 0 {
                            st.cache_hit_rate = st.cached_tokens as f64 * 100.0 / st.prompt_tokens as f64;
                        }
                        if valid_out > 0 && valid_gen > 0 {
                            st.avg_tps = valid_out as f64 * 1000.0 / valid_gen as f64;
                        }
                        st.avg_ttft_ms = avg_ttft.round() as i64;
                        res.providers.push(st);
                    }
                }
            }
        }

        // Model rollups.
        {
            let sql = format!(
                "SELECT COALESCE(NULLIF(model, ''), 'unknown'), COUNT(*), COALESCE(SUM(CASE WHEN success=1 THEN 1 ELSE 0 END), 0), \
                        COALESCE(SUM(total_tokens), 0), COALESCE(SUM(prompt_tokens), 0), COALESCE(SUM(cached_tokens), 0), \
                        COALESCE(SUM(CASE WHEN completion_tokens > 0 AND ttft_ms > 0 AND (duration_ms - ttft_ms) >= 200 THEN completion_tokens ELSE 0 END), 0), \
                        COALESCE(SUM(CASE WHEN completion_tokens > 0 AND ttft_ms > 0 AND (duration_ms - ttft_ms) >= 200 THEN (duration_ms - ttft_ms) ELSE 0 END), 0), \
                        COALESCE(AVG(CASE WHEN ttft_ms > 0 THEN ttft_ms END), 0.0) \
                 FROM requests {where_sql} GROUP BY COALESCE(NULLIF(model, ''), 'unknown') \
                 ORDER BY COUNT(*) DESC, COALESCE(SUM(total_tokens), 0) DESC"
            );
            if let Ok(mut stmt) = conn.prepare(&sql) {
                if let Ok(rows) = stmt.query_map(params_from_iter(args.iter().cloned()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, f64>(8)?,
                    ))
                }) {
                    for row in rows.flatten() {
                        let (model, reqs, succ, toks, prompt, cached, valid_out, valid_gen, avg_ttft) = row;
                        let mut st = ModelUsageStat {
                            model,
                            requests: reqs,
                            success_requests: succ,
                            total_tokens: toks,
                            prompt_tokens: prompt,
                            cached_tokens: cached,
                            ..Default::default()
                        };
                        if st.requests > 0 {
                            st.success_rate = st.success_requests as f64 * 100.0 / st.requests as f64;
                        }
                        if st.prompt_tokens > 0 {
                            st.cache_hit_rate = st.cached_tokens as f64 * 100.0 / st.prompt_tokens as f64;
                        }
                        if valid_out > 0 && valid_gen > 0 {
                            st.avg_tps = valid_out as f64 * 1000.0 / valid_gen as f64;
                        }
                        st.avg_ttft_ms = avg_ttft.round() as i64;
                        res.models.push(st);
                    }
                }
            }
        }
        Ok(())
    });
    res
}

// ---------------------------------------------------------------------------
// GetChartData
// ---------------------------------------------------------------------------

pub fn get_chart_data(
    pool: &StoragePool,
    range_type_in: &str,
    provider_filter: &str,
    model_filter: &str,
    providers: &[ProviderFull],
    gateway_only: bool,
) -> ChartData {
    let range_type = if range_type_in.is_empty() { "today" } else { range_type_in };
    let mut chart = ChartData {
        range: range_type.to_string(),
        points: Vec::new(),
        all_providers: Vec::new(),
        all_models: Vec::new(),
    };
    let mut prov_set: HashSet<String> = HashSet::new();
    let mut model_set: HashSet<String> = HashSet::new();
    for p in providers {
        prov_set.insert(p.name.clone());
        for m in &p.models {
            model_set.insert(m.clone());
        }
    }
    let _ = pool.with_reader(|conn| {
        for sql in [
            "SELECT DISTINCT provider FROM requests WHERE COALESCE(source, 'gateway') != 'session_log'",
            "SELECT DISTINCT model FROM requests WHERE COALESCE(source, 'gateway') != 'session_log'",
        ] {
            let is_prov = sql.contains("provider");
            if let Ok(mut stmt) = conn.prepare(sql) {
                if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                    for v in rows.flatten() {
                        if !v.is_empty() {
                            if is_prov {
                                prov_set.insert(v);
                            } else {
                                model_set.insert(v);
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    });
    chart.all_providers = prov_set.into_iter().collect();
    chart.all_providers.sort();
    chart.all_models = model_set.into_iter().collect();
    chart.all_models.sort();

    let now = now_epoch();
    let hour_start = current_hour_start(now);
    let (date_filter, group_column, slot_keys, slot_labels, mut args): (
        String,
        String,
        Vec<String>,
        Vec<String>,
        Vec<Value>,
    ) = match range_type {
        "yesterday" => (
            "date = date('now', 'localtime', '-1 day')".to_string(),
            "hour".to_string(),
            (0..24).map(|h| format!("{h:02}:00")).collect(),
            (0..24).map(|h| format!("{h:02}:00")).collect(),
            Vec::new(),
        ),
        "3d" => {
            let start = hour_start - 71 * 3600;
            let from = format_sqlite_utc(start);
            let keys: Vec<String> = (0..=71)
                .rev()
                .map(|i| {
                    let t = hour_start - i * 3600;
                    let (_, mo, d, h, _, _, _) = local_parts(t);
                    format!("{mo:02}-{d:02} {h:02}:00")
                })
                .collect();
            (
                "timestamp >= ?".to_string(),
                "COALESCE(strftime('%m-%d %H:00', timestamp, 'localtime'), substr(date, 6, 5) || ' ' || hour)".to_string(),
                keys.clone(),
                keys,
                vec![Value::Text(from)],
            )
        }
        "7d" | "30d" => {
            let days = if range_type == "7d" { 7 } else { 30 };
            let keys: Vec<String> = (0..days).rev().map(|i| format_local_date(now - i * 86_400)).collect();
            let filter = if range_type == "7d" {
                "date >= date('now', 'localtime', '-6 days')".to_string()
            } else {
                "date >= date('now', 'localtime', '-29 days')".to_string()
            };
            (filter, "date".to_string(), keys.clone(), keys, Vec::new())
        }
        "24h" => {
            let start = hour_start - 23 * 3600;
            let from = format_sqlite_utc(start);
            let mut keys = Vec::new();
            let mut labels = Vec::new();
            for i in (0..=23).rev() {
                let t = hour_start - i * 3600;
                keys.push(format_local_slot(t));
                labels.push(format!("{:02}:00", local_parts(t).3));
            }
            (
                "timestamp >= ?".to_string(),
                "COALESCE(strftime('%Y-%m-%d %H:00', timestamp, 'localtime'), date || ' ' || hour)".to_string(),
                keys,
                labels,
                vec![Value::Text(from)],
            )
        }
        _ => {
            let cur = local_hour_of(now);
            let keys: Vec<String> = (0..=cur).map(|h| format!("{h:02}:00")).collect();
            (
                "date = date('now', 'localtime')".to_string(),
                "hour".to_string(),
                keys.clone(),
                keys,
                Vec::new(),
            )
        }
    };

    let mut where_clause = format!("{date_filter} AND COALESCE(source, 'gateway') != 'session_log'");
    if gateway_only {
        where_clause.push_str(" AND COALESCE(NULLIF(source, ''), 'gateway') = 'gateway'");
    }
    if !provider_filter.is_empty() && provider_filter != "all" {
        where_clause.push_str(" AND provider = ?");
        args.push(Value::Text(provider_filter.to_string()));
    }
    if !model_filter.is_empty() && model_filter != "all" {
        where_clause.push_str(" AND model = ?");
        args.push(Value::Text(model_filter.to_string()));
    }

    let mut point_map: HashMap<String, ChartPoint> = HashMap::new();
    let mut ordered_keys: Vec<String> = Vec::new();
    for (i, key) in slot_keys.iter().enumerate() {
        ordered_keys.push(key.clone());
        point_map.insert(
            key.clone(),
            ChartPoint {
                label: slot_labels.get(i).cloned().unwrap_or_else(|| key.clone()),
                by_provider: BTreeMap::new(),
                by_model: BTreeMap::new(),
                ..ChartPoint {
                    prompt_tokens: 0,
                    failed_calls: 0,
                    duration_sum_ms: 0,
                    timed_calls: 0,
                    label: String::new(),
                    total_calls: 0,
                    total_tokens: 0,
                    cached_tokens: 0,
                    avg_latency_ms: 0,
                    by_provider: BTreeMap::new(),
                    by_model: BTreeMap::new(),
                }
            },
        );
    }
    let mut latency_sum: HashMap<String, i64> = HashMap::new();

    let query_sql = format!(
        "SELECT {group_column}, provider, model, COUNT(*), COALESCE(SUM(total_tokens), 0), COALESCE(SUM(cached_tokens), 0), \
                CAST(COALESCE(AVG(duration_ms), 0) AS INTEGER), SUM(CASE WHEN success=0 THEN 1 ELSE 0 END), \
                SUM(CASE WHEN duration_ms>0 THEN duration_ms ELSE 0 END), COUNT(CASE WHEN duration_ms>0 THEN 1 END), \
                COALESCE(SUM(prompt_tokens), 0) \
         FROM requests WHERE {where_clause} GROUP BY {group_column}, provider, model"
    );
    let _ = pool.with_reader(|conn| {
        if let Ok(mut stmt) = conn.prepare(&query_sql) {
            if let Ok(rows) = stmt.query_map(params_from_iter(args.iter().cloned()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7).unwrap_or(0),
                    r.get::<_, i64>(8).unwrap_or(0),
                    r.get::<_, i64>(9)?,
                    r.get::<_, i64>(10)?,
                ))
            }) {
                for row in rows.flatten() {
                    let (slot, prov, mdl, calls, tokens, cached, avg_lat, failed, dur_sum, timed, prompt) = row;
                    if !point_map.contains_key(&slot) {
                        ordered_keys.push(slot.clone());
                        point_map.insert(
                            slot.clone(),
                            ChartPoint {
                                prompt_tokens: 0,
                                failed_calls: 0,
                                duration_sum_ms: 0,
                                timed_calls: 0,
                                label: slot.clone(),
                                total_calls: 0,
                                total_tokens: 0,
                                cached_tokens: 0,
                                avg_latency_ms: 0,
                                by_provider: BTreeMap::new(),
                                by_model: BTreeMap::new(),
                            },
                        );
                    }
                    let pt = point_map.get_mut(&slot).unwrap();
                    pt.prompt_tokens += prompt;
                    pt.total_calls += calls;
                    pt.failed_calls += failed;
                    pt.duration_sum_ms += dur_sum;
                    pt.timed_calls += timed;
                    pt.total_tokens += tokens;
                    pt.cached_tokens += cached;
                    *latency_sum.entry(slot.clone()).or_insert(0) += avg_lat * calls;
                    *pt.by_provider.entry(prov.clone()).or_insert(0) += calls;
                    *pt.by_model.entry(mdl.clone()).or_insert(0) += calls;
                }
            }
        }
        Ok(())
    });

    for key in &ordered_keys {
        if let Some(mut pt) = point_map.get(key).cloned() {
            if pt.total_calls > 0 {
                pt.avg_latency_ms = latency_sum.get(key).copied().unwrap_or(0) / pt.total_calls;
            }
            chart.points.push(pt);
        }
    }
    chart
}

// ---------------------------------------------------------------------------
// GetDashboardData
// ---------------------------------------------------------------------------

pub fn get_dashboard_data(pool: &StoragePool, snap: &CatalogSnapshot, setup_completed: bool) -> DashboardData {
    let mut data = DashboardData {
        prompt_tokens_today: 0,
        gateway_requests: 0,
        setup_activity: None,
        total_requests: 0,
        total_tokens: 0,
        requests_today: 0,
        tokens_today: 0,
        cached_tokens_today: 0,
        cached_tokens: 0,
        reasoning_tokens: 0,
        cache_hits: 0,
        cache_hit_rate: 0.0,
        avg_latency_ms: 0,
        success_rate: 0.0,
        providers: Vec::new(),
        daily_stats: Vec::new(),
        hourly_stats: Vec::new(),
        chart: None,
        recent_logs: Vec::new(),
    };
    let providers_full = crate::device_config::snapshot_to_full_providers(snap);
    let _ = pool.with_reader(|conn| {
        // Headline aggregates.
        if let Ok(row) = conn.query_row(
            "SELECT COUNT(*), COUNT(CASE WHEN COALESCE(NULLIF(source, ''), 'gateway')='gateway' THEN 1 END), \
                    COALESCE(SUM(total_tokens), 0), COALESCE(SUM(cached_tokens), 0), COALESCE(SUM(reasoning_tokens), 0), \
                    COALESCE(SUM(cache_hit), 0), COALESCE(SUM(cache_hit)*100.0/NULLIF(COUNT(*), 0), 0.0), \
                    COALESCE(AVG(CASE WHEN duration_ms > 0 THEN duration_ms END), 0.0), \
                    COALESCE(SUM(CASE WHEN success=1 THEN 1 ELSE 0 END)*100.0/NULLIF(COUNT(*), 0), 100.0), \
                    COALESCE(MAX(CASE WHEN success=1 AND source='gateway' AND client='playground' THEN 1 ELSE 0 END), 0), \
                    COALESCE(MAX(CASE WHEN success=1 AND source='gateway' AND client NOT IN \
                        ('playground', 'health_check', 'provider_test', 'model_test') THEN 1 ELSE 0 END), 0) \
             FROM requests WHERE COALESCE(source, 'gateway') != 'session_log'",
            [],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, f64>(6)?,
                    r.get::<_, f64>(7)?,
                    r.get::<_, f64>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, i64>(10)?,
                ))
            },
        ) {
            data.total_requests = row.0;
            data.gateway_requests = row.1;
            data.total_tokens = row.2;
            data.cached_tokens = row.3;
            data.reasoning_tokens = row.4;
            data.cache_hits = row.5;
            data.cache_hit_rate = row.6;
            data.avg_latency_ms = row.7 as i64;
            data.success_rate = row.8;
            let mut activity = SetupActivity {
                playground_succeeded: row.9 == 1,
                client_succeeded: row.10 == 1,
            };
            if setup_completed {
                activity.client_succeeded = true;
            }
            data.setup_activity = Some(activity);
        }

        // Today (local date column comparison, like Go).
        let today = format_local_date(now_epoch());
        if let Ok(row) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(total_tokens), 0), COALESCE(SUM(cached_tokens), 0), COALESCE(SUM(prompt_tokens), 0) \
             FROM requests WHERE date = ? AND COALESCE(source, 'gateway') != 'session_log'",
            [today],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?)),
        ) {
            data.requests_today = row.0;
            data.tokens_today = row.1;
            data.cached_tokens_today = row.2;
            data.prompt_tokens_today = row.3;
        }

        // Daily stats (30d) + per-provider breakdown.
        let mut daily: Vec<DailySummary> = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT date, COUNT(*), COALESCE(SUM(CASE WHEN success=1 THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN success=1 THEN 1 ELSE 0 END)*100.0/NULLIF(COUNT(*), 0), 100.0), \
                    COALESCE(SUM(prompt_tokens), 0), COALESCE(SUM(completion_tokens), 0), \
                    COALESCE(SUM(cached_tokens), 0), COALESCE(SUM(cache_hit), 0), \
                    COALESCE(SUM(cache_hit)*100.0/NULLIF(COUNT(*), 0), 0.0), \
                    COALESCE(SUM(total_tokens), 0), COALESCE(AVG(CASE WHEN duration_ms > 0 THEN duration_ms END), 0.0) \
             FROM requests WHERE COALESCE(source, 'gateway') != 'session_log' \
             GROUP BY date ORDER BY date DESC LIMIT 30",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, f64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, f64>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, f64>(10)?,
                ))
            }) {
                for row in rows.flatten() {
                    daily.push(DailySummary {
                        date: row.0,
                        total_calls: row.1,
                        success_calls: row.2,
                        success_rate: row.3,
                        input_tokens: row.4,
                        output_tokens: row.5,
                        cached_tokens: row.6,
                        cache_hits: row.7,
                        cache_hit_rate: row.8,
                        total_tokens: row.9,
                        avg_latency_ms: row.10 as i64,
                        by_provider: BTreeMap::new(),
                    });
                }
            }
        }
        if let Ok(mut stmt) = conn.prepare(
            "SELECT date, provider, COUNT(*) FROM requests WHERE COALESCE(source, 'gateway') != 'session_log' GROUP BY date, provider",
        ) {
            let mut prov_map: HashMap<String, BTreeMap<String, i64>> = HashMap::new();
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
            }) {
                for row in rows.flatten() {
                    prov_map.entry(row.0).or_default().insert(row.1, row.2);
                }
            }
            for d in daily.iter_mut() {
                if let Some(m) = prov_map.get(&d.date) {
                    d.by_provider = m.clone();
                }
            }
        }
        data.daily_stats = daily;

        // Hourly stats (past 24h, local slots).
        let now = now_epoch();
        let hour_start = current_hour_start(now);
        let start24 = hour_start - 23 * 3600;
        let start_str = format_sqlite_utc(start24);
        let mut hourly_map: HashMap<String, HourlyPoint> = HashMap::new();
        for i in (0..=23).rev() {
            let t = hour_start - i * 3600;
            let (_, _, _, h, _, _, _) = local_parts(t);
            hourly_map.insert(format_local_slot(t), HourlyPoint { hour: format!("{h:02}:00"), ..Default::default() });
        }
        if let Ok(mut stmt) = conn.prepare(
            "SELECT COALESCE(strftime('%Y-%m-%d %H:00', timestamp, 'localtime'), date || ' ' || hour), \
                    COUNT(*), COALESCE(SUM(total_tokens), 0), COALESCE(SUM(cached_tokens), 0), \
                    CAST(COALESCE(AVG(duration_ms), 0) AS INTEGER) \
             FROM requests WHERE timestamp >= ? AND COALESCE(source, 'gateway') != 'session_log' GROUP BY 1",
        ) {
            if let Ok(rows) = stmt.query_map([start_str], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            }) {
                for row in rows.flatten() {
                    if let Some(hp) = hourly_map.get_mut(&row.0) {
                        hp.total_calls = row.1;
                        hp.total_tokens = row.2;
                        hp.cached_tokens = row.3;
                        hp.avg_latency_ms = row.4;
                    }
                }
            }
        }
        for i in (0..=23).rev() {
            let key = format_local_slot(hour_start - i * 3600);
            if let Some(hp) = hourly_map.get(&key) {
                data.hourly_stats.push(hp.clone());
            }
        }

        // Recent logs (30), dashboard projection (no attempts/modality cols).
        if let Ok(mut stmt) = conn.prepare(
            "SELECT id, timestamp, date, hour, COALESCE(client, 'Unknown'), COALESCE(requested_model, ''), provider, model, \
                    prompt_tokens, completion_tokens, cached_tokens, cache_hit, reasoning_tokens, duration_ms, success, \
                    COALESCE(error_msg, ''), COALESCE(ttft_ms, 0), COALESCE(status_code, 0), COALESCE(NULLIF(source, ''), 'gateway') \
             FROM requests WHERE COALESCE(source, 'gateway') != 'session_log' \
             ORDER BY timestamp DESC, id DESC LIMIT 30",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| row_to_metric(r, false)) {
                for row in rows.flatten() {
                    data.recent_logs.push(row);
                }
            }
        }
        Ok(())
    });

    // Providers: warmed health map wins, else derived from model status.
    let warm = pool
        .with_reader(|conn| Ok(warmup_health_map(conn)))
        .unwrap_or_default();
    for p in &providers_full {
        let mut hp = match warm.get(&p.name) {
            Some(h) => h.clone(),
            None => derive_provider_health(p),
        };
        hp.provider_type = p.provider_type.clone();
        hp.active = snap.is_provider_active(&p.name);
        hp.models = p.models.clone();
        data.providers.push(hp);
    }
    data
}

/// Availability counters for /api/stats (server.go:2144-2160):
/// (unique_models, provider_model_pairs).
pub fn availability_counts(snap: &CatalogSnapshot) -> (usize, usize) {
    let providers_full = crate::device_config::snapshot_to_full_providers(snap);
    let mut pairs = 0usize;
    let mut unique: HashSet<String> = HashSet::new();
    for p in &providers_full {
        if !snap.is_provider_active(&p.name) || !p.has_required_credentials() {
            continue;
        }
        for m in &p.models {
            let chat_ok = is_chat_capable_model_name(m) && verified_available(p, m);
            let multi_ok =
                is_supported_multimodal_model_name(m) && !provider_model_disabled(p, m);
            if chat_ok || multi_ok {
                pairs += 1;
                unique.insert(m.clone());
            }
        }
    }
    (unique.len(), pairs)
}

/// Go `ClearLogs`: wipe requests + reset sequence + truncate WAL.
pub fn clear_logs(pool: &StoragePool) -> Result<(), String> {
    pool.with_writer(|conn| {
        conn.execute("DELETE FROM requests", [])?;
        let _ = conn.execute("DELETE FROM sqlite_sequence WHERE name='requests'", []);
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    Ok(())
}
// ---------------------------------------------------------------------------
// Request recording (M3): one `requests` row per logical request across
// failover attempts, plus a batched writer (channel cap 512) over the
// existing single SQLite writer connection.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct NewRequestRecord {
    pub timestamp_epoch: i64,
    pub client: String,
    pub requested_model: String,
    pub provider: String,
    pub model: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cached_tokens: i64,
    pub reasoning_tokens: i64,
    pub duration_ms: i64,
    pub ttft_ms: i64,
    pub status_code: i64,
    pub success: bool,
    pub error_msg: String,
    pub attempts: Vec<AttemptRecord>,
    pub modality: String,
    pub media_count: i64,
    pub task_id: String,
}

fn sqlite_request_datetime(epoch: i64) -> (String, String, String) {
    let (y, mo, d, h, _, _, _) = local_parts(epoch);
    (
        format_sqlite_utc(epoch),
        format!("{y:04}-{mo:02}-{d:02}"),
        format!("{h:02}:00"),
    )
}

fn insert_one_request(conn: &Connection, rec: &NewRequestRecord) -> rusqlite::Result<()> {
    let (ts, date, hour) = sqlite_request_datetime(rec.timestamp_epoch);
    let total = rec.prompt_tokens + rec.completion_tokens;
    let cache_hit = if rec.cached_tokens > 0 { 1 } else { 0 };
    let status = if rec.status_code == 0 {
        if rec.success { 200 } else { 500 }
    } else {
        rec.status_code
    };
    let attempts_json = if rec.attempts.is_empty() {
        String::new()
    } else {
        serde_json::to_string(&rec.attempts).unwrap_or_default()
    };
    let modality = if rec.modality.is_empty() { "chat".to_string() } else { rec.modality.clone() };
    conn.execute(
        "INSERT INTO requests \
         (timestamp, date, hour, client, requested_model, provider, model, prompt_tokens, completion_tokens, cached_tokens, cache_hit, reasoning_tokens, total_tokens, duration_ms, success, error_msg, ttft_ms, status_code, source, attempts_json, modality, media_count, task_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, 'gateway', ?19, ?20, ?21, ?22)",
        rusqlite::params![
            ts,
            date,
            hour,
            rec.client,
            rec.requested_model,
            rec.provider,
            rec.model,
            rec.prompt_tokens,
            rec.completion_tokens,
            rec.cached_tokens,
            cache_hit,
            rec.reasoning_tokens,
            total,
            rec.duration_ms,
            if rec.success { 1 } else { 0 },
            rec.error_msg,
            rec.ttft_ms,
            status,
            attempts_json,
            modality,
            rec.media_count,
            rec.task_id,
        ],
    )?;
    Ok(())
}

/// Synchronous insert helper (used by tests and channel-full fallback).
pub fn insert_request_sync(pool: &StoragePool, rec: &NewRequestRecord) -> Result<(), String> {
    pool.with_writer(|conn| insert_one_request(conn, rec))
        .map_err(|e| e.to_string())
}

fn insert_request_batch(pool: &StoragePool, batch: &[NewRequestRecord]) -> Result<(), String> {
    pool.with_writer(|conn| {
        let tx = conn.unchecked_transaction()?;
        for rec in batch {
            insert_one_request(&tx, rec)?;
        }
        tx.commit()?;
        Ok(())
    })
    .map_err(|e| e.to_string())
}

/// Messages handled by the metrics writer task: a request row or an explicit
/// shutdown barrier that flushes every previously enqueued row.
enum MetricsMsg {
    Record(NewRequestRecord),
    Flush(tokio::sync::oneshot::Sender<()>),
}

/// Batched request writer: channel capacity 512 (DESIGN §3), flushed
/// immediately as batches become available on the existing writer thread.
pub struct MetricsWriter {
    tx: tokio::sync::mpsc::Sender<MetricsMsg>,
    pool: std::sync::Arc<StoragePool>,
    task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    overflow: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

pub const METRICS_CHANNEL_CAP: usize = 512;

impl MetricsWriter {
    pub fn spawn(pool: std::sync::Arc<StoragePool>) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<MetricsMsg>(METRICS_CHANNEL_CAP);
        let pool_task = std::sync::Arc::clone(&pool);
        let task = tokio::spawn(async move {
            'outer: while let Some(msg) = rx.recv().await {
                let first = match msg {
                    MetricsMsg::Record(rec) => rec,
                    MetricsMsg::Flush(ack) => {
                        let _ = ack.send(());
                        break;
                    }
                };
                let mut batch = Vec::with_capacity(32);
                batch.push(first);
                let mut flush_ack = None;
                while batch.len() < 64 {
                    match rx.try_recv() {
                        Ok(MetricsMsg::Record(rec)) => batch.push(rec),
                        Ok(MetricsMsg::Flush(ack)) => {
                            flush_ack = Some(ack);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                let pool_batch = std::sync::Arc::clone(&pool_task);
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = insert_request_batch(&pool_batch, &batch) {
                        eprintln!("[metrics] batch insert failed: {e}");
                    }
                })
                .await;
                if let Some(ack) = flush_ack {
                    let _ = ack.send(());
                    break 'outer;
                }
            }
        });
        Self {
            tx,
            pool,
            task: std::sync::Mutex::new(Some(task)),
            overflow: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Non-blocking enqueue; if the channel is full, fall back to a
    /// blocking insert on the tokio blocking pool so no request row is lost.
    /// Overflow inserts are tracked and awaited by `shutdown`.
    pub fn record(&self, rec: NewRequestRecord) {
        let pool = std::sync::Arc::clone(&self.pool);
        match self.tx.try_send(MetricsMsg::Record(rec)) {
            Ok(()) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Full(msg)) => {
                let MetricsMsg::Record(rec) = msg else {
                    return;
                };
                let handle = tokio::spawn(async move {
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Err(e) = insert_request_sync(&pool, &rec) {
                            eprintln!("[metrics] overflow insert failed: {e}");
                        }
                    })
                    .await;
                });
                let mut guard = self.overflow.lock().unwrap_or_else(|e| e.into_inner());
                guard.retain(|h| !h.is_finished());
                guard.push(handle);
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
        }
    }

    /// Flush all enqueued rows, stop the writer task, and await every
    /// overflow insert. Called during graceful shutdown after the HTTP server
    /// has drained in-flight work.
    pub async fn shutdown(&self) {
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        if self.tx.send(MetricsMsg::Flush(ack_tx)).await.is_ok() {
            let _ = ack_rx.await;
        }
        let handle = self
            .task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
        let overflow = {
            let mut guard = self.overflow.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for handle in overflow {
            let _ = handle.await;
        }
    }
}

impl std::fmt::Debug for MetricsWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetricsWriter")
            .field("channel_capacity", &METRICS_CHANNEL_CAP)
            .field("closed", &self.tx.is_closed())
            .finish()
    }
}

pub fn request_attempt_outcome_for_status(status: u16) -> &'static str {
    match status {
        429 => "rate_limited",
        401 | 403 => "auth_error",
        500..=599 => "upstream_error",
        _ => "invalid_request",
    }
}

pub fn insert_request_row_for_test(pool: &StoragePool, rec: &NewRequestRecord) {
    insert_request_sync(pool, rec).expect("insert request row");
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_parsing_mirrors_go() {
        // Space layout: parsed as UTC, displayed in local time (EST here,
        // but assertions are offset-agnostic: wall time shifts with TZ).
        let s = sqlite_ts_to_rfc3339("2026-12-24 10:00:00");
        assert!(s.starts_with("2026-12-"), "{s}");
        assert!(s.contains('T') && s.len() >= 25, "{s}");
        // RFC3339 Z preserved.
        assert_eq!(sqlite_ts_to_rfc3339("2026-12-24T10:00:00Z"), "2026-12-24T10:00:00Z");
        assert_eq!(
            sqlite_ts_to_rfc3339("2026-12-24T10:00:00+09:00"),
            "2026-12-24T10:00:00+09:00"
        );
        // Fractional trimmed like RFC3339Nano.
        assert_eq!(
            sqlite_ts_to_rfc3339("2026-12-24T10:00:00.500000000Z"),
            "2026-12-24T10:00:00.5Z"
        );
        // Garbage -> zero time (Go behavior).
        assert_eq!(sqlite_ts_to_rfc3339("nonsense"), "0001-01-01T00:00:00Z");
        assert_eq!(sqlite_ts_to_rfc3339(""), "0001-01-01T00:00:00Z");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn writer_shutdown_flushes_every_enqueued_row() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "lapwingd-metrics-writer-{}-{nanos}",
            std::process::id()
        ));
        let pool = StoragePool::open(&dir).expect("open pool");
        // Hold the shared SQLite writer lock while enqueueing more than the
        // 512-slot channel capacity so both the bounded channel and overflow
        // inserts are in flight when shutdown starts.
        let pool_hold = std::sync::Arc::clone(&pool);
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let hold = std::thread::spawn(move || {
            pool_hold
                .with_writer(|_c| {
                    let _ = locked_tx.send(());
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    Ok(())
                })
                .expect("hold writer lock");
        });
        locked_rx.recv().expect("writer lock acquired");

        let total = METRICS_CHANNEL_CAP + 188;
        let writer = MetricsWriter::spawn(std::sync::Arc::clone(&pool));
        for i in 0..total {
            writer.record(NewRequestRecord {
                timestamp_epoch: 1_700_000_000 + i as i64,
                client: "c".into(),
                requested_model: "m".into(),
                provider: "p".into(),
                model: "m".into(),
                prompt_tokens: 1,
                completion_tokens: 1,
                cached_tokens: 0,
                reasoning_tokens: 0,
                duration_ms: 1,
                ttft_ms: 0,
                status_code: 200,
                success: true,
                error_msg: String::new(),
                attempts: Vec::new(),
                modality: "chat".into(),
                media_count: 0,
                task_id: String::new(),
            });
        }
        writer.shutdown().await;
        hold.join().expect("hold thread");
        let count: i64 = pool
            .with_reader(|c| Ok(c.query_row("SELECT COUNT(*) FROM requests", [], |r| r.get(0))?))
            .expect("count rows");
        assert_eq!(
            count, total as i64,
            "shutdown must flush queued and overflow records"
        );
        drop(writer);
        drop(pool);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_usage_analytics_matches_upstream_v018() {
        let raw = vec![
            "codex".to_string(),
            "Claude Code".to_string(),
            "CustomTool".to_string(),
            "  ".to_string(),
            "Pi".to_string(),
        ];
        assert_eq!(
            normalize_client_filter_list(&raw),
            vec!["Codex", "Claude Code", "Pi", "Other"]
        );

        let dir = std::env::temp_dir().join(format!("lapwing-client-analytics-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("gateway.db");
        let pool = StoragePool::open(&db_path).unwrap();
        let now = now_epoch();
        let today = format_local_date(now);
        let ts = format!("{today} 12:00:00");
        pool.with_writer(|conn| {
            for (client, prov, model, prompt, completion, cached, dur, ttft, succ) in [
                ("Claude Code", "p1", "m1", 100, 50, 20, 1200, 200, 1),
                ("Claude Code", "p2", "m2", 100, 50, 80, 1200, 200, 0),
                ("Codex", "p1", "m1", 200, 100, 0, 1200, 200, 1),
                ("CustomTool", "p1", "m1", 50, 10, 0, 500, 100, 1),
            ] {
                conn.execute(
                    "INSERT INTO requests (timestamp, date, hour, client, requested_model, provider, model, prompt_tokens, completion_tokens, cached_tokens, cache_hit, reasoning_tokens, total_tokens, duration_ms, success, error_msg, ttft_ms, status_code, source, attempts_json, modality, media_count, task_id) \
                     VALUES (?1, ?2, '12:00', ?3, ?4, ?5, ?4, ?6, ?7, ?8, CASE WHEN ?8 > 0 THEN 1 ELSE 0 END, 0, ?6 + ?7, ?9, ?10, '', ?11, CASE WHEN ?10 = 1 THEN 200 ELSE 500 END, 'gateway', '', 'chat', 0, '')",
                    rusqlite::params![ts, today, client, model, prov, prompt, completion, cached, dur, succ, ttft],
                )?;
            }
            Ok(())
        }).unwrap();

        let all_filters = LogFilters {
            client: "",
            provider: "",
            model: "",
            status: "",
            status_code: "",
            modality: "",
            time_range: "all",
            keyword: "",
        };
        let a = query_logs_analytics(&pool, &all_filters);
        assert_eq!(a.filters.clients, vec!["Claude Code", "Codex", "Other"]);
        assert_eq!(a.clients.len(), 3);
        assert_eq!(a.clients[0].client, "Claude Code");
        assert_eq!(a.clients[0].requests, 2);
        assert_eq!(a.clients[0].success_requests, 1);
        assert_eq!(a.clients[0].success_rate, 50.0);
        assert_eq!(a.clients[0].cache_hit_rate, 50.0);
        assert!((a.clients[0].avg_tps - 50.0).abs() < 0.01);
        assert_eq!(a.clients[0].avg_ttft_ms, 200);

        // Exact client filter
        let f_codex = LogFilters { client: "Codex", ..all_filters };
        let l_codex = query_logs(&pool, 1, 20, &f_codex);
        assert_eq!(l_codex.total, 1);
        assert_eq!(l_codex.items[0].client, "Codex");
        assert_eq!(l_codex.clients, vec!["Claude Code", "Codex", "Other"]);

        // "Other" filter matches non-known clients only
        let f_other = LogFilters { client: "Other", ..all_filters };
        let l_other = query_logs(&pool, 1, 20, &f_other);
        assert_eq!(l_other.total, 1);
        assert_eq!(l_other.items[0].client, "CustomTool");

        drop(pool);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chart_data_uses_utc_timestamp_bounds_like_go() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "lapwingd-metrics-chart-{}-{nanos}",
            std::process::id()
        ));
        let pool = StoragePool::open(&dir).expect("open pool");
        let now = now_epoch();
        let hour_start = current_hour_start(now);
        pool.with_writer(|conn| {
            // Seed one UTC row per hour going back 80 hours so any local-vs-UTC
            // bound mismatch pulls in extra hourly buckets (e.g. 29 instead of 24 in EST).
            for h in 0..80 {
                let rec = NewRequestRecord {
                    timestamp_epoch: hour_start - h * 3600 + 60,
                    client: "c".into(),
                    requested_model: "m".into(),
                    provider: "p".into(),
                    model: "m".into(),
                    prompt_tokens: 1,
                    completion_tokens: 1,
                    cached_tokens: 0,
                    reasoning_tokens: 0,
                    duration_ms: 10,
                    ttft_ms: 0,
                    status_code: 200,
                    success: true,
                    error_msg: String::new(),
                    attempts: Vec::new(),
                    modality: "chat".into(),
                    media_count: 0,
                    task_id: String::new(),
                };
                insert_one_request(conn, &rec)?;
            }
            Ok(())
        })
        .expect("seed requests");

        let chart24 = get_chart_data(&pool, "24h", "all", "all", &[], false);
        assert_eq!(chart24.points.len(), 24, "24h chart must have 24 hourly buckets");
        assert!(
            chart24.points.iter().all(|p| p.total_calls == 1),
            "every 24h bucket should match its single UTC-stored row"
        );
        let chart3d = get_chart_data(&pool, "3d", "all", "all", &[], false);
        assert_eq!(chart3d.points.len(), 72, "3d chart must have 72 hourly buckets");

        drop(pool);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn derived_tps_and_populate_rules() {
        assert_eq!(compute_output_tps(100, 1000, 200), 125.0);
        assert_eq!(compute_output_tps(100, 1000, 0), 0.0);
        assert_eq!(compute_output_tps(100, 300, 200), 0.0, "gen < 200ms -> 0");
        let _ = finalize_metric(RequestMetric {
            id: 1,
            timestamp: String::new(),
            date: String::new(),
            hour: String::new(),
            client: "c".into(),
            requested_model: String::new(),
            provider: "p".into(),
            model: "m".into(),
            prompt_tokens: 100,
            uncached_input_tokens: 0,
            completion_tokens: 50,
            reasoning_tokens: 0,
            total_tokens: 999,
            cached_tokens: 30,
            cache_hit: false,
            duration_ms: 0,
            ttft_ms: 0,
            output_tps: 0.0,
            status_code: 0,
            source: String::new(),
            success: false,
            error_msg: String::new(),
            attempts: Vec::new(),
            modality: String::new(),
            media_count: 0,
            task_id: String::new(),
        });
    }
}
