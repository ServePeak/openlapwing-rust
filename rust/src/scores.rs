//! Embedded model-scores catalog (Go `internal/catalog/scores.go` mirror).
//!
//! Offline-first: the baseline catalog is embedded in the binary and lookups
//! are pure in-memory. No background refresh timer is started here; the Go
//! remote ETag refresh stays out of the Rust daemon so idle cost stays zero.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const BASELINE_JSON: &str = include_str!("baseline_model_scores.json");

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelScoreEntry {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aa_intelligence: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aa_coding: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aa_agentic: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aa_engineering: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aa_speed: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aa_ttft: Option<f64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tier: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub context: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub free: bool,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}
fn is_false(v: &bool) -> bool {
    !*v
}

struct Catalog {
    version: String,
    source: String,
    model_count: usize,
    models: HashMap<String, ModelScoreEntry>,
    aliases: HashMap<String, String>,
    normalized_aliases: HashMap<String, String>,
}

static CATALOG: OnceLock<Catalog> = OnceLock::new();

fn catalog() -> &'static Catalog {
    CATALOG.get_or_init(|| {
        let raw: Value = serde_json::from_str(BASELINE_JSON).unwrap_or(Value::Null);
        let version = raw
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let source = raw
            .get("source")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut models: HashMap<String, ModelScoreEntry> = HashMap::new();
        if let Some(map) = raw.get("models").and_then(|v| v.as_object()) {
            for (k, v) in map {
                if let Ok(entry) = serde_json::from_value::<ModelScoreEntry>(v.clone()) {
                    models.insert(k.to_lowercase(), entry);
                }
            }
        }
        let mut aliases: HashMap<String, String> = HashMap::new();
        if let Some(map) = raw.get("aliases").and_then(|v| v.as_object()) {
            for (k, v) in map {
                if let Some(target) = v.as_str() {
                    aliases.insert(k.to_lowercase(), target.to_string());
                }
            }
        }
        let model_count = raw
            .get("model_count")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .filter(|n| *n > 0)
            .unwrap_or(models.len());
        let mut normalized_aliases: HashMap<String, String> = HashMap::new();
        for (alias, target) in &aliases {
            if !models.contains_key(target) {
                continue;
            }
            let lower = alias.trim().to_lowercase();
            if !lower.is_empty() {
                normalized_aliases.insert(lower, target.clone());
            }
            let norm = normalize_score_key(alias);
            if !norm.is_empty() {
                normalized_aliases.entry(norm).or_insert_with(|| target.clone());
            }
        }
        Catalog {
            version,
            source,
            model_count,
            models,
            aliases,
            normalized_aliases,
        }
    })
}

fn is_ascii_digit(b: u8) -> bool {
    b.is_ascii_digit()
}

/// Go `unifyDecimalVersions`: `4.1` -> `4-1` so dotted versions match.
fn unify_decimal_versions(s: &str) -> String {
    if !s.contains('.') {
        return s.to_string();
    }
    let mut b = s.as_bytes().to_vec();
    for i in 1..b.len().saturating_sub(1) {
        if b[i] == b'.' && is_ascii_digit(b[i - 1]) && is_ascii_digit(b[i + 1]) {
            b[i] = b'-';
        }
    }
    String::from_utf8_lossy(&b).to_string()
}

fn strip_suffix_ci(s: &str, suffix: &str) -> Option<String> {
    let lower = s.to_lowercase();
    if lower.ends_with(suffix) {
        Some(s[..s.len() - suffix.len()].to_string())
    } else {
        None
    }
}

const QUANT_SUFFIXES: &[&str] = &[
    "-fp8-fast", "-fp8", "-fp16", "-bf16", "-awq", "-int8", "-int4", "-q4", "-q8",
];
const SERVING_SUFFIXES: &[&str] = &[
    "-instruct", "-it", "-chat", "-preview", "-latest", "-versatile",
];

fn strip_any_suffix(s: &str, suffixes: &[&str]) -> String {
    for suf in suffixes {
        if let Some(stripped) = strip_suffix_ci(s, suf) {
            return stripped;
        }
    }
    s.to_string()
}

/// Go `NormalizeScoreKey`.
pub fn normalize_score_key(raw: &str) -> String {
    let mut s = raw.trim().to_lowercase();
    if s.is_empty() {
        return String::new();
    }
    if let Some(v) = s.strip_prefix("models/") {
        s = v.to_string();
    }
    if let Some(v) = s.strip_suffix(":free") {
        s = v.to_string();
    }
    if let Some(v) = s.strip_suffix("/free") {
        s = v.to_string();
    }
    if let Some(v) = s.strip_prefix("@cf/") {
        s = v.to_string();
    }
    if let Some(idx) = s.rfind('/') {
        if idx < s.len() - 1 {
            s = s[idx + 1..].to_string();
        }
    }
    s = strip_any_suffix(&s, QUANT_SUFFIXES);
    s = strip_any_suffix(&s, SERVING_SUFFIXES);
    s = unify_decimal_versions(&s);
    // Go `[^a-z0-9.+-]+` -> "-"
    let mut out = String::with_capacity(s.len());
    let mut last_dash = false;
    for ch in s.chars() {
        let keep = ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '.' || ch == '+' || ch == '-';
        if keep {
            out.push(ch);
            last_dash = ch == '-';
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// Go `stripDateRevisionSuffix`: strip a trailing date/revision token only.
fn strip_date_revision_suffix(norm: &str) -> String {
    if norm.is_empty() {
        return String::new();
    }
    let mut stripped = norm.to_string();
    let parts: Vec<&str> = norm.split('-').collect();
    if parts.len() >= 2 {
        // -YYYY-MM-DD
        if parts.len() >= 4 {
            let a = parts[parts.len() - 3];
            let b = parts[parts.len() - 2];
            let c = parts[parts.len() - 1];
            if a.len() == 4
                && b.len() == 2
                && c.len() == 2
                && a.chars().all(|x| x.is_ascii_digit())
                && b.chars().all(|x| x.is_ascii_digit())
                && c.chars().all(|x| x.is_ascii_digit())
            {
                stripped = parts[..parts.len() - 3].join("-");
            }
        }
        if stripped == norm {
            let last = parts[parts.len() - 1];
            let is_date = (last.len() == 8 && last.chars().all(|x| x.is_ascii_digit()))
                || (last.len() == 4 && last.chars().all(|x| x.is_ascii_digit()))
                || (last.len() == 3 && last.starts_with("00") && last.chars().all(|x| x.is_ascii_digit()));
            if is_date {
                stripped = parts[..parts.len() - 1].join("-");
            } else if parts.len() >= 3 {
                let b = parts[parts.len() - 2];
                if b.len() == 2
                    && last.len() == 2
                    && b.chars().all(|x| x.is_ascii_digit())
                    && last.chars().all(|x| x.is_ascii_digit())
                {
                    stripped = parts[..parts.len() - 2].join("-");
                }
            }
        }
    }
    if stripped == norm {
        return String::new();
    }
    stripped = strip_any_suffix(&stripped, SERVING_SUFFIXES);
    let trimmed = stripped.trim_matches('-').to_string();
    if trimmed.is_empty() || trimmed == norm {
        return String::new();
    }
    trimmed
}

/// Go `ScoreStore.Lookup`: strict, conservative matching that never conflates
/// distilled/small variants with flagships.
pub fn lookup(raw_model_id: &str) -> Option<ModelScoreEntry> {
    let trimmed = raw_model_id.trim().to_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    let cat = catalog();
    if let Some(e) = cat.models.get(&trimmed) {
        return Some(e.clone());
    }
    let alias_cand = trimmed
        .strip_prefix("models/")
        .unwrap_or(&trimmed)
        .strip_suffix(":free")
        .unwrap_or_else(|| trimmed.strip_prefix("models/").unwrap_or(&trimmed))
        .to_string();
    for cand in [trimmed.clone(), alias_cand] {
        if let Some(target) = cat.aliases.get(&cand) {
            if let Some(e) = cat.models.get(target) {
                return Some(e.clone());
            }
        }
    }
    let norm = normalize_score_key(&trimmed);
    if norm.is_empty() {
        return None;
    }
    if let Some(e) = cat.models.get(&norm) {
        return Some(e.clone());
    }
    if let Some(target) = cat.normalized_aliases.get(&norm) {
        if let Some(e) = cat.models.get(target) {
            return Some(e.clone());
        }
    }
    let base = strip_date_revision_suffix(&norm);
    if !base.is_empty() {
        if let Some(e) = cat.models.get(&base) {
            return Some(e.clone());
        }
        if let Some(target) = cat.normalized_aliases.get(&base) {
            if let Some(e) = cat.models.get(target) {
                return Some(e.clone());
            }
        }
    }
    None
}

pub struct CatalogMeta {
    pub version: String,
    pub source: String,
    pub model_count: usize,
}

pub fn meta() -> CatalogMeta {
    let cat = catalog();
    CatalogMeta {
        version: cat.version.clone(),
        source: cat.source.clone(),
        model_count: cat.model_count,
    }
}

/// Go `ScoreStore.ResolveMap`: keyed by each caller's original raw model ID,
/// omitting models with no match.
pub fn resolve_map(model_ids: &[String]) -> HashMap<String, ModelScoreEntry> {
    let mut out = HashMap::new();
    for raw in model_ids {
        let id = raw.trim().to_string();
        if id.is_empty() || out.contains_key(&id) {
            continue;
        }
        if let Some(entry) = lookup(&id) {
            out.insert(id, entry);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_catalog_loads() {
        let m = meta();
        assert_eq!(m.version, "2026-12-20");
        assert_eq!(m.model_count, 357);
        assert!(m.source.contains("Artificial Analysis"));
    }

    #[test]
    fn lookup_exact_and_normalized() {
        // Exact key from the embedded baseline.
        let e = lookup("agnes-2-5-flash").expect("exact key");
        assert_eq!(e.name, "agnes-2.5-flash");
        assert!(e.free);
        assert_eq!(e.context, 256000);
        // Provider-prefixed / quant-suffixed variants normalize to the same key.
        let e2 = lookup("models/agnes-2-5-flash:free").expect("prefixed key");
        assert_eq!(e2.name, "agnes-2.5-flash");
        let e3 = lookup("Agnes-2.5-Flash").expect("dotted version");
        assert_eq!(e3.name, "agnes-2.5-flash");
    }

    #[test]
    fn lookup_unknown_returns_none() {
        assert!(lookup("totally-unknown-model-xyz-99").is_none());
        assert!(lookup("").is_none());
    }

    #[test]
    fn normalize_preserves_size_qualifiers() {
        assert_eq!(normalize_score_key("models/Llama-3.3-70B-Instruct"), "llama-3-3-70b");
        assert_eq!(normalize_score_key("Qwen2.5-32B-Instruct-AWQ"), "qwen2-5-32b");
        assert_eq!(normalize_score_key("gpt-4.1:free"), "gpt-4-1");
    }

    /// Mirrors Go `TestEmbeddedBaselineAndMatching` cross-provider cases.
    #[test]
    fn matches_go_cross_provider_cases() {
        let cases: &[(&str, &str)] = &[
            ("openrouter/google/gemini-helium:free", "S"),
            ("models/gemini-2.5-flash", "C"),
            ("gemini-2.5-pro-preview-05-06", "C"),
            ("@cf/meta/llama-3.3-70b-instruct-fp8-fast", "C"),
            ("llama-3.3-70b-versatile", "C"),
            ("@cf/deepseek-ai/deepseek-v4.1-flash-1214", "A"),
            ("z-ai/glm-5.3:free", "B"),
            ("moonshotai/kimi-k3.1-pro", "A"),
            ("@cf/thinkingmachines/inkling-2-small", "B"),
        ];
        for (raw, want_tier) in cases {
            let got = lookup(raw).unwrap_or_else(|| panic!("expected {raw} to match"));
            assert_eq!(got.tier, *want_tier, "Lookup({raw})");
        }
    }

    /// Mirrors Go anti-false-positive safety: distilled / smaller variants must
    /// never inherit flagship scores.
    #[test]
    fn does_not_match_distilled_or_unknown_variants() {
        for raw in [
            "deepseek-r1-distill-qwen-32b",
            "deepseek-r1-distill-llama-8b",
            "completely-unknown-model-xyz",
            "gemini-helium-mini-99b",
            "",
        ] {
            assert!(lookup(raw).is_none(), "expected {raw} to miss");
        }
    }

    #[test]
    fn gemini_helium_metadata_matches_go() {
        let e = lookup("gemini-helium").expect("gemini-helium");
        assert_eq!(e.aa_intelligence, Some(55));
        assert_eq!(e.aa_speed, Some(243));
        assert_eq!(e.tier, "S");
        assert!(e.free);
        assert!(e.categories.iter().any(|c| c == "agentic"));
    }

    #[test]
    fn resolve_map_keys_by_raw_id_and_omits_misses() {
        let ids = vec![
            "agnes-2-5-flash".to_string(),
            "nope-not-a-model".to_string(),
            "agnes-2-5-flash".to_string(),
        ];
        let m = resolve_map(&ids);
        assert_eq!(m.len(), 1);
        assert!(m.contains_key("agnes-2-5-flash"));
    }
}
