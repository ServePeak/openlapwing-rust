//! Coding agent detection, non-destructive config patching, direct provider
//! mode, config-only credential management, backup/restore, terminal launch,
//! running-session detection, and MCP config management.
//!
//! Mirrors Go `internal/agent/` and `internal/server/` handlers for:
//! - `GET  /api/agents`
//! - `POST /api/agents/apply`
//! - `POST /api/agents/apply-provider`
//! - `GET/POST /api/agents/config-only`
//! - `POST /api/agents/restore`
//! - `POST /api/agents/test`
//! - `POST /api/agents/launch-terminal`
//! - `GET  /api/agents/mcp/status`
//! - `POST /api/agents/mcp/apply`
//! - `POST /api/agents/mcp/remove`

use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(unix)]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    extract::{Query, State},
    http::{header, HeaderValue, Method},
    response::{IntoResponse, Response},
    Json,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::api::{json_error, ApiState};
use crate::device_config;

const CODEX_PROVIDER_KEY: &str = "lapwing";
const LEGACY_CODEX_PROVIDER_AI_GATEWAY: &str = "ai_gateway";
const LEGACY_CODEX_PROVIDER: &str = "gemini_proxy";
const CODEX_DIRECT_PROVIDER_KEY: &str = "direct_provider";

const OPENCODE_PROVIDER_KEY: &str = "lapwing";
const LEGACY_OPENCODE_PROVIDER_KEY: &str = "ai_gateway";
const OPENCODE_DIRECT_PROVIDER_KEY: &str = "direct_provider";
const OPENCODE_SCHEMA_URL: &str = "https://opencode.ai/config.json";
const OPENCODE_V1_PACKAGE: &str = "@ai-sdk/openai-compatible";
const OPENCODE_V2_PACKAGE: &str = "@opencode/ai/providers/openai-compatible";

const OPENCLAW_PROVIDER_KEY: &str = "lapwing";
const LEGACY_OPENCLAW_PROVIDER_KEY: &str = "ai_gateway";
const OPENCLAW_DIRECT_PROVIDER_KEY: &str = "direct_provider";

const PI_PROVIDER_KEY: &str = "lapwing";
const LEGACY_PI_PROVIDER_KEY: &str = "ai_gateway";
const PI_DIRECT_PROVIDER_KEY: &str = "direct_provider";

const LAPWING_MCP_SERVER_NAME: &str = "lapwing";
const INTEGRATION_MODE_PROXY: &str = "proxy";
const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
const MAX_MCP_BODY_BYTES: usize = 64 * 1024;

const SUPPORTED_AGENTS: &[&str] = &[
    "codex", "claude", "opencode", "agy", "openclaw", "hermes", "pi",
];

const CLAUDE_MANAGED_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_VERTEX_BASE_URL",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "CLOUD_ML_REGION",
    "GOOGLE_APPLICATION_CREDENTIALS",
];

const AGY_MANAGED_ENV_KEYS: &[&str] = &[
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_GEMINI_BASE_URL",
    "GEMINI_BASE_URL",
    "GOOGLE_VERTEX_BASE_URL",
];

/// Serializes all reads/writes of agent configs, backups, and state files.
static AGENT_MU: Mutex<()> = Mutex::new(());

fn with_no_store(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn lock_agent_mu() -> std::sync::MutexGuard<'static, ()> {
    AGENT_MU.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn split_utf8_bom(data: &[u8]) -> (&[u8], bool) {
    if let Some(rest) = data.strip_prefix(UTF8_BOM) {
        (rest, true)
    } else {
        (data, false)
    }
}

fn prepend_bom_if_needed(data: &[u8], has_bom: bool) -> Vec<u8> {
    if !has_bom || data.starts_with(UTF8_BOM) {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(UTF8_BOM.len() + data.len());
    out.extend_from_slice(UTF8_BOM);
    out.extend_from_slice(data);
    out
}

fn go_os_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "windows",
        "linux" => "linux",
        _ => "darwin",
    }
}

// ---------------------------------------------------------------------------
// Public DTOs (exact Go JSON shapes)
// ---------------------------------------------------------------------------

fn is_zero_usize_agent(v: &usize) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct AgentInfo {
    pub id: String,
    pub name: String,
    pub config_path: String,
    pub status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub integration_mode: String,
    pub supports_proxy: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub active_mode: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub active_provider: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub active_base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_configured: Option<bool>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub auth_mode: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub masked_api_key: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub active_model: String,
    pub backup_exists: bool,
    pub cli_installed: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cli_path: String,
    #[serde(skip_serializing_if = "is_zero_usize_agent")]
    pub running_sessions: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub host_os: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub install_command: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub install_alt: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub install_url: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ConfigOnlyInspect {
    pub agent_id: String,
    pub config_path: String,
    pub env_path: String,
    pub auth_mode: String,
    pub masked_api_key: String,
    pub has_api_key: bool,
    pub has_oauth_creds: bool,
    pub model: String,
    pub google_project: String,
    pub google_region: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct MCPAgentStatus {
    pub id: String,
    pub name: String,
    pub config_path: String,
    pub supported: bool,
    pub configured: bool,
    pub detected: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub url: String,
}

#[derive(Debug, Clone, Default)]
pub struct ApplyOptions {
    pub gateway_url: String,
    pub default_model: String,
    pub api_key: String,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ConfigOnlyOptions {
    pub auth_mode: String,
    pub api_key: String,
    pub model: String,
    pub google_project: String,
    pub google_region: String,
}

#[derive(Debug, Clone, Default)]
pub struct DirectProviderOptions {
    pub provider_name: String,
    pub provider_type: String,
    pub auth_type: String,
    pub api_key: String,
    pub credentials_json: String,
    pub base_url: String,
    pub custom_base_url: bool,
    pub provider_base_url: String,
    pub gateway_url: String,
    pub project_id: String,
    pub location: String,
    pub model: String,
    pub models: Vec<String>,
}

// ---------------------------------------------------------------------------
// Backup / Snapshot Types (Go agentSnapshot JSON parity)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FileSnapshot {
    path: String,
    existed: bool,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    mode: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    content: Vec<u8>,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StashedField {
    existed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    raw_json: Option<Value>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    str_val: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct AgentSnapshot {
    agent_id: String,
    created_at: i64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    taken_over_without_prior_backup: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    last_contract_key: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    last_applied_fields: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    last_applied_hash: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    target_user_modified: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    extra_applied_hashes: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    extra_user_modified: BTreeMap<String, bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    onboarded_by_gateway: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    field_stash: BTreeMap<String, StashedField>,
    target: FileSnapshot,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    extras: Vec<FileSnapshot>,
}

// ---------------------------------------------------------------------------
// Path & Env Helpers
// ---------------------------------------------------------------------------

pub fn normalize_agent_id(agent_id: &str) -> String {
    let id = agent_id.trim().to_ascii_lowercase();
    match id.as_str() {
        "agy" | "antigravity" | "antigravity-cli" => "agy".to_string(),
        "claudecode" | "claude-code" => "claude".to_string(),
        "open-code" => "opencode".to_string(),
        "openclaw" | "open-claw" => "openclaw".to_string(),
        "hermes" | "hermes-agent" => "hermes".to_string(),
        "pi" | "pi-agent" | "pi-coding-agent" | "pi_agent" => "pi".to_string(),
        other => other.to_string(),
    }
}

fn is_supported_agent(id: &str) -> bool {
    SUPPORTED_AGENTS.contains(&id)
}

fn agent_display_name(agent_id: &str) -> &'static str {
    match normalize_agent_id(agent_id).as_str() {
        "codex" => "Codex",
        "claude" => "Claude Code",
        "opencode" => "OpenCode",
        "agy" => "Antigravity CLI (agy)",
        "openclaw" => "OpenClaw",
        "hermes" => "Hermes Agent",
        "pi" => "Pi",
        _ => "Unknown",
    }
}

fn mcp_agent_display_name(agent_id: &str) -> String {
    match normalize_agent_id(agent_id).as_str() {
        "codex" => "Codex".to_string(),
        "claude" => "Claude Code".to_string(),
        "opencode" => "OpenCode".to_string(),
        "agy" => "Antigravity CLI".to_string(),
        "pi" => "Pi".to_string(),
        "openclaw" => "OpenClaw".to_string(),
        "hermes" => "Hermes".to_string(),
        other => other.to_string(),
    }
}

fn get_home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(h) = std::env::var("USERPROFILE") {
            let t = h.trim();
            if !t.is_empty() {
                return PathBuf::from(t);
            }
        }
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_default().trim())
}

fn get_gateway_private_dir() -> PathBuf {
    for key in ["GATEWAY_HOME", "GATEWAY_DATA_DIR"] {
        if let Ok(v) = std::env::var(key) {
            if !v.is_empty() {
                let p = PathBuf::from(v);
                let _ = std::fs::create_dir_all(&p);
                let _ = crate::paths::chmod(&p, 0o700);
                return p;
            }
        }
    }
    let dir = get_home_dir().join(".lapwing");
    let _ = std::fs::create_dir_all(&dir);
    let _ = crate::paths::chmod(&dir, 0o700);
    dir
}

fn central_backup_path_for(agent_id: &str) -> PathBuf {
    let dir = get_gateway_private_dir().join("agent_backups");
    let _ = std::fs::create_dir_all(&dir);
    let _ = crate::paths::chmod(&dir, 0o700);
    dir.join(format!("{}.json", normalize_agent_id(agent_id)))
}

fn agent_managed_creds_dir() -> PathBuf {
    let dir = get_gateway_private_dir().join("agent_creds");
    let _ = std::fs::create_dir_all(&dir);
    let _ = crate::paths::chmod(&dir, 0o700);
    dir
}

fn active_gcp_creds_file_path(agent_id: &str) -> PathBuf {
    agent_managed_creds_dir().join(format!("{}_active_gcp_creds.json", normalize_agent_id(agent_id)))
}

fn active_agy_env_script_path() -> PathBuf {
    agent_managed_creds_dir().join("agy_active_env.sh")
}

fn mcp_backup_path_for(agent_id: &str) -> PathBuf {
    let dir = get_gateway_private_dir().join("mcp_backups");
    let _ = std::fs::create_dir_all(&dir);
    let _ = crate::paths::chmod(&dir, 0o700);
    dir.join(format!("{}.orig", normalize_agent_id(agent_id)))
}

fn codex_gateway_catalog_path() -> PathBuf {
    get_gateway_private_dir().join("codex_models_catalog.json")
}

fn legacy_codex_catalog_path() -> PathBuf {
    get_codex_config_path()
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("gemini_proxy_models_catalog.json")
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().and_then(|v| {
        let t = v.trim().to_string();
        if t.is_empty() { None } else { Some(t) }
    })
}

fn expand_user_home_path(raw: &str) -> PathBuf {
    let p = raw.trim();
    if p == "~" {
        return get_home_dir();
    }
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        return get_home_dir().join(rest);
    }
    PathBuf::from(p)
}

pub fn get_codex_config_path() -> PathBuf {
    if let Some(custom) = env_nonempty("CODEX_HOME") {
        return PathBuf::from(custom).join("config.toml");
    }
    get_home_dir().join(".codex").join("config.toml")
}

pub fn get_claude_config_path() -> PathBuf {
    if let Some(custom) = env_nonempty("CLAUDE_CONFIG_DIR") {
        return PathBuf::from(custom).join("settings.json");
    }
    get_home_dir().join(".claude").join("settings.json")
}

fn get_claude_onboarding_state_path() -> PathBuf {
    if let Some(custom) = env_nonempty("CLAUDE_CONFIG_DIR") {
        return PathBuf::from(custom).join(".claude.json");
    }
    get_home_dir().join(".claude.json")
}

pub fn get_opencode_config_path() -> PathBuf {
    if let Some(custom) = env_nonempty("OPENCODE_CONFIG") {
        return PathBuf::from(custom);
    }
    if let Some(custom_dir) = env_nonempty("OPENCODE_CONFIG_DIR") {
        let dir = PathBuf::from(custom_dir);
        let j = dir.join("opencode.json");
        if j.exists() {
            return j;
        }
        let jc = dir.join("opencode.jsonc");
        if jc.exists() {
            return jc;
        }
        return j;
    }
    let base_dir = if let Some(xdg) = env_nonempty("XDG_CONFIG_HOME") {
        PathBuf::from(xdg).join("opencode")
    } else {
        get_home_dir().join(".config").join("opencode")
    };
    let primary = base_dir.join("opencode.json");
    if primary.exists() {
        return primary;
    }
    let jsonc = base_dir.join("opencode.jsonc");
    if jsonc.exists() {
        return jsonc;
    }
    let legacy = get_home_dir().join(".opencode").join("config.json");
    if is_legacy_opencode_config_managed(&legacy) {
        return legacy;
    }
    primary
}

fn resolve_opencode_active_target_path() -> PathBuf {
    if let Some(snap) = load_existing_snapshot_locked("opencode") {
        if !snap.target.path.is_empty() {
            return PathBuf::from(snap.target.path);
        }
    }
    get_opencode_config_path()
}

pub fn get_agy_config_path() -> PathBuf {
    get_home_dir()
        .join(".gemini")
        .join("antigravity-cli")
        .join("settings.json")
}

pub fn get_openclaw_config_path() -> PathBuf {
    if let Some(custom) = env_nonempty("OPENCLAW_CONFIG_PATH") {
        return PathBuf::from(custom);
    }
    if let Some(custom_dir) = env_nonempty("OPENCLAW_STATE_DIR") {
        return PathBuf::from(custom_dir).join("openclaw.json");
    }
    get_home_dir().join(".openclaw").join("openclaw.json")
}

fn get_hermes_home_dir() -> PathBuf {
    if let Some(custom) = env_nonempty("HERMES_HOME") {
        return PathBuf::from(custom);
    }
    get_home_dir().join(".hermes")
}

pub fn get_hermes_config_path() -> PathBuf {
    get_hermes_home_dir().join("config.yaml")
}

pub fn get_hermes_env_path() -> PathBuf {
    get_hermes_home_dir().join(".env")
}

pub fn get_pi_agent_dir() -> PathBuf {
    if let Some(custom) = env_nonempty("PI_CODING_AGENT_DIR") {
        return expand_user_home_path(&custom);
    }
    get_home_dir().join(".pi").join("agent")
}

pub fn get_pi_models_config_path() -> PathBuf {
    get_pi_agent_dir().join("models.json")
}

pub fn get_pi_settings_config_path() -> PathBuf {
    get_pi_agent_dir().join("settings.json")
}

fn mcp_config_path_for(agent_id: &str) -> Option<PathBuf> {
    match normalize_agent_id(agent_id).as_str() {
        "codex" => Some(get_codex_config_path()),
        "claude" => Some(get_claude_onboarding_state_path()),
        "opencode" => Some(resolve_opencode_active_target_path()),
        "agy" => Some(get_home_dir().join(".gemini").join("config").join("mcp_config.json")),
        "pi" => Some(get_pi_agent_dir().join("mcp.json")),
        "openclaw" => Some(get_openclaw_config_path()),
        "hermes" => Some(get_hermes_config_path()),
        _ => None,
    }
}

fn resolve_writable_target_path(path: &Path) -> PathBuf {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    }
}

fn write_file_atomic(path: &Path, data: &[u8], default_mode: u32) -> Result<(), String> {
    let target = resolve_writable_target_path(path);
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut mode = default_mode;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(&target) {
            mode = meta.permissions().mode() & 0o777;
        }
    }
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let tmp_name = format!(
        ".{}.tmp-{}-{}",
        target
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    );
    let tmp = dir.join(tmp_name);
    let res = (|| -> Result<(), String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&tmp)
                .map_err(|e| e.to_string())?;
            f.write_all(data).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
        }
        std::fs::rename(&tmp, &target).map_err(|e| e.to_string())?;
        let _ = crate::paths::chmod(&target, mode);
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn posix_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

// ---------------------------------------------------------------------------
// URL Comparison Helpers
// ---------------------------------------------------------------------------

fn split_url_scheme_host_port_path(raw: &str) -> Option<(String, String, u16, String)> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    let scheme_l = scheme.to_ascii_lowercase();
    if scheme_l != "http" && scheme_l != "https" {
        return None;
    }
    let (authority, path) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    let default_port = if scheme_l == "https" { 443 } else { 80 };
    let (host, port) = if let Some(after) = host_port.strip_prefix('[') {
        let end = after.find(']')?;
        let h = &after[..end];
        let rem = &after[end + 1..];
        let p = if let Some(ps) = rem.strip_prefix(':') {
            ps.parse::<u16>().ok()?
        } else {
            default_port
        };
        (h.to_ascii_lowercase(), p)
    } else if let Some((h, ps)) = host_port.rsplit_once(':') {
        let p = ps.parse::<u16>().ok()?;
        (h.to_ascii_lowercase(), p)
    } else {
        (host_port.to_ascii_lowercase(), default_port)
    };
    if host.is_empty() {
        return None;
    }
    Some((scheme_l, host, port, path.to_string()))
}

fn norm_loopback_host(h: &str) -> &str {
    match h {
        "localhost" | "127.0.0.1" | "::1" | "0.0.0.0" => "127.0.0.1",
        other => other,
    }
}

fn same_url_host_port(candidate: &str, gateway_url: &str) -> bool {
    let Some((_, ch, cp, _)) = split_url_scheme_host_port_path(candidate) else {
        return false;
    };
    let Some((_, gh, gp, _)) = split_url_scheme_host_port_path(gateway_url) else {
        return false;
    };
    cp == gp && norm_loopback_host(&ch) == norm_loopback_host(&gh)
}

fn is_loopback_base_url(raw: &str) -> bool {
    let Some((_, host, _, _)) = split_url_scheme_host_port_path(raw) else {
        return false;
    };
    matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "0.0.0.0")
}

fn validate_direct_base_url(raw: &str, gateway_url: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if split_url_scheme_host_port_path(trimmed).is_none() {
        return Err(format!(
            "invalid direct base URL ({trimmed}): must start with http:// or https:// and include a valid host"
        ));
    }
    if !gateway_url.trim().is_empty() && same_url_host_port(trimmed, gateway_url) {
        return Err(format!(
            "direct base URL cannot point to the local gateway ({trimmed}); switch to gateway mode instead"
        ));
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

fn normalize_openai_v1_base_url(clean: &str, default_official: &str) -> String {
    if clean.is_empty() {
        return default_official.to_string();
    }
    if let Some((_, _, _, path)) = split_url_scheme_host_port_path(clean) {
        if path.is_empty() || path == "/" {
            return format!("{clean}/v1");
        }
    }
    clean.to_string()
}

fn normalize_anthropic_direct_base_url(clean: &str) -> String {
    let t = clean.trim().trim_end_matches('/');
    if let Some(stripped) = t.strip_suffix("/v1") {
        stripped.trim_end_matches('/').to_string()
    } else {
        t.to_string()
    }
}

fn same_direct_base_url(live_url: &str, expected_url: &str) -> bool {
    let l = live_url.trim().trim_end_matches('/');
    let e = expected_url.trim().trim_end_matches('/');
    if l.is_empty() || e.is_empty() {
        return l.is_empty() && e.is_empty();
    }
    l.eq_ignore_ascii_case(e)
}

// ---------------------------------------------------------------------------
// JSONC Strip / Parse / Surgical Comment-Preserving Editor
// ---------------------------------------------------------------------------

fn strip_jsonc(src: &[u8]) -> Vec<u8> {
    let mut no_comments = Vec::with_capacity(src.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0;
    while i < src.len() {
        let ch = src[i];
        if in_string {
            no_comments.push(ch);
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if ch == b'"' {
            in_string = true;
            no_comments.push(ch);
            i += 1;
            continue;
        }
        if ch == b'/' && i + 1 < src.len() {
            if src[i + 1] == b'/' {
                i += 2;
                while i < src.len() && src[i] != b'\n' {
                    i += 1;
                }
                if i < src.len() && src[i] == b'\n' {
                    no_comments.push(b'\n');
                    i += 1;
                }
                continue;
            }
            if src[i + 1] == b'*' {
                if let Some(rel_end) = src[i + 2..].windows(2).position(|w| w == b"*/") {
                    for &b in &src[i + 2..i + 2 + rel_end] {
                        if b == b'\n' {
                            no_comments.push(b'\n');
                        }
                    }
                    i = i + 2 + rel_end + 2;
                    continue;
                }
                no_comments.extend_from_slice(&src[i..]);
                break;
            }
        }
        no_comments.push(ch);
        i += 1;
    }

    let mut out = Vec::with_capacity(no_comments.len());
    in_string = false;
    escaped = false;
    i = 0;
    while i < no_comments.len() {
        let ch = no_comments[i];
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if ch == b'"' {
            in_string = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == b',' {
            let mut j = i + 1;
            while j < no_comments.len() && matches!(no_comments[j], b' ' | b'\t' | b'\r' | b'\n') {
                j += 1;
            }
            if j < no_comments.len() && matches!(no_comments[j], b'}' | b']') {
                i += 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn mask_jsonc_in_place(src: &[u8]) -> Vec<u8> {
    let mut masked = src.to_vec();
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0;
    while i < masked.len() {
        let ch = masked[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if ch == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if ch == b'/' && i + 1 < masked.len() {
            if masked[i + 1] == b'/' {
                masked[i] = b' ';
                masked[i + 1] = b' ';
                i += 2;
                while i < masked.len() && masked[i] != b'\n' {
                    if masked[i] != b'\r' {
                        masked[i] = b' ';
                    }
                    i += 1;
                }
                continue;
            }
            if masked[i + 1] == b'*' {
                if let Some(rel_end) = masked[i + 2..].windows(2).position(|w| w == b"*/") {
                    for k in i..i + 2 + rel_end + 2 {
                        if masked[k] != b'\n' && masked[k] != b'\r' {
                            masked[k] = b' ';
                        }
                    }
                    i = i + 2 + rel_end + 2;
                    continue;
                }
                break;
            }
        }
        i += 1;
    }

    in_string = false;
    escaped = false;
    i = 0;
    while i < masked.len() {
        let ch = masked[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if ch == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if ch == b',' {
            let mut j = i + 1;
            while j < masked.len() && matches!(masked[j], b' ' | b'\t' | b'\r' | b'\n') {
                j += 1;
            }
            if j < masked.len() && matches!(masked[j], b'}' | b']') {
                masked[i] = b' ';
            }
        }
        i += 1;
    }
    masked
}

fn parse_jsonc_map(raw: &[u8]) -> Result<Map<String, Value>, String> {
    let (body, _) = split_utf8_bom(raw);
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Map::new());
    }
    let val: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => {
            let stripped = strip_jsonc(body);
            serde_json::from_slice(&stripped).map_err(|e| format!("invalid JSON/JSONC: {e}"))?
        }
    };
    match val {
        Value::Object(m) => Ok(m),
        Value::Null => Ok(Map::new()),
        _ => Err("expected top-level JSON object".to_string()),
    }
}

struct JsonMemberSpan {
    key: String,
    key_start: usize,
    val_start: usize,
    val_end: usize,
    comma_pos: Option<usize>,
    prev_comma: Option<usize>,
}

struct JsonObjectSpan {
    open_brace: usize,
    close_brace: usize,
    members: Vec<JsonMemberSpan>,
}

fn skip_masked_ws(b: &[u8], mut pos: usize) -> usize {
    while pos < b.len() && matches!(b[pos], b' ' | b'\t' | b'\r' | b'\n') {
        pos += 1;
    }
    pos
}

fn scan_json_string_end(b: &[u8], start_quote: usize) -> Result<(String, usize), String> {
    if start_quote >= b.len() || b[start_quote] != b'"' {
        return Err(format!("expected '\"' at {start_quote}"));
    }
    let mut escaped = false;
    for i in start_quote + 1..b.len() {
        let ch = b[i];
        if escaped {
            escaped = false;
            continue;
        }
        if ch == b'\\' {
            escaped = true;
            continue;
        }
        if ch == b'"' {
            let decoded: String =
                serde_json::from_slice(&b[start_quote..=i]).map_err(|e| e.to_string())?;
            return Ok((decoded, i + 1));
        }
    }
    Err(format!("unterminated JSON string at {start_quote}"))
}

fn scan_json_value_end(b: &[u8], start: usize) -> Result<usize, String> {
    let start = skip_masked_ws(b, start);
    if start >= b.len() {
        return Err("unexpected EOF scanning value".to_string());
    }
    match b[start] {
        b'"' => Ok(scan_json_string_end(b, start)?.1),
        b'{' | b'[' => {
            let open_ch = b[start];
            let close_ch = if open_ch == b'[' { b']' } else { b'}' };
            let mut depth = 1usize;
            let mut in_str = false;
            let mut esc = false;
            for i in start + 1..b.len() {
                let ch = b[i];
                if in_str {
                    if esc {
                        esc = false;
                    } else if ch == b'\\' {
                        esc = true;
                    } else if ch == b'"' {
                        in_str = false;
                    }
                    continue;
                }
                if ch == b'"' {
                    in_str = true;
                    continue;
                }
                if ch == open_ch {
                    depth += 1;
                } else if ch == close_ch {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(i + 1);
                    }
                }
            }
            Err(format!("unterminated container starting at {start}"))
        }
        _ => {
            let mut i = start;
            while i < b.len()
                && !matches!(b[i], b' ' | b'\t' | b'\r' | b'\n' | b',' | b'}' | b']')
            {
                i += 1;
            }
            if i == start {
                return Err(format!("invalid token at {start}"));
            }
            Ok(i)
        }
    }
}

fn parse_json_object_at(masked: &[u8], start: usize) -> Result<JsonObjectSpan, String> {
    let mut pos = skip_masked_ws(masked, start);
    if pos >= masked.len() || masked[pos] != b'{' {
        return Err("expected JSON object '{'".to_string());
    }
    let open_brace = pos;
    pos += 1;
    let mut members = Vec::new();
    let mut last_comma = None;
    loop {
        pos = skip_masked_ws(masked, pos);
        if pos >= masked.len() {
            return Err("unterminated JSON object".to_string());
        }
        if masked[pos] == b'}' {
            return Ok(JsonObjectSpan {
                open_brace,
                close_brace: pos,
                members,
            });
        }
        if masked[pos] != b'"' {
            return Err(format!("expected object key at {pos}"));
        }
        let key_start = pos;
        let (key, after_key) = scan_json_string_end(masked, pos)?;
        let colon_pos = skip_masked_ws(masked, after_key);
        if colon_pos >= masked.len() || masked[colon_pos] != b':' {
            return Err(format!("expected ':' after key {key:?}"));
        }
        let val_start = skip_masked_ws(masked, colon_pos + 1);
        let val_end = scan_json_value_end(masked, val_start)?;
        let next_pos = skip_masked_ws(masked, val_end);
        let comma_pos = if next_pos < masked.len() && masked[next_pos] == b',' {
            pos = next_pos + 1;
            Some(next_pos)
        } else {
            pos = next_pos;
            None
        };
        members.push(JsonMemberSpan {
            key,
            key_start,
            val_start,
            val_end,
            comma_pos,
            prev_comma: last_comma,
        });
        last_comma = comma_pos;
    }
}

fn detect_json_style(raw: &[u8]) -> (&'static str, &'static str) {
    let newline = if raw.windows(2).any(|w| w == b"\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let text = String::from_utf8_lossy(raw);
    for line in text.split('\n') {
        let trimmed = line.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() || trimmed.len() == line.len() {
            continue;
        }
        let ws = &line[..line.len() - trimmed.len()];
        if ws.starts_with('\t') {
            return ("\t", newline);
        }
        if ws.bytes().all(|b| b == b' ') {
            return match ws.len() {
                4 => ("    ", newline),
                _ => ("  ", newline),
            };
        }
    }
    ("  ", newline)
}

fn line_indent_at(raw: &[u8], offset: usize) -> String {
    let mut line_start = offset;
    while line_start > 0 && raw[line_start - 1] != b'\n' {
        line_start -= 1;
    }
    let mut i = line_start;
    while i < offset && matches!(raw[i], b' ' | b'\t') {
        i += 1;
    }
    String::from_utf8_lossy(&raw[line_start..i]).into_owned()
}

fn format_indented_json_value(
    val: &Value,
    base_indent: &str,
    indent_unit: &str,
    newline: &str,
) -> Result<Vec<u8>, String> {
    let pretty = serde_json::to_string_pretty(val).map_err(|e| e.to_string())?;
    let mut out = String::new();
    for (idx, line) in pretty.split('\n').enumerate() {
        if idx > 0 {
            out.push_str(newline);
            out.push_str(base_indent);
        }
        // Re-indent serde's 2-space pretty output when indent_unit differs.
        if indent_unit != "  " {
            let trimmed = line.trim_start_matches(' ');
            let spaces = line.len() - trimmed.len();
            for _ in 0..(spaces / 2) {
                out.push_str(indent_unit);
            }
            out.push_str(trimmed);
        } else {
            out.push_str(line);
        }
    }
    Ok(out.into_bytes())
}

fn find_raw_comma_after_value(raw: &[u8], val_end: usize, limit: usize) -> Option<usize> {
    let limit = limit.min(raw.len());
    let mut i = val_end;
    while i < limit {
        let ch = raw[i];
        if matches!(ch, b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
            continue;
        }
        if ch == b'/' && i + 1 < limit {
            if raw[i + 1] == b'/' {
                i += 2;
                while i < limit && raw[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if raw[i + 1] == b'*' {
                if let Some(rel) = raw[i + 2..limit].windows(2).position(|w| w == b"*/") {
                    i = i + 2 + rel + 2;
                    continue;
                }
                break;
            }
        }
        if ch == b',' {
            return Some(i);
        }
        break;
    }
    None
}

fn find_safe_line_end_after(raw: &[u8], start: usize, limit: usize) -> Option<usize> {
    let limit = limit.min(raw.len());
    let mut i = start;
    while i < limit {
        let ch = raw[i];
        if ch == b'\n' {
            return Some(i + 1);
        }
        if ch == b'/' && i + 1 < limit {
            if raw[i + 1] == b'/' {
                i += 2;
                while i < limit && raw[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if raw[i + 1] == b'*' {
                if let Some(rel) = raw[i + 2..limit].windows(2).position(|w| w == b"*/") {
                    i = i + 2 + rel + 2;
                    continue;
                }
                return None;
            }
        }
        i += 1;
    }
    None
}

fn set_jsonc_member_at_object(
    raw: &[u8],
    obj_offset: usize,
    key: &str,
    val: &Value,
) -> Result<Vec<u8>, String> {
    let masked = mask_jsonc_in_place(raw);
    let obj = parse_json_object_at(&masked, obj_offset)?;
    let (indent_unit, nl) = detect_json_style(raw);

    for m in &obj.members {
        if m.key == key {
            let member_indent = line_indent_at(raw, m.key_start);
            let formatted = format_indented_json_value(val, &member_indent, indent_unit, nl)?;
            let mut out = Vec::with_capacity(raw.len() - (m.val_end - m.val_start) + formatted.len());
            out.extend_from_slice(&raw[..m.val_start]);
            out.extend_from_slice(&formatted);
            out.extend_from_slice(&raw[m.val_end..]);
            return Ok(out);
        }
    }

    let key_json = serde_json::to_string(key).map_err(|e| e.to_string())?;
    let obj_indent = line_indent_at(raw, obj.open_brace);
    let member_indent = obj
        .members
        .last()
        .map(|m| line_indent_at(raw, m.key_start))
        .unwrap_or_else(|| format!("{obj_indent}{indent_unit}"));
    let formatted = format_indented_json_value(val, &member_indent, indent_unit, nl)?;
    let formatted_str = String::from_utf8_lossy(&formatted);
    let entry_str = format!("{member_indent}{key_json}: {formatted_str}");

    if obj.members.is_empty() {
        let inner = &raw[obj.open_brace + 1..obj.close_brace];
        if inner.iter().all(|b| b.is_ascii_whitespace()) {
            let replacement = format!("{{{nl}{entry_str}{nl}{obj_indent}}}");
            let mut out = Vec::with_capacity(raw.len() + replacement.len());
            out.extend_from_slice(&raw[..obj.open_brace]);
            out.extend_from_slice(replacement.as_bytes());
            out.extend_from_slice(&raw[obj.close_brace + 1..]);
            return Ok(out);
        }
        let mut insert_pos = obj.close_brace;
        while insert_pos > obj.open_brace + 1 && matches!(raw[insert_pos - 1], b' ' | b'\t') {
            insert_pos -= 1;
        }
        let mut insertion = format!("{entry_str}{nl}{obj_indent}");
        if insert_pos > obj.open_brace + 1 && raw[insert_pos - 1] != b'\n' {
            insertion = format!("{nl}{insertion}");
        }
        let mut out = Vec::with_capacity(raw.len() + insertion.len());
        out.extend_from_slice(&raw[..insert_pos]);
        out.extend_from_slice(insertion.as_bytes());
        out.extend_from_slice(&raw[obj.close_brace..]);
        return Ok(out);
    }

    let last = obj.members.last().unwrap();
    if let Some(raw_trail) = find_raw_comma_after_value(raw, last.val_end, obj.close_brace) {
        if let Some(insert_at) = find_safe_line_end_after(raw, raw_trail + 1, obj.close_brace) {
            let insertion = format!("{entry_str},{nl}");
            let mut out = Vec::with_capacity(raw.len() + insertion.len());
            out.extend_from_slice(&raw[..insert_at]);
            out.extend_from_slice(insertion.as_bytes());
            out.extend_from_slice(&raw[insert_at..]);
            return Ok(out);
        }
        let insertion = format!("{nl}{entry_str}");
        let mut out = Vec::with_capacity(raw.len() + insertion.len());
        out.extend_from_slice(&raw[..raw_trail + 1]);
        out.extend_from_slice(insertion.as_bytes());
        out.extend_from_slice(&raw[raw_trail + 1..]);
        return Ok(out);
    }

    if let Some(after_line) = find_safe_line_end_after(raw, last.val_end, obj.close_brace) {
        let mut out = Vec::with_capacity(raw.len() + entry_str.len() + 4);
        out.extend_from_slice(&raw[..last.val_end]);
        out.push(b',');
        out.extend_from_slice(&raw[last.val_end..after_line]);
        out.extend_from_slice(entry_str.as_bytes());
        out.extend_from_slice(nl.as_bytes());
        out.extend_from_slice(&raw[after_line..]);
        return Ok(out);
    }

    let inline_val = serde_json::to_string(val).map_err(|e| e.to_string())?;
    let inline_entry = format!(", {key_json}: {inline_val}");
    let mut out = Vec::with_capacity(raw.len() + inline_entry.len());
    out.extend_from_slice(&raw[..last.val_end]);
    out.extend_from_slice(inline_entry.as_bytes());
    out.extend_from_slice(&raw[last.val_end..]);
    Ok(out)
}

fn expand_member_line_bounds(
    raw: &[u8],
    min_bound: usize,
    max_bound: usize,
    start: usize,
    end: usize,
) -> (usize, usize) {
    let mut line_start = start;
    while line_start > min_bound && matches!(raw[line_start - 1], b' ' | b'\t') {
        line_start -= 1;
    }
    let is_start_of_line = line_start == min_bound || raw[line_start - 1] == b'\n';
    let mut i = end;
    while i < max_bound && matches!(raw[i], b' ' | b'\t' | b',') {
        i += 1;
    }
    if i + 1 < max_bound && raw[i] == b'/' && raw[i + 1] == b'/' {
        while i < max_bound && raw[i] != b'\n' {
            i += 1;
        }
    }
    if is_start_of_line {
        if i + 1 < max_bound && raw[i] == b'\r' && raw[i + 1] == b'\n' {
            return (line_start, i + 2);
        }
        if i < max_bound && raw[i] == b'\n' {
            return (line_start, i + 1);
        }
    }
    (start, i)
}

fn delete_jsonc_member_at_object(
    raw: &[u8],
    obj_offset: usize,
    key: &str,
) -> Result<Vec<u8>, String> {
    let masked = mask_jsonc_in_place(raw);
    let obj = parse_json_object_at(&masked, obj_offset)?;
    let Some(target_idx) = obj.members.iter().position(|m| m.key == key) else {
        return Ok(raw.to_vec());
    };
    let m = &obj.members[target_idx];
    if obj.members.len() == 1 {
        let (cut_s, cut_e) =
            expand_member_line_bounds(raw, obj.open_brace + 1, obj.close_brace, m.key_start, m.val_end);
        let mut out = Vec::with_capacity(raw.len());
        out.extend_from_slice(&raw[..cut_s]);
        out.extend_from_slice(&raw[cut_e..]);
        return Ok(out);
    }
    if let Some(comma) = m.comma_pos {
        let (cut_s, cut_e) = expand_member_line_bounds(
            raw,
            obj.open_brace + 1,
            obj.members[target_idx + 1].key_start,
            m.key_start,
            comma + 1,
        );
        let mut out = Vec::with_capacity(raw.len());
        out.extend_from_slice(&raw[..cut_s]);
        out.extend_from_slice(&raw[cut_e..]);
        return Ok(out);
    }
    let raw_trail = find_raw_comma_after_value(raw, m.val_end, obj.close_brace);
    let end_bound = raw_trail.map(|p| p + 1).unwrap_or(m.val_end).max(m.val_end);
    let (cut_s, cut_e) = expand_member_line_bounds(
        raw,
        obj.members[target_idx - 1].val_end,
        obj.close_brace,
        m.key_start,
        end_bound,
    );
    if raw_trail.is_none() {
        if let Some(prev_comma) = m.prev_comma {
            if prev_comma < cut_s {
                let mut out = Vec::with_capacity(raw.len());
                out.extend_from_slice(&raw[..prev_comma]);
                out.extend_from_slice(&raw[prev_comma + 1..cut_s]);
                out.extend_from_slice(&raw[cut_e..]);
                return Ok(out);
            }
        }
    }
    let mut out = Vec::with_capacity(raw.len());
    out.extend_from_slice(&raw[..cut_s]);
    out.extend_from_slice(&raw[cut_e..]);
    Ok(out)
}

const ERR_JSONC_NULL: &str = "JSONC field is null";

fn find_nested_object_offset(raw: &[u8], path: &[&str]) -> Result<Option<usize>, String> {
    let masked = mask_jsonc_in_place(raw);
    let mut cur_offset = 0;
    for seg in path {
        let obj = parse_json_object_at(&masked, cur_offset)?;
        let mut found = false;
        for m in obj.members {
            if m.key == *seg {
                let vpos = skip_masked_ws(&masked, m.val_start);
                if vpos < masked.len() && masked[vpos] == b'{' {
                    cur_offset = vpos;
                    found = true;
                    break;
                }
                if masked.get(vpos..vpos + 4) == Some(b"null") {
                    return Err(format!("field {seg:?}: {ERR_JSONC_NULL}"));
                }
                return Err(format!("field {seg:?} is not a JSON object"));
            }
        }
        if !found {
            return Ok(None);
        }
    }
    Ok(Some(cur_offset))
}

fn set_jsonc_path(raw: &[u8], val: &Value, path: &[&str]) -> Result<Vec<u8>, String> {
    if path.is_empty() {
        return Ok(raw.to_vec());
    }
    let (body_slice, has_bom) = split_utf8_bom(raw);
    let mut body = if body_slice.iter().all(|b| b.is_ascii_whitespace()) {
        b"{}\n".to_vec()
    } else {
        let masked_check = mask_jsonc_in_place(body_slice);
        let p_check = skip_masked_ws(&masked_check, 0);
        if p_check >= masked_check.len() {
            let mut trimmed = body_slice.to_vec();
            while trimmed
                .last()
                .map(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
                .unwrap_or(false)
            {
                trimmed.pop();
            }
            trimmed.extend_from_slice(b"\n{}\n");
            trimmed
        } else if masked_check.get(p_check..p_check + 4) == Some(b"null") {
            let mut rebuilt = Vec::with_capacity(body_slice.len());
            rebuilt.extend_from_slice(&body_slice[..p_check]);
            rebuilt.extend_from_slice(b"{}");
            rebuilt.extend_from_slice(&body_slice[p_check + 4..]);
            rebuilt
        } else {
            body_slice.to_vec()
        }
    };

    for depth in 0..path.len() - 1 {
        let parent_path = &path[..depth];
        let child_key = path[depth];
        let parent_off = find_nested_object_offset(&body, parent_path)?
            .ok_or_else(|| format!("parent path {parent_path:?} missing"))?;
        match find_nested_object_offset(&body, &path[..=depth]) {
            Ok(Some(_)) => {}
            Ok(None) => {
                body = set_jsonc_member_at_object(&body, parent_off, child_key, &json!({}))?;
            }
            Err(e) if e.contains(ERR_JSONC_NULL) => {
                body = set_jsonc_member_at_object(&body, parent_off, child_key, &json!({}))?;
            }
            Err(e) => return Err(e),
        }
    }

    let target_off = find_nested_object_offset(&body, &path[..path.len() - 1])?
        .ok_or_else(|| format!("failed to resolve parent object for {path:?}"))?;
    let updated = set_jsonc_member_at_object(&body, target_off, path[path.len() - 1], val)?;
    parse_jsonc_map(&updated).map_err(|e| format!("surgical JSONC patch validation failed: {e}"))?;
    Ok(prepend_bom_if_needed(&updated, has_bom))
}

fn delete_jsonc_path(raw: &[u8], path: &[&str]) -> Result<Vec<u8>, String> {
    if path.is_empty() {
        return Ok(raw.to_vec());
    }
    let (body_slice, has_bom) = split_utf8_bom(raw);
    if body_slice.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(raw.to_vec());
    }
    let Some(target_off) = find_nested_object_offset(body_slice, &path[..path.len() - 1])? else {
        return Ok(raw.to_vec());
    };
    let updated = delete_jsonc_member_at_object(body_slice, target_off, path[path.len() - 1])?;
    parse_jsonc_map(&updated)
        .map_err(|e| format!("surgical JSONC delete validation failed: {e}"))?;
    Ok(prepend_bom_if_needed(&updated, has_bom))
}

fn is_json_object_empty(raw: &[u8], path: &[&str]) -> bool {
    let (body, _) = split_utf8_bom(raw);
    let masked = mask_jsonc_in_place(body);
    match find_nested_object_offset(body, path) {
        Ok(Some(off)) => parse_json_object_at(&masked, off)
            .map(|o| o.members.is_empty())
            .unwrap_or(false),
        Ok(None) => true,
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// TOML Helpers (fail-closed validation via `toml::Value`)
// ---------------------------------------------------------------------------

fn validate_toml(content: &str) -> Result<toml::Value, String> {
    if content.trim().is_empty() {
        return Ok(toml::Value::Table(toml::map::Map::new()));
    }
    toml::from_str::<toml::Value>(content).map_err(|e| e.to_string())
}

fn parse_toml_header_line(trimmed: &str) -> Option<String> {
    if !trimmed.starts_with('[') || trimmed.starts_with("[[") {
        return None;
    }
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut close_idx = None;
    let bytes = trimmed.as_bytes();
    for (i, &ch) in bytes.iter().enumerate().skip(1) {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == b'\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            b'"' => in_double = true,
            b'\'' => in_single = true,
            b']' => {
                close_idx = Some(i);
                break;
            }
            _ => {}
        }
    }
    let idx = close_idx?;
    let after = trimmed[idx + 1..].trim();
    if !after.is_empty() && !after.starts_with('#') {
        return None;
    }
    Some(trimmed[..=idx].to_string())
}

fn is_same_or_sub_toml_table(hdr: &str, target: &str) -> bool {
    let h = hdr.trim().trim_start_matches('[').trim_end_matches(']').trim();
    let t = target.trim().trim_start_matches('[').trim_end_matches(']').trim();
    h == t || h.starts_with(&format!("{t}."))
}

fn replace_toml_section(content: &str, section_header: &str, new_section: &str) -> String {
    let mut lines: Vec<&str> = content.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len() + 8);
    let mut skipping = false;
    let mut found = false;
    for line in lines.drain(..) {
        let trimmed = line.trim();
        if let Some(hdr) = parse_toml_header_line(trimmed) {
            if is_same_or_sub_toml_table(&hdr, section_header) {
                skipping = true;
                found = true;
                continue;
            }
            skipping = false;
        } else if trimmed.starts_with("[[") && trimmed.contains("]]") {
            skipping = false;
        }
        if !skipping {
            out.push(line.to_string());
        }
    }
    let _ = found;
    while out.last().map(|s| s.trim().is_empty()).unwrap_or(false) {
        out.pop();
    }
    let mut result = out.join("\n");
    if !new_section.trim().is_empty() {
        if !result.is_empty() {
            result.push_str("\n\n");
        }
        result.push_str(new_section.trim_end());
        result.push('\n');
    } else if !result.is_empty() {
        result.push('\n');
    }
    result
}

fn remove_top_level_toml_keys(original: &str, keys: &[&str]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut in_table = false;
    for line in original.lines() {
        let trimmed = line.trim();
        if !in_table
            && (parse_toml_header_line(trimmed).is_some()
                || (trimmed.starts_with("[[") && trimmed.contains("]]")))
        {
            in_table = true;
        }
        if !in_table && !trimmed.starts_with('#') {
            if let Some((k, _)) = trimmed.split_once('=') {
                let key = k.trim().trim_matches('"').trim_matches('\'');
                if keys.contains(&key) {
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }
    let mut res = out.join("\n");
    if !res.is_empty() {
        res.push('\n');
    }
    res
}

fn patch_toml_top_level(original: &str, updates: &[(&str, &str)]) -> String {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut lines_out: Vec<String> = Vec::new();
    let mut first_table_idx: Option<usize> = None;

    for line in original.lines() {
        let trimmed = line.trim();
        if first_table_idx.is_none()
            && (parse_toml_header_line(trimmed).is_some()
                || (trimmed.starts_with("[[") && trimmed.contains("]]")))
        {
            first_table_idx = Some(lines_out.len());
        }
        if first_table_idx.is_none() && !trimmed.starts_with('#') {
            if let Some((k, _)) = trimmed.split_once('=') {
                let key = k.trim().trim_matches('"').trim_matches('\'');
                if let Some((_, val)) = updates.iter().find(|(uk, _)| *uk == key) {
                    let quoted = serde_json::to_string(val).unwrap_or_else(|_| format!("\"{val}\""));
                    lines_out.push(format!("{key} = {quoted}"));
                    seen.insert(key);
                    continue;
                }
            }
        }
        lines_out.push(line.to_string());
    }

    let mut missing: Vec<String> = Vec::new();
    for (k, v) in updates {
        if !seen.contains(k) {
            let quoted = serde_json::to_string(v).unwrap_or_else(|_| format!("\"{v}\""));
            missing.push(format!("{k} = {quoted}"));
        }
    }
    if !missing.is_empty() {
        let insert_at = first_table_idx.unwrap_or(lines_out.len());
        if insert_at > 0 && !lines_out[insert_at - 1].trim().is_empty() && first_table_idx.is_some() {
            missing.push(String::new());
        }
        for (i, line) in missing.into_iter().enumerate() {
            lines_out.insert(insert_at + i, line);
        }
    }
    let mut res = lines_out.join("\n");
    if !res.is_empty() {
        res.push('\n');
    }
    res
}

fn extract_top_level_toml_string(content: &str, key: &str) -> String {
    if let Ok(toml::Value::Table(tbl)) = toml::from_str::<toml::Value>(content) {
        if let Some(toml::Value::String(s)) = tbl.get(key) {
            return s.trim().to_string();
        }
    }
    for line in content.lines() {
        let trimmed = line.trim();
        if parse_toml_header_line(trimmed).is_some() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim() == key {
                return v
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .to_string();
            }
        }
    }
    String::new()
}

// ---------------------------------------------------------------------------
// Simple YAML Helpers (Hermes config.yaml & mcp_servers)
// ---------------------------------------------------------------------------

fn detect_yaml_newline(body: &[u8]) -> &'static str {
    if body.windows(2).any(|w| w == b"\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

fn split_yaml_lines(body: &[u8]) -> Vec<String> {
    let s = String::from_utf8_lossy(body).replace("\r\n", "\n");
    let s = s.strip_suffix('\n').unwrap_or(&s);
    if s.is_empty() {
        Vec::new()
    } else {
        s.split('\n').map(|l| l.to_string()).collect()
    }
}

fn leading_indent_len(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ').count()
}

fn is_yaml_blank_or_comment(line: &str) -> bool {
    let t = line.trim();
    t.is_empty() || t.starts_with('#')
}

fn strip_yaml_inline_comment(s: &str) -> String {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = s.as_bytes();
    for i in 0..bytes.len() {
        let ch = bytes[i];
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == b'\'' {
                in_single = false;
            }
            continue;
        }
        if ch == b'"' {
            in_double = true;
        } else if ch == b'\'' {
            in_single = true;
        } else if ch == b'#' && (i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') {
            return s[..i].trim_end_matches([' ', '\t']).to_string();
        }
    }
    s.trim_end_matches([' ', '\t']).to_string()
}

fn split_yaml_key_value(trimmed: &str) -> Option<(String, String)> {
    let cleaned = strip_yaml_inline_comment(trimmed);
    let t = cleaned.trim();
    if t.is_empty() || t.starts_with('#') || t.starts_with("- ") || t == "-" {
        return None;
    }
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = t.as_bytes();
    for i in 0..bytes.len() {
        let ch = bytes[i];
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == b'\'' {
                in_single = false;
            }
            continue;
        }
        if ch == b'"' {
            in_double = true;
        } else if ch == b'\'' {
            in_single = true;
        } else if ch == b':' && (i + 1 == bytes.len() || bytes[i + 1] == b' ' || bytes[i + 1] == b'\t') {
            let key = unquote_yaml_scalar(&t[..i]);
            let val = t[i + 1..].trim().to_string();
            if !key.is_empty() {
                return Some((key, val));
            }
            return None;
        }
    }
    None
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let t = raw.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        if let Ok(s) = serde_json::from_str::<String>(t) {
            return s;
        }
    }
    if t.len() >= 2 && t.starts_with('\'') && t.ends_with('\'') {
        return t[1..t.len() - 1].replace("''", "'");
    }
    t.to_string()
}

fn format_yaml_scalar(v: &str) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| format!("\"{v}\""))
}

fn validate_simple_yaml(raw: &[u8]) -> Result<(), String> {
    let (body, _) = split_utf8_bom(raw);
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(());
    }
    let mut flow_square: i32 = 0;
    let mut flow_brace: i32 = 0;
    for (idx, line) in split_yaml_lines(body).iter().enumerate() {
        let trimmed_start = line.trim_start_matches([' ', '\t']);
        if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
            continue;
        }
        let prefix = &line[..line.len() - trimmed_start.len()];
        if prefix.contains('\t') {
            return Err(format!("line {}: tab character in indentation", idx + 1));
        }
        let cleaned = strip_yaml_inline_comment(line);
        let mut in_s = false;
        let mut in_d = false;
        let mut esc = false;
        for ch in cleaned.bytes() {
            if in_d {
                if esc {
                    esc = false;
                } else if ch == b'\\' {
                    esc = true;
                } else if ch == b'"' {
                    in_d = false;
                }
                continue;
            }
            if in_s {
                if ch == b'\'' {
                    in_s = false;
                }
                continue;
            }
            match ch {
                b'"' => in_d = true,
                b'\'' => in_s = true,
                b'[' => flow_square += 1,
                b']' => flow_square -= 1,
                b'{' => flow_brace += 1,
                b'}' => flow_brace -= 1,
                _ => {}
            }
        }
        if in_s || in_d {
            return Err(format!("line {}: unterminated string literal", idx + 1));
        }
        if flow_square < 0 || flow_brace < 0 {
            return Err(format!("line {}: unbalanced closing bracket", idx + 1));
        }
    }
    if flow_square != 0 || flow_brace != 0 {
        return Err("unclosed flow bracket or brace".to_string());
    }
    Ok(())
}

#[derive(Default)]
struct HermesModelConfig {
    is_scalar: bool,
    scalar_value: String,
    default_model: String,
    provider: String,
    base_url: String,
    api_mode: String,
}

fn locate_yaml_top_section(lines: &[String], section_key: &str) -> Option<(usize, usize, usize, String)> {
    for (i, line) in lines.iter().enumerate() {
        if is_yaml_blank_or_comment(line) || leading_indent_len(line) != 0 {
            continue;
        }
        if let Some((k, val)) = split_yaml_key_value(line.trim()) {
            if k == section_key {
                let mut last_child = i;
                let mut child_indent = 0;
                for (j, next) in lines.iter().enumerate().skip(i + 1) {
                    if is_yaml_blank_or_comment(next) {
                        continue;
                    }
                    let ind = leading_indent_len(next);
                    if ind == 0 {
                        break;
                    }
                    last_child = j;
                    if child_indent == 0 {
                        child_indent = ind;
                    }
                }
                return Some((i, last_child, child_indent, val));
            }
        }
    }
    None
}

fn parse_hermes_model_yaml(raw: &[u8]) -> Result<HermesModelConfig, String> {
    validate_simple_yaml(raw)?;
    let (body, _) = split_utf8_bom(raw);
    let lines = split_yaml_lines(body);
    let mut cfg = HermesModelConfig::default();
    let Some((hdr, last_child, child_indent, scalar)) = locate_yaml_top_section(&lines, "model") else {
        return Ok(cfg);
    };
    if !scalar.is_empty() && scalar != "{}" && scalar != "null" && scalar != "~" {
        cfg.is_scalar = true;
        cfg.scalar_value = unquote_yaml_scalar(&scalar);
        cfg.default_model = cfg.scalar_value.clone();
        return Ok(cfg);
    }
    for line in &lines[hdr + 1..=last_child] {
        if is_yaml_blank_or_comment(line) || leading_indent_len(line) != child_indent {
            continue;
        }
        if let Some((k, v)) = split_yaml_key_value(line.trim()) {
            let val = unquote_yaml_scalar(&v);
            match k.as_str() {
                "default" => cfg.default_model = val,
                "provider" => cfg.provider = val,
                "base_url" => cfg.base_url = val,
                "api_mode" => cfg.api_mode = val,
                _ => {}
            }
        }
    }
    Ok(cfg)
}

fn patch_hermes_model_yaml(raw: &[u8], updates: &[(&str, &str)]) -> Result<Vec<u8>, String> {
    validate_simple_yaml(raw)?;
    let (body, has_bom) = split_utf8_bom(raw);
    let nl = detect_yaml_newline(body);
    let mut lines = split_yaml_lines(body);

    if let Some((hdr, last_child, child_indent, scalar)) = locate_yaml_top_section(&lines, "model") {
        if !scalar.is_empty() {
            // Convert scalar `model: foo` or `model: {}` into block mapping.
            let mut block = vec!["model:".to_string()];
            for (k, v) in updates {
                block.push(format!("  {k}: {}", format_yaml_scalar(v)));
            }
            lines.splice(hdr..=last_child, block);
        } else {
            let indent = " ".repeat(if child_indent > 0 { child_indent } else { 2 });
            let mut seen: HashSet<&str> = HashSet::new();
            for line in &mut lines[hdr + 1..=last_child] {
                if is_yaml_blank_or_comment(line) || leading_indent_len(line) != indent.len() {
                    continue;
                }
                if let Some((k, _)) = split_yaml_key_value(line.trim()) {
                    if let Some((_, new_v)) = updates.iter().find(|(uk, _)| *uk == k.as_str()) {
                        *line = format!("{indent}{k}: {}", format_yaml_scalar(new_v));
                        for (uk, _) in updates {
                            if *uk == k.as_str() {
                                seen.insert(*uk);
                            }
                        }
                    }
                }
            }
            let mut insert_lines: Vec<String> = Vec::new();
            for (k, v) in updates {
                if !seen.contains(k) {
                    insert_lines.push(format!("{indent}{k}: {}", format_yaml_scalar(v)));
                }
            }
            if !insert_lines.is_empty() {
                lines.splice(last_child + 1..last_child + 1, insert_lines);
            }
        }
    } else {
        if !lines.is_empty() && !lines.last().unwrap().trim().is_empty() {
            lines.push(String::new());
        }
        lines.push("model:".to_string());
        for (k, v) in updates {
            lines.push(format!("  {k}: {}", format_yaml_scalar(v)));
        }
    }

    let mut out = lines.join(nl);
    out.push_str(nl);
    let out_bytes = out.into_bytes();
    validate_simple_yaml(&out_bytes)?;
    Ok(prepend_bom_if_needed(&out_bytes, has_bom))
}

fn patch_hermes_mcp_yaml(raw: &[u8], url: &str, api_key: &str) -> Result<Vec<u8>, String> {
    validate_simple_yaml(raw)?;
    let (body, has_bom) = split_utf8_bom(raw);
    let nl = detect_yaml_newline(body);
    let mut lines = split_yaml_lines(body);

    let build_entry = |ci: &str| -> Vec<String> {
        let mut e = vec![
            format!("{ci}{LAPWING_MCP_SERVER_NAME}:"),
            format!("{ci}  url: {}", format_yaml_scalar(url)),
        ];
        if !api_key.trim().is_empty() {
            e.push(format!("{ci}  headers:"));
            e.push(format!(
                "{ci}    Authorization: {}",
                format_yaml_scalar(&format!("Bearer {}", api_key.trim()))
            ));
        }
        e
    };

    if let Some((hdr, last_child, child_indent, scalar)) =
        locate_yaml_top_section(&lines, "mcp_servers")
    {
        if !scalar.is_empty() {
            let mut block = vec!["mcp_servers:".to_string()];
            block.extend(build_entry("  "));
            lines.splice(hdr..=last_child, block);
        } else {
            let ci = " ".repeat(if child_indent > 0 { child_indent } else { 2 });
            let ci_len = ci.len();
            // Remove existing entry for LAPWING_MCP_SERVER_NAME if present.
            if let Some(removed) = remove_yaml_child_entry(&mut lines, hdr, last_child, ci_len, LAPWING_MCP_SERVER_NAME) {
                let new_entry = build_entry(&ci);
                lines.splice(removed..removed, new_entry);
            } else {
                let entry = build_entry(&ci);
                lines.splice(last_child + 1..last_child + 1, entry);
            }
        }
    } else {
        if !lines.is_empty() && !lines.last().unwrap().trim().is_empty() {
            lines.push(String::new());
        }
        lines.push("mcp_servers:".to_string());
        lines.extend(build_entry("  "));
    }

    let mut out = lines.join(nl);
    out.push_str(nl);
    let bytes = out.into_bytes();
    validate_simple_yaml(&bytes)?;
    Ok(prepend_bom_if_needed(&bytes, has_bom))
}

fn remove_yaml_child_entry(
    lines: &mut Vec<String>,
    hdr: usize,
    last_child: usize,
    ci_len: usize,
    name: &str,
) -> Option<usize> {
    let mut start = None;
    let mut end = last_child + 1;
    for j in hdr + 1..=last_child {
        if is_yaml_blank_or_comment(&lines[j]) {
            continue;
        }
        let ind = leading_indent_len(&lines[j]);
        if ind == ci_len {
            if let Some((k, _)) = split_yaml_key_value(lines[j].trim()) {
                if start.is_some() {
                    end = j;
                    break;
                }
                if k == name {
                    start = Some(j);
                }
            }
        }
    }
    if let Some(s) = start {
        while end > s + 1 && is_yaml_blank_or_comment(&lines[end - 1]) {
            end -= 1;
        }
        lines.drain(s..end);
        Some(s)
    } else {
        None
    }
}

fn remove_hermes_mcp_yaml(raw: &[u8], name: &str) -> Result<Vec<u8>, String> {
    validate_simple_yaml(raw)?;
    let (body, has_bom) = split_utf8_bom(raw);
    let nl = detect_yaml_newline(body);
    let mut lines = split_yaml_lines(body);
    let Some((hdr, last_child, child_indent, scalar)) =
        locate_yaml_top_section(&lines, "mcp_servers")
    else {
        return Ok(raw.to_vec());
    };
    if !scalar.is_empty() || child_indent == 0 {
        return Ok(raw.to_vec());
    }
    if remove_yaml_child_entry(&mut lines, hdr, last_child, child_indent, name).is_none() {
        return Ok(raw.to_vec());
    }
    // Check if mcp_servers section is now empty; if so remove header.
    let has_any = lines
        .iter()
        .skip(hdr + 1)
        .take_while(|l| is_yaml_blank_or_comment(l) || leading_indent_len(l) > 0)
        .any(|l| !is_yaml_blank_or_comment(l));
    if !has_any {
        lines.remove(hdr);
    }
    let mut out = lines.join(nl);
    if !out.is_empty() {
        out.push_str(nl);
    }
    let bytes = out.into_bytes();
    validate_simple_yaml(&bytes)?;
    Ok(prepend_bom_if_needed(&bytes, has_bom))
}

fn inspect_hermes_mcp(raw: &[u8]) -> (bool, String) {
    let (body, _) = split_utf8_bom(raw);
    if validate_simple_yaml(body).is_err() {
        return (false, String::new());
    }
    let lines = split_yaml_lines(body);
    let Some((hdr, last_child, child_indent, scalar)) =
        locate_yaml_top_section(&lines, "mcp_servers")
    else {
        return (false, String::new());
    };
    if !scalar.is_empty() || child_indent == 0 {
        return (false, String::new());
    }
    let mut in_target = false;
    let mut url = String::new();
    for line in &lines[hdr + 1..=last_child] {
        if is_yaml_blank_or_comment(line) {
            continue;
        }
        let ind = leading_indent_len(line);
        if ind == child_indent {
            if let Some((k, _)) = split_yaml_key_value(line.trim()) {
                if in_target {
                    break;
                }
                in_target = k == LAPWING_MCP_SERVER_NAME;
            }
        } else if in_target && ind > child_indent {
            if let Some((k, v)) = split_yaml_key_value(line.trim()) {
                if k == "url" {
                    url = unquote_yaml_scalar(&v);
                }
            }
        }
    }
    (in_target, url)
}

// ---------------------------------------------------------------------------
// .env Helpers
// ---------------------------------------------------------------------------

fn format_dot_env_value(v: &str) -> String {
    if v.is_empty() {
        return String::new();
    }
    if v.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '@'))
    {
        v.to_string()
    } else {
        let escaped = v.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    }
}

fn patch_dot_env(original: &[u8], updates: &[(&str, &str)], remove_keys: &[&str]) -> Vec<u8> {
    let text = String::from_utf8_lossy(original).replace("\r\n", "\n");
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for line in text.split('\n') {
        let trimmed = line.trim();
        let body = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        if !body.is_empty() && !body.starts_with('#') {
            if let Some((k, _)) = body.split_once('=') {
                let key = k.trim();
                if remove_keys.contains(&key) {
                    continue;
                }
                if let Some((uk, val)) = updates.iter().find(|(uk, _)| *uk == key) {
                    out.push(format!("{uk}={}", format_dot_env_value(val)));
                    seen.insert(*uk);
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }
    while out.last().map(|s| s.is_empty()).unwrap_or(false) {
        out.pop();
    }
    for (k, v) in updates {
        if !seen.contains(k) {
            out.push(format!("{k}={}", format_dot_env_value(v)));
        }
    }
    let mut joined = out.join("\n");
    if !joined.is_empty() {
        joined.push('\n');
    }
    joined.into_bytes()
}

// ---------------------------------------------------------------------------
// Backup / Snapshot Logic (live-first-write)
// ---------------------------------------------------------------------------

fn load_existing_snapshot_locked(agent_id: &str) -> Option<AgentSnapshot> {
    let path = central_backup_path_for(agent_id);
    let data = std::fs::read(&path).ok()?;
    serde_json::from_slice::<AgentSnapshot>(&data).ok()
}

fn save_snapshot_locked(snap: &AgentSnapshot) -> Result<(), String> {
    let path = central_backup_path_for(&snap.agent_id);
    let data = serde_json::to_vec_pretty(snap).map_err(|e| e.to_string())?;
    write_file_atomic(&path, &data, 0o600)
}

fn has_gateway_backup(agent_id: &str) -> bool {
    central_backup_path_for(agent_id).exists()
}

fn capture_file_snapshot(p: &Path) -> FileSnapshot {
    let target = resolve_writable_target_path(p);
    let mut fs = FileSnapshot {
        path: p.to_string_lossy().into_owned(),
        existed: false,
        mode: 0,
        content: Vec::new(),
    };
    if let Ok(meta) = std::fs::metadata(&target) {
        if meta.is_file() {
            fs.existed = true;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs.mode = meta.permissions().mode() & 0o777;
            }
            if let Ok(bytes) = std::fs::read(&target) {
                fs.content = bytes;
            }
        }
    }
    fs
}

fn restore_file_snapshot(fs: &FileSnapshot) -> Result<(), String> {
    let p = Path::new(&fs.path);
    if !fs.existed {
        if p.exists() {
            let _ = std::fs::remove_file(p);
        }
        return Ok(());
    }
    let mode = if fs.mode > 0 { fs.mode } else { 0o600 };
    write_file_atomic(p, &fs.content, mode)
}

fn build_initial_field_stash(agent_id: &str, target: &FileSnapshot) -> BTreeMap<String, StashedField> {
    let mut stash = BTreeMap::new();
    if !target.existed || target.content.is_empty() {
        return stash;
    }
    match agent_id {
        "claude" => {
            if let Ok(m) = parse_jsonc_map(&target.content) {
                match m.get("model") {
                    Some(v) => stash.insert("model".into(), StashedField { existed: true, raw_json: Some(v.clone()), str_val: String::new() }),
                    None => stash.insert("model".into(), StashedField { existed: false, raw_json: None, str_val: String::new() }),
                };
                let env_map = m.get("env").and_then(|v| v.as_object());
                for &k in CLAUDE_MANAGED_ENV_KEYS {
                    let key = format!("env.{k}");
                    match env_map.and_then(|em| em.get(k)) {
                        Some(v) => stash.insert(key, StashedField { existed: true, raw_json: Some(v.clone()), str_val: String::new() }),
                        None => stash.insert(key, StashedField { existed: false, raw_json: None, str_val: String::new() }),
                    };
                }
            }
        }
        "agy" => {
            if let Ok(m) = parse_jsonc_map(&target.content) {
                for top in ["modelProvider", "model", "baseUrl"] {
                    match m.get(top) {
                        Some(v) => stash.insert(top.into(), StashedField { existed: true, raw_json: Some(v.clone()), str_val: String::new() }),
                        None => stash.insert(top.into(), StashedField { existed: false, raw_json: None, str_val: String::new() }),
                    };
                }
                let env_map = m.get("env").and_then(|v| v.as_object());
                for &k in AGY_MANAGED_ENV_KEYS {
                    let key = format!("env.{k}");
                    match env_map.and_then(|em| em.get(k)) {
                        Some(v) => stash.insert(key, StashedField { existed: true, raw_json: Some(v.clone()), str_val: String::new() }),
                        None => stash.insert(key, StashedField { existed: false, raw_json: None, str_val: String::new() }),
                    };
                }
            }
        }
        "opencode" => {
            if let Ok(m) = parse_jsonc_map(&target.content) {
                stash.insert(
                    "has_provider_object".into(),
                    StashedField { existed: m.get("provider").and_then(|v| v.as_object()).is_some(), ..Default::default() },
                );
                stash.insert(
                    "has_providers_object".into(),
                    StashedField { existed: m.get("providers").and_then(|v| v.as_object()).is_some(), ..Default::default() },
                );
                for container in ["provider", "providers"] {
                    let obj = m.get(container).and_then(|v| v.as_object());
                    for pk in [OPENCODE_PROVIDER_KEY, OPENCODE_DIRECT_PROVIDER_KEY] {
                        let sk = format!("{container}.{pk}");
                        match obj.and_then(|o| o.get(pk)) {
                            Some(v) => stash.insert(sk, StashedField { existed: true, raw_json: Some(v.clone()), str_val: String::new() }),
                            None => stash.insert(sk, StashedField { existed: false, raw_json: None, str_val: String::new() }),
                        };
                    }
                }
                match m.get("model") {
                    Some(v) => stash.insert("model".into(), StashedField { existed: true, raw_json: Some(v.clone()), str_val: String::new() }),
                    None => stash.insert("model".into(), StashedField { existed: false, raw_json: None, str_val: String::new() }),
                };
            }
        }
        "openclaw" => {
            if let Ok(m) = parse_jsonc_map(&target.content) {
                let provs = m
                    .get("models")
                    .and_then(|v| v.get("providers"))
                    .and_then(|v| v.as_object());
                for pk in [OPENCLAW_PROVIDER_KEY, OPENCLAW_DIRECT_PROVIDER_KEY] {
                    let sk = format!("models.providers.{pk}");
                    match provs.and_then(|o| o.get(pk)) {
                        Some(v) => stash.insert(sk, StashedField { existed: true, raw_json: Some(v.clone()), str_val: String::new() }),
                        None => stash.insert(sk, StashedField { existed: false, raw_json: None, str_val: String::new() }),
                    };
                }
            }
        }
        "pi" => {
            if let Ok(m) = parse_jsonc_map(&target.content) {
                let provs = m.get("providers").and_then(|v| v.as_object());
                for pk in [PI_PROVIDER_KEY, PI_DIRECT_PROVIDER_KEY] {
                    let sk = format!("providers.{pk}");
                    match provs.and_then(|o| o.get(pk)) {
                        Some(v) => stash.insert(sk, StashedField { existed: true, raw_json: Some(v.clone()), str_val: String::new() }),
                        None => stash.insert(sk, StashedField { existed: false, raw_json: None, str_val: String::new() }),
                    };
                }
            }
        }
        _ => {}
    }
    stash
}

fn ensure_snapshot(
    agent_id: &str,
    target_path: &Path,
    extra_paths: &[PathBuf],
) -> Result<(), String> {
    if let Some(mut snap) = load_existing_snapshot_locked(agent_id) {
        let mut changed = false;
        for ep in extra_paths {
            let ep_s = ep.to_string_lossy();
            if !snap.extras.iter().any(|x| x.path == ep_s) {
                snap.extras.push(capture_file_snapshot(ep));
                changed = true;
            }
        }
        if changed {
            save_snapshot_locked(&snap)?;
        }
        return Ok(());
    }
    let target = capture_file_snapshot(target_path);
    let field_stash = build_initial_field_stash(agent_id, &target);
    let extras = extra_paths.iter().map(|p| capture_file_snapshot(p)).collect();
    let snap = AgentSnapshot {
        agent_id: normalize_agent_id(agent_id),
        created_at: now_unix(),
        target,
        field_stash,
        extras,
        ..Default::default()
    };
    save_snapshot_locked(&snap)
}

fn update_snapshot_applied_state(
    agent_id: &str,
    contract_key: &str,
    applied_fields: BTreeMap<String, String>,
    onboarded_by_gw: Option<bool>,
    pre_target_hash: &str,
    target_bytes: &[u8],
    extra_hashes: BTreeMap<String, String>,
) {
    let Some(mut snap) = load_existing_snapshot_locked(agent_id) else {
        return;
    };
    if !snap.last_applied_hash.is_empty()
        && !pre_target_hash.is_empty()
        && snap.last_applied_hash != pre_target_hash
    {
        snap.target_user_modified = true;
    }
    snap.last_contract_key = contract_key.to_string();
    snap.last_applied_fields = applied_fields;
    snap.last_applied_hash = sha256_hex(target_bytes);
    if let Some(flag) = onboarded_by_gw {
        snap.onboarded_by_gateway = snap.onboarded_by_gateway || flag;
    }
    for (k, v) in extra_hashes {
        snap.extra_applied_hashes.insert(k, v);
    }
    let _ = save_snapshot_locked(&snap);
}

fn archive_mcp_config_first_write(agent_id: &str, raw: &[u8], has_bom: bool) -> Result<(), String> {
    let bak = mcp_backup_path_for(agent_id);
    if !bak.exists() {
        let orig = prepend_bom_if_needed(raw, has_bom);
        write_file_atomic(&bak, &orig, 0o600)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Schema / Inspection Helpers
// ---------------------------------------------------------------------------

fn json_env_string(env_map: &Map<String, Value>, key: &str) -> String {
    match env_map.get(key) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn is_truthy_env_flag(env_map: Option<&Map<String, Value>>, key: &str) -> bool {
    let Some(em) = env_map else { return false };
    matches!(
        json_env_string(em, key).to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn mask_key_short(k: &str) -> String {
    let t = k.trim();
    if t.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = t.chars().collect();
    if chars.len() <= 8 {
        return "••••••••".to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}••••{tail}")
}

fn extract_claude_active_model(m: &Map<String, Value>) -> String {
    if let Some(env) = m.get("env").and_then(|v| v.as_object()) {
        let am = json_env_string(env, "ANTHROPIC_MODEL");
        if !am.is_empty() {
            return am;
        }
    }
    m.get("model")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn has_claude_cloud_override(env: &Map<String, Value>) -> bool {
    is_truthy_env_flag(Some(env), "CLAUDE_CODE_USE_BEDROCK")
        || is_truthy_env_flag(Some(env), "CLAUDE_CODE_USE_VERTEX")
        || is_truthy_env_flag(Some(env), "CLAUDE_CODE_USE_FOUNDRY")
}

fn extract_opencode_model_string(m: &Map<String, Value>) -> String {
    match m.get("model") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Object(o)) => {
            let pid = o
                .get("providerID")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let mid = o.get("model").and_then(|v| v.as_str()).unwrap_or("").trim();
            if !pid.is_empty() && !mid.is_empty() {
                format!("{pid}/{mid}")
            } else {
                mid.to_string()
            }
        }
        _ => String::new(),
    }
}

fn extract_opencode_provider_entry<'a>(
    m: &'a Map<String, Value>,
    prov_key: &str,
) -> Option<(&'a Map<String, Value>, &'static str)> {
    for container in ["providers", "provider"] {
        if let Some(entry) = m
            .get(container)
            .and_then(|v| v.as_object())
            .and_then(|pm| pm.get(prov_key))
            .and_then(|v| v.as_object())
        {
            return Some((entry, container));
        }
    }
    None
}

fn extract_opencode_endpoint_and_key(entry: &Map<String, Value>) -> (String, String) {
    let mut base_url = String::new();
    let mut api_key = String::new();
    for sub in ["settings", "options"] {
        if let Some(o) = entry.get(sub).and_then(|v| v.as_object()) {
            if base_url.is_empty() {
                if let Some(bu) = o.get("baseURL").and_then(|v| v.as_str()) {
                    if !bu.trim().is_empty() {
                        base_url = bu.trim().to_string();
                    }
                }
            }
            if api_key.is_empty() {
                if let Some(ak) = o.get("apiKey").and_then(|v| v.as_str()) {
                    if !ak.trim().is_empty() {
                        api_key = ak.trim().to_string();
                    }
                }
            }
        }
    }
    if base_url.is_empty() {
        if let Some(api) = entry.get("api").and_then(|v| v.as_str()) {
            base_url = api.trim().to_string();
        }
    }
    (base_url, api_key)
}

fn is_legacy_opencode_config_managed(path: &Path) -> bool {
    let Ok(raw) = std::fs::read(path) else {
        return false;
    };
    let Ok(m) = parse_jsonc_map(&raw) else {
        return false;
    };
    if m.is_empty() {
        return false;
    }
    let mod_str = extract_opencode_model_string(&m);
    if mod_str.starts_with(&format!("{OPENCODE_PROVIDER_KEY}/"))
        || mod_str.starts_with(&format!("{LEGACY_OPENCODE_PROVIDER_KEY}/"))
        || mod_str.starts_with(&format!("{OPENCODE_DIRECT_PROVIDER_KEY}/"))
    {
        return true;
    }
    for pk in [
        OPENCODE_PROVIDER_KEY,
        LEGACY_OPENCODE_PROVIDER_KEY,
        OPENCODE_DIRECT_PROVIDER_KEY,
    ] {
        if extract_opencode_provider_entry(&m, pk).is_some() {
            return true;
        }
    }
    if let Some(bu) = m.get("baseURL").and_then(|v| v.as_str()) {
        if is_loopback_base_url(bu) {
            return true;
        }
    }
    false
}

fn normalize_prefixed_model(raw: &str, prefixes: &[&str]) -> String {
    let mut s = raw.trim().to_string();
    for p in prefixes {
        if let Some(rest) = s.strip_prefix(&format!("{p}/")) {
            s = rest.trim().to_string();
            break;
        }
    }
    s
}

fn normalize_opencode_model_name(raw: &str) -> String {
    normalize_prefixed_model(
        raw,
        &[
            OPENCODE_PROVIDER_KEY,
            LEGACY_OPENCODE_PROVIDER_KEY,
            OPENCODE_DIRECT_PROVIDER_KEY,
        ],
    )
}

fn normalize_openclaw_model_name(raw: &str) -> String {
    normalize_prefixed_model(
        raw,
        &[
            OPENCLAW_PROVIDER_KEY,
            LEGACY_OPENCLAW_PROVIDER_KEY,
            OPENCLAW_DIRECT_PROVIDER_KEY,
        ],
    )
}

fn normalize_pi_model_name(raw: &str) -> String {
    normalize_prefixed_model(
        raw,
        &[PI_PROVIDER_KEY, LEGACY_PI_PROVIDER_KEY, PI_DIRECT_PROVIDER_KEY],
    )
}

fn extract_openclaw_primary_model(m: &Map<String, Value>) -> String {
    m.get("agents")
        .and_then(|v| v.get("defaults"))
        .and_then(|v| v.get("model"))
        .and_then(|v| v.get("primary"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn extract_openclaw_provider_map<'a>(
    m: &'a Map<String, Value>,
    key: &str,
) -> Option<&'a Map<String, Value>> {
    m.get("models")
        .and_then(|v| v.get("providers"))
        .and_then(|v| v.get(key))
        .and_then(|v| v.as_object())
}

fn extract_pi_provider_map<'a>(
    m: &'a Map<String, Value>,
    key: &str,
) -> Option<&'a Map<String, Value>> {
    m.get("providers")
        .and_then(|v| v.get(key))
        .and_then(|v| v.as_object())
}

fn read_pi_settings_provider_and_model(settings_path: &Path) -> (String, String) {
    let Ok(raw) = std::fs::read(settings_path) else {
        return (String::new(), String::new());
    };
    let Ok(m) = parse_jsonc_map(&raw) else {
        return (String::new(), String::new());
    };
    let p = m
        .get("defaultProvider")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let dm = m
        .get("defaultModel")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    (p, dm)
}

fn should_use_opencode_v2(existing: Option<&Map<String, Value>>) -> bool {
    if let Some(m) = existing {
        if m.get("providers").and_then(|v| v.as_object()).is_some() {
            return true;
        }
    }
    false
}

fn model_input_modalities(model_id: &str) -> Vec<&'static str> {
    let lower = model_id.to_ascii_lowercase();
    if lower.contains("codex-mini") || lower.contains("embedding") {
        vec!["text"]
    } else {
        vec!["text", "image"]
    }
}

fn infer_model_supports_reasoning(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    !lower.contains("llama-3") && !lower.contains("qwen2.5")
}

fn infer_model_reasoning_efforts(model_id: &str) -> Vec<&'static str> {
    let lower = model_id.trim().to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if base.is_empty() || base == "auto" || base.contains("helium") {
        vec!["minimal", "low", "medium", "high", "xhigh"]
    } else if base.contains("gemini-4-hydrogen")
        || base.contains("gemini-4-neon")
        || base.starts_with("gpt-5")
        || base.starts_with("o3")
        || base.starts_with("o4")
        || base.contains("codex")
    {
        vec!["low", "medium", "high", "xhigh"]
    } else {
        vec!["low", "medium", "high"]
    }
}

fn build_pi_model_entry(m_name: &str) -> Value {
    let supports_reasoning = infer_model_supports_reasoning(m_name);
    let mut entry = json!({
        "id": m_name,
        "name": m_name,
        "input": model_input_modalities(m_name),
        "reasoning": supports_reasoning,
    });
    if supports_reasoning && infer_model_reasoning_efforts(m_name).contains(&"xhigh") {
        entry["thinkingLevelMap"] = json!({ "xhigh": "xhigh" });
    }
    entry
}

fn build_ordered_model_list(default_model: &str, extra: &[String]) -> Vec<String> {
    let raw: Vec<String> = if extra.is_empty() {
        vec![
            "auto".into(),
            default_model.into(),
            "gemini-4-carbon".into(),
            "gemini-4-argon".into(),
            "gemini-3.8-flash".into(),
            "gemini-2.5-pro".into(),
            "gemini-2.5-flash".into(),
        ]
    } else {
        let mut v = vec!["auto".into(), default_model.into()];
        v.extend(extra.iter().cloned());
        v
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for m in raw {
        let t = m.trim().to_string();
        if !t.is_empty() && seen.insert(t.clone()) {
            out.push(t);
        }
    }
    out
}

fn build_opencode_gateway_provider_object(
    use_v2: bool,
    clean_gw_url: &str,
    bearer_token: &str,
    model_list: &[String],
) -> Value {
    let mut models_obj = Map::new();
    for m in model_list {
        let name = normalize_opencode_model_name(m);
        if name.is_empty() {
            continue;
        }
        let val = if use_v2 {
            let mut caps = json!({
                "input": model_input_modalities(&name),
                "output": ["text"],
            });
            if infer_model_supports_reasoning(&name) {
                caps["reasoning"] = json!({
                    "supported": true,
                    "effort": infer_model_reasoning_efforts(&name),
                });
            }
            json!({ "name": name, "capabilities": caps })
        } else {
            json!({
                "name": name,
                "reasoning": infer_model_supports_reasoning(&name),
                "tool_call": true,
                "modalities": {
                    "input": model_input_modalities(&name),
                    "output": ["text"],
                }
            })
        };
        models_obj.insert(name, val);
    }
    if use_v2 {
        json!({
            "package": OPENCODE_V2_PACKAGE,
            "name": "Lapwing",
            "settings": {
                "baseURL": format!("{clean_gw_url}/v1"),
                "apiKey": bearer_token,
            },
            "compatibility": { "reasoningField": "reasoning_content" },
            "discovery": { "format": "openai", "path": "/v1/models" },
            "models": models_obj,
        })
    } else {
        json!({
            "npm": OPENCODE_V1_PACKAGE,
            "name": "Lapwing",
            "options": {
                "baseURL": format!("{clean_gw_url}/v1"),
                "apiKey": bearer_token,
            },
            "models": models_obj,
        })
    }
}

fn build_opencode_direct_provider_object(
    use_v2: bool,
    provider_name: &str,
    effective_base_url: &str,
    api_key: &str,
    models: &[String],
) -> Value {
    let mut models_obj = Map::new();
    for m in models {
        let name = normalize_opencode_model_name(m);
        if name.is_empty() || models_obj.contains_key(&name) {
            continue;
        }
        let val = if use_v2 {
            let mut caps = json!({
                "input": model_input_modalities(&name),
                "output": ["text"],
            });
            if infer_model_supports_reasoning(&name) {
                caps["reasoning"] = json!({
                    "supported": true,
                    "effort": infer_model_reasoning_efforts(&name),
                });
            }
            json!({ "name": name, "capabilities": caps })
        } else {
            json!({
                "name": name,
                "reasoning": infer_model_supports_reasoning(&name),
                "tool_call": true,
                "modalities": {
                    "input": model_input_modalities(&name),
                    "output": ["text"],
                }
            })
        };
        models_obj.insert(name, val);
    }
    if use_v2 {
        json!({
            "package": OPENCODE_V2_PACKAGE,
            "name": provider_name,
            "settings": {
                "baseURL": effective_base_url,
                "apiKey": api_key.trim(),
            },
            "models": models_obj,
        })
    } else {
        json!({
            "npm": OPENCODE_V1_PACKAGE,
            "name": provider_name,
            "options": {
                "baseURL": effective_base_url,
                "apiKey": api_key.trim(),
            },
            "models": models_obj,
        })
    }
}

fn sync_codex_models_catalog_locked(model_names: &[String]) -> Result<(), String> {
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    for m in model_names {
        let name = m.trim();
        if name.is_empty() || !seen.insert(name.to_string()) {
            continue;
        }
        items.push(json!({
            "slug": name,
            "display_name": name,
            "description": format!("OpenLapwing gateway model {name}"),
            "visibility": "list",
            "supported_reasoning_levels": [],
            "supports_reasoning_summaries": true,
            "input_modalities": model_input_modalities(name),
        }));
    }
    let payload = json!({ "models": items });
    let bytes = serde_json::to_vec_pretty(&payload).map_err(|e| e.to_string())?;
    write_file_atomic(&codex_gateway_catalog_path(), &bytes, 0o600)
}

fn sync_agy_env_script_from_settings(settings_bytes: &[u8]) {
    let script_path = active_agy_env_script_path();
    let Ok(m) = parse_jsonc_map(settings_bytes) else {
        let _ = std::fs::remove_file(&script_path);
        return;
    };
    let Some(env_map) = m.get("env").and_then(|v| v.as_object()) else {
        let _ = std::fs::remove_file(&script_path);
        return;
    };
    let mut active: BTreeMap<&str, String> = BTreeMap::new();
    for &k in AGY_MANAGED_ENV_KEYS {
        let val = json_env_string(env_map, k);
        if !val.is_empty() {
            active.insert(k, val);
        }
    }
    if active.is_empty() {
        let _ = std::fs::remove_file(&script_path);
        return;
    }
    let mut keys = AGY_MANAGED_ENV_KEYS.to_vec();
    keys.sort_unstable();
    let mut body = String::from(
        "# Managed by OpenLapwing for Antigravity CLI (agy). Source with: . <path>\n",
    );
    for k in keys {
        if let Some(v) = active.get(k) {
            body.push_str(&format!("export {k}={}\n", posix_single_quote(v)));
        } else {
            body.push_str(&format!("unset {k}\n"));
        }
    }
    let _ = write_file_atomic(&script_path, body.as_bytes(), 0o600);
}

fn ensure_claude_onboarding_flag(onboarding_path: &Path) -> Result<bool, String> {
    let home = get_home_dir();
    let raw = std::fs::read(onboarding_path).ok();
    let existing = match raw.as_deref() {
        Some(b) if !b.iter().all(|c| c.is_ascii_whitespace()) => parse_jsonc_map(b)?,
        _ => Map::new(),
    };
    if existing
        .get("hasCompletedOnboarding")
        .and_then(|v| v.as_bool())
        == Some(true)
    {
        return Ok(false);
    }
    let has_sign_in = existing.get("oauthAccount").map(|v| !v.is_null()).unwrap_or(false)
        || get_claude_config_path()
            .parent()
            .map(|d| d.join(".credentials.json").exists())
            .unwrap_or(false)
        || home.join(".claude").join(".credentials.json").exists();
    if has_sign_in {
        return Ok(false);
    }
    let base = raw.as_deref().unwrap_or(b"{}\n");
    let patched = set_jsonc_path(base, &Value::Bool(true), &["hasCompletedOnboarding"])?;
    write_file_atomic(onboarding_path, &patched, 0o600)?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// CLI Discovery & Running Process Detection
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn windows_registry_path_dirs() -> Vec<PathBuf> {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
        KEY_READ, REG_EXPAND_SZ, REG_SZ,
    };

    if let Ok(v) = std::env::var("GATEWAY_DISABLE_SHELL_PATH_PROBE") {
        let t = v.trim();
        if t == "1" || t.eq_ignore_ascii_case("true") {
            return Vec::new();
        }
    }

    static CACHE: OnceLock<Mutex<Option<(Instant, Vec<PathBuf>)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((exp, ref dirs)) = *guard {
            if Instant::now() < exp {
                return dirs.clone();
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn read_reg_string(root: HKEY, subkey: &str, name: &str) -> Option<String> {
        let sub_w = to_wide(subkey);
        let name_w = to_wide(name);
        let mut hkey: HKEY = std::ptr::null_mut();
        let rc = unsafe { RegOpenKeyExW(root, sub_w.as_ptr(), 0, KEY_READ, &mut hkey) };
        if rc != 0 {
            return None;
        }
        let mut kind: u32 = 0;
        let mut size: u32 = 0;
        let rc1 = unsafe {
            RegQueryValueExW(
                hkey,
                name_w.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if rc1 != 0 || (kind != REG_SZ && kind != REG_EXPAND_SZ) || size == 0 {
            unsafe { RegCloseKey(hkey) };
            return None;
        }
        let mut buf = vec![0u16; (size as usize + 1) / 2];
        let mut size2 = (buf.len() * 2) as u32;
        let rc2 = unsafe {
            RegQueryValueExW(
                hkey,
                name_w.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                buf.as_mut_ptr() as *mut u8,
                &mut size2,
            )
        };
        unsafe { RegCloseKey(hkey) };
        if rc2 != 0 {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..len]))
    }

    fn expand_win_env(raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        let mut chars = raw.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '%' {
                let mut var = String::new();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '%' {
                        closed = true;
                        break;
                    }
                    var.push(c);
                }
                if closed && !var.is_empty() {
                    if let Some((_, val)) = std::env::vars().find(|(k, _)| k.eq_ignore_ascii_case(&var)) {
                        out.push_str(&val);
                        continue;
                    }
                }
                out.push('%');
                out.push_str(&var);
                if closed {
                    out.push('%');
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    let mut dirs = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (root, subkey) in [
        (HKEY_CURRENT_USER, "Environment"),
        (
            HKEY_LOCAL_MACHINE,
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ),
    ] {
        if let Some(raw) = read_reg_string(root, subkey, "Path") {
            let expanded = expand_win_env(&raw);
            for p in std::env::split_paths(&expanded) {
                let s = p.to_string_lossy().trim().to_string();
                if s.is_empty() || s == "." {
                    continue;
                }
                if seen.insert(s.to_ascii_lowercase()) {
                    dirs.push(PathBuf::from(s));
                }
            }
        }
    }

    if let Ok(mut guard) = cache.lock() {
        *guard = Some((Instant::now() + Duration::from_secs(30), dirs.clone()));
    }
    dirs
}

pub fn find_cli(name: &str) -> Option<String> {
    let home = get_home_dir();
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(path_env) = std::env::var("PATH") {
        for p in std::env::split_paths(&path_env) {
            if !p.as_os_str().is_empty() {
                dirs.push(p);
            }
        }
    }
    #[cfg(windows)]
    {
        dirs.extend(windows_registry_path_dirs());
        if let Some(appdata) = env_nonempty("APPDATA") {
            dirs.push(PathBuf::from(appdata).join("npm"));
        }
        if let Some(local) = env_nonempty("LOCALAPPDATA") {
            dirs.push(PathBuf::from(&local).join("Programs"));
            dirs.push(PathBuf::from(local).join("Microsoft").join("WinGet").join("Links"));
        }
        if !home.as_os_str().is_empty() {
            dirs.push(home.join("scoop").join("shims"));
        }
    }
    for rel in [
        ".local/bin",
        ".npm-global/bin",
        ".cargo/bin",
        ".bun/bin",
        ".gemini/antigravity-cli/bin",
    ] {
        if !home.as_os_str().is_empty() {
            dirs.push(home.join(rel));
        }
    }
    #[cfg(unix)]
    for sys in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
        dirs.push(PathBuf::from(sys));
    }

    #[cfg(windows)]
    let exts: Vec<String> = {
        let mut list = vec![String::new()];
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        for ext in pathext.split(';') {
            let e = ext.trim();
            if !e.is_empty() && !list.iter().any(|x| x.eq_ignore_ascii_case(e)) {
                list.push(e.to_ascii_lowercase());
            }
        }
        list
    };
    #[cfg(not(windows))]
    let exts: [&str; 1] = [""];

    for dir in dirs {
        for ext in &exts {
            let cand = if ext.is_empty() {
                dir.join(name)
            } else {
                dir.join(format!("{name}{ext}"))
            };
            if is_executable_file(&cand) {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn get_install_guide_for_os(agent_id: &str, goos: &str) -> (&'static str, &'static str, &'static str) {
    match normalize_agent_id(agent_id).as_str() {
        "codex" => (
            "npm i -g @openai/codex",
            if goos == "darwin" { "brew install --cask codex" } else { "" },
            "https://github.com/openai/codex",
        ),
        "claude" => (
            if goos == "windows" {
                "irm https://claude.ai/install.ps1 | iex"
            } else {
                "curl -fsSL https://claude.ai/install.sh | bash"
            },
            "",
            "https://docs.anthropic.com/en/docs/claude-code/overview",
        ),
        "opencode" => (
            if goos == "windows" {
                "npm i -g opencode-ai"
            } else {
                "curl -fsSL https://opencode.ai/install | bash"
            },
            if goos == "windows" { "" } else { "npm i -g opencode-ai" },
            "https://opencode.ai/docs",
        ),
        "agy" => (
            if goos == "windows" {
                "irm https://antigravity.google/install.ps1 | iex"
            } else {
                "curl -fsSL https://antigravity.google/install.sh | bash"
            },
            "",
            "https://antigravity.google/docs/cli/reference",
        ),
        "openclaw" => (
            "npm i -g openclaw",
            if goos == "windows" {
                "irm https://openclaw.ai/install.ps1 | iex"
            } else {
                "curl -fsSL https://openclaw.ai/install.sh | bash"
            },
            "https://docs.openclaw.ai",
        ),
        "hermes" => (
            if goos == "windows" {
                "uv tool install hermes-agent"
            } else {
                "curl -fsSL https://raw.githubusercontent.com/NousResearch/hermes-agent/main/scripts/install.sh | bash"
            },
            "",
            "https://github.com/NousResearch/hermes-agent",
        ),
        "pi" => ("npm install -g @earendil-works/pi-coding-agent", "", "https://pi.dev"),
        _ => ("", "", ""),
    }
}

/// Parse one CSV line from `tasklist /FO CSV /NH` (handles quoted fields and `""` escapes).
fn parse_csv_row(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' && cur.is_empty() {
            in_quotes = true;
        } else if c == ',' {
            fields.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    fields.push(cur);
    fields
}

/// Mirror Go `parseWindowsTasklistRunningAgents` (`internal/agent/running_windows.go`).
pub fn parse_windows_tasklist_running_agents(output: &str, self_pid: u32) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let rec = parse_csv_row(line);
        if rec.len() < 2 {
            continue;
        }
        let Ok(pid) = rec[1].trim().parse::<u32>() else {
            continue;
        };
        if pid == 0 || (self_pid > 0 && pid == self_pid) {
            continue;
        }
        let agent_id = match rec[0].trim().to_ascii_lowercase().as_str() {
            "codex.exe" => Some("codex"),
            "claude.exe" => Some("claude"),
            "opencode.exe" => Some("opencode"),
            "agy.exe" | "antigravity-cli.exe" => Some("agy"),
            "openclaw.exe" => Some("openclaw"),
            "hermes.exe" => Some("hermes"),
            "pi.exe" => Some("pi"),
            _ => None,
        };
        if let Some(id) = agent_id {
            *counts.entry(id.to_string()).or_insert(0) += 1;
        }
    }
    counts
}

fn detect_running_agent_sessions() -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    if let Ok(v) = std::env::var("GATEWAY_DISABLE_RUNNING_PROCESS_PROBE") {
        let t = v.trim();
        if t == "1" || t.eq_ignore_ascii_case("true") {
            return counts;
        }
    }
    #[cfg(unix)]
    {
        let Ok(out) = Command::new("ps")
            .args(["-eo", "pid=,comm=,args="])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return counts;
        };
        if !out.status.success() {
            return counts;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let self_pid = std::process::id();
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let Some((pid_s, rest)) = line.split_once(|c: char| c.is_ascii_whitespace()) else {
                continue;
            };
            let Ok(pid) = pid_s.parse::<u32>() else {
                continue;
            };
            if pid == 0 || pid == self_pid {
                continue;
            }
            let rest = rest.trim_start();
            let (comm, args) = match rest.split_once(|c: char| c.is_ascii_whitespace()) {
                Some((c, a)) => (c, a.trim_start()),
                None => (rest, ""),
            };
            if let Some(id) = match_running_agent_process(comm, args) {
                *counts.entry(id.to_string()).or_insert(0) += 1;
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let Ok(out) = Command::new("tasklist")
            .args(["/FO", "CSV", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return counts;
        };
        if !out.status.success() {
            return counts;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        counts = parse_windows_tasklist_running_agents(&text, std::process::id());
    }
    counts
}

#[cfg(unix)]
fn match_running_agent_process(comm: &str, args: &str) -> Option<&'static str> {
    let lower_joined = format!("{} {}", comm.to_ascii_lowercase(), args.to_ascii_lowercase());
    for excl in [
        "<defunct>",
        "[defunct]",
        "(zombie)",
        "lapwing",
        "codex-code-mode-host",
        "mcp-server",
        "claude helper",
    ] {
        if lower_joined.contains(excl) {
            return None;
        }
    }
    let comm_base = proc_basename(comm);
    let arg0 = args.split_whitespace().next().unwrap_or("");
    let arg0_base = proc_basename(arg0);
    if is_excluded_tool_or_shell(&comm_base) || is_excluded_tool_or_shell(&arg0_base) {
        return None;
    }
    if let Some(id) = match_agent_bin_name(&comm_base).or_else(|| match_agent_bin_name(&arg0_base)) {
        return Some(id);
    }
    let lcomm = comm.to_ascii_lowercase();
    let larg0 = arg0.to_ascii_lowercase();
    if lcomm.contains("/claude/versions/") || larg0.contains("/claude/versions/") {
        return Some("claude");
    }
    if lcomm.contains("/.gemini/antigravity-cli/bin/agy")
        || larg0.contains("/.gemini/antigravity-cli/bin/agy")
    {
        return Some("agy");
    }
    let norm_args = args.to_ascii_lowercase();
    if matches!(comm_base.as_str(), "node" | "nodejs" | "bun" | "deno") {
        for (pat, id) in [
            ("/@openai/codex/", "codex"),
            ("/@anthropic-ai/claude-code/", "claude"),
            ("/opencode-ai/", "opencode"),
            ("/@google/antigravity-cli/", "agy"),
            ("/openclaw/", "openclaw"),
            ("/@earendil-works/pi-coding-agent/", "pi"),
            ("/@mariozechner/pi-coding-agent/", "pi"),
        ] {
            if norm_args.contains(pat) {
                return Some(id);
            }
        }
    }
    if comm_base == "python" || comm_base == "python3" || comm_base.starts_with("python3.") {
        if norm_args.contains("/hermes_agent/")
            || norm_args.contains("/hermes-agent/")
            || norm_args.contains("-m hermes_agent")
        {
            return Some("hermes");
        }
    }
    None
}

#[cfg(unix)]
fn proc_basename(token: &str) -> String {
    let t = token
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .replace('\\', "/")
        .to_ascii_lowercase();
    let t = t.trim_end_matches('/');
    let base = t.rsplit('/').next().unwrap_or(t);
    base.strip_suffix(".exe").unwrap_or(base).to_string()
}

#[cfg(unix)]
fn is_excluded_tool_or_shell(base: &str) -> bool {
    matches!(
        base,
        "grep"
            | "egrep"
            | "fgrep"
            | "rg"
            | "ps"
            | "lsof"
            | "pgrep"
            | "pkill"
            | "awk"
            | "sed"
            | "sh"
            | "zsh"
            | "bash"
            | "dash"
            | "fish"
            | "ksh"
            | "csh"
            | "tcsh"
    )
}

#[cfg(unix)]
fn match_agent_bin_name(base: &str) -> Option<&'static str> {
    match base {
        "codex" => Some("codex"),
        "claude" => Some("claude"),
        "opencode" => Some("opencode"),
        "agy" | "antigravity-cli" => Some("agy"),
        "openclaw" => Some("openclaw"),
        "hermes" => Some("hermes"),
        "pi" => Some("pi"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Agent State Inspection (gateway / direct / config-only)
// ---------------------------------------------------------------------------

fn active_direct_provider_from_snapshot_locked(agent_id: &str) -> String {
    load_existing_snapshot_locked(agent_id)
        .and_then(|s| s.last_applied_fields.get("direct_provider").cloned())
        .unwrap_or_default()
}

fn active_base_url_from_snapshot_locked(agent_id: &str) -> String {
    load_existing_snapshot_locked(agent_id)
        .and_then(|s| s.last_applied_fields.get("base_url").cloned())
        .unwrap_or_default()
}

fn has_agy_oauth_creds() -> bool {
    let home = get_home_dir();
    if home.as_os_str().is_empty() {
        return false;
    }
    [
        home.join(".gemini/antigravity-cli/installation_id"),
        home.join(".gemini/antigravity-cli/jetski_state.pbtxt"),
        home.join(".gemini/oauth_creds.json"),
        home.join(".gemini/google_accounts.json"),
    ]
    .iter()
    .any(|p| p.exists())
}

fn inspect_agy_state_internal() -> ConfigOnlyInspect {
    let cfg_path = get_agy_config_path();
    let path_s = cfg_path.to_string_lossy().into_owned();
    let mut info = ConfigOnlyInspect {
        agent_id: "agy".to_string(),
        config_path: path_s.clone(),
        env_path: path_s,
        has_oauth_creds: has_agy_oauth_creds(),
        ..Default::default()
    };
    let mut cfg_exists = false;
    let mut model_provider = String::new();
    let mut env_opt: Option<Map<String, Value>> = None;

    if cfg_path.exists() {
        cfg_exists = true;
        if let Ok(raw) = std::fs::read(&cfg_path) {
            if let Ok(m) = parse_jsonc_map(&raw) {
                if let Some(mp) = m.get("modelProvider").and_then(|v| v.as_str()) {
                    model_provider = mp.trim().to_string();
                }
                if let Some(mn) = m.get("model").and_then(|v| v.as_str()) {
                    info.model = mn.trim().to_string();
                } else if let Some(mn) = m
                    .get("model")
                    .and_then(|v| v.get("name"))
                    .and_then(|v| v.as_str())
                {
                    info.model = mn.trim().to_string();
                }
                if let Some(em) = m.get("env").and_then(|v| v.as_object()) {
                    let gkey = json_env_string(em, "GEMINI_API_KEY");
                    let gokey = json_env_string(em, "GOOGLE_API_KEY");
                    let creds = json_env_string(em, "GOOGLE_APPLICATION_CREDENTIALS");
                    if !gkey.is_empty() {
                        info.has_api_key = true;
                        info.masked_api_key = mask_key_short(&gkey);
                    } else if !gokey.is_empty() {
                        info.has_api_key = true;
                        info.masked_api_key = mask_key_short(&gokey);
                    } else if !creds.is_empty() && Path::new(&creds).exists() {
                        info.has_api_key = true;
                        info.masked_api_key = "GCP Service Account".to_string();
                    }
                    info.google_project = json_env_string(em, "GOOGLE_CLOUD_PROJECT");
                    info.google_region = json_env_string(em, "GOOGLE_CLOUD_LOCATION");
                    env_opt = Some(em.clone());
                }
            }
        }
    }

    if model_provider.eq_ignore_ascii_case("gemini") {
        let use_vertex = is_truthy_env_flag(env_opt.as_ref(), "GOOGLE_GENAI_USE_VERTEXAI");
        let creds_path = env_opt
            .as_ref()
            .map(|e| json_env_string(e, "GOOGLE_APPLICATION_CREDENTIALS"))
            .unwrap_or_default();
        let gkey = env_opt
            .as_ref()
            .map(|e| json_env_string(e, "GEMINI_API_KEY"))
            .unwrap_or_default();
        let gokey = env_opt
            .as_ref()
            .map(|e| json_env_string(e, "GOOGLE_API_KEY"))
            .unwrap_or_default();
        if use_vertex || !creds_path.is_empty() || (!gokey.is_empty() && gkey.is_empty()) {
            info.auth_mode = "vertex-ai".to_string();
        } else {
            info.auth_mode = "gemini-api-key".to_string();
        }
    } else if model_provider.is_empty() && (info.has_oauth_creds || cfg_exists) {
        info.auth_mode = "oauth-personal".to_string();
    }
    info
}

fn is_agy_auth_ready(inspect: &ConfigOnlyInspect) -> bool {
    match inspect.auth_mode.as_str() {
        "gemini-api-key" => inspect.has_api_key,
        "vertex-ai" => inspect.has_api_key || !inspect.google_project.is_empty(),
        "oauth-personal" => inspect.has_oauth_creds,
        _ => false,
    }
}

fn is_agent_pointed_at_gateway(agent_id: &str, raw: &[u8], gateway_url: &str) -> bool {
    let (body, _) = split_utf8_bom(raw);
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return false;
    }
    match agent_id {
        "codex" => {
            let text = String::from_utf8_lossy(body);
            if let Ok(toml::Value::Table(tbl)) = toml::from_str::<toml::Value>(&text) {
                if let Some(toml::Value::String(mp)) = tbl.get("model_provider") {
                    if matches!(
                        mp.as_str(),
                        CODEX_PROVIDER_KEY | LEGACY_CODEX_PROVIDER_AI_GATEWAY | LEGACY_CODEX_PROVIDER
                    ) {
                        if let Some(bu) = tbl
                            .get("model_providers")
                            .and_then(|v| v.get(mp.as_str()))
                            .and_then(|v| v.get("base_url"))
                            .and_then(|v| v.as_str())
                        {
                            if same_url_host_port(bu, gateway_url) {
                                return true;
                            }
                        }
                    }
                }
                if let Some(toml::Value::String(obu)) = tbl.get("openai_base_url") {
                    if same_url_host_port(obu, gateway_url) {
                        return true;
                    }
                }
            }
            false
        }
        "claude" => {
            let Ok(m) = parse_jsonc_map(body) else { return false };
            let Some(env) = m.get("env").and_then(|v| v.as_object()) else { return false };
            if has_claude_cloud_override(env) {
                return false;
            }
            same_url_host_port(&json_env_string(env, "ANTHROPIC_BASE_URL"), gateway_url)
        }
        "opencode" => {
            let Ok(m) = parse_jsonc_map(body) else { return false };
            let mod_str = extract_opencode_model_string(&m);
            if mod_str.starts_with(&format!("{OPENCODE_PROVIDER_KEY}/"))
                || mod_str.starts_with(&format!("{LEGACY_OPENCODE_PROVIDER_KEY}/"))
            {
                for pk in [OPENCODE_PROVIDER_KEY, LEGACY_OPENCODE_PROVIDER_KEY] {
                    if let Some((entry, _)) = extract_opencode_provider_entry(&m, pk) {
                        let (bu, _) = extract_opencode_endpoint_and_key(entry);
                        if same_url_host_port(&bu, gateway_url) {
                            return true;
                        }
                    }
                }
            }
            if let Some(bu) = m.get("baseURL").and_then(|v| v.as_str()) {
                if same_url_host_port(bu, gateway_url)
                    && !mod_str.starts_with(&format!("{OPENCODE_DIRECT_PROVIDER_KEY}/"))
                {
                    return true;
                }
            }
            false
        }
        "openclaw" => {
            let Ok(m) = parse_jsonc_map(body) else { return false };
            let primary = extract_openclaw_primary_model(&m);
            if primary.starts_with(&format!("{OPENCLAW_PROVIDER_KEY}/"))
                || primary.starts_with(&format!("{LEGACY_OPENCLAW_PROVIDER_KEY}/"))
            {
                for pk in [OPENCLAW_PROVIDER_KEY, LEGACY_OPENCLAW_PROVIDER_KEY] {
                    if let Some(p) = extract_openclaw_provider_map(&m, pk) {
                        if let Some(bu) = p.get("baseUrl").and_then(|v| v.as_str()) {
                            if same_url_host_port(bu, gateway_url) {
                                return true;
                            }
                        }
                    }
                }
            }
            false
        }
        "hermes" => parse_hermes_model_yaml(body)
            .map(|p| p.provider == "custom" && same_url_host_port(&p.base_url, gateway_url))
            .unwrap_or(false),
        "pi" => {
            let Ok(m) = parse_jsonc_map(body) else { return false };
            let (dp, _) = read_pi_settings_provider_and_model(&get_pi_settings_config_path());
            for pk in [PI_PROVIDER_KEY, LEGACY_PI_PROVIDER_KEY] {
                if let Some(p) = extract_pi_provider_map(&m, pk) {
                    if let Some(bu) = p.get("baseUrl").and_then(|v| v.as_str()) {
                        if same_url_host_port(bu, gateway_url) && (dp.is_empty() || dp == pk) {
                            return true;
                        }
                    }
                }
            }
            false
        }
        "agy" => {
            let Ok(m) = parse_jsonc_map(body) else { return false };
            let mp = m.get("modelProvider").and_then(|v| v.as_str()).unwrap_or("");
            if !mp.trim().eq_ignore_ascii_case("gemini") {
                return false;
            }
            let Some(env) = m.get("env").and_then(|v| v.as_object()) else { return false };
            if is_truthy_env_flag(Some(env), "GOOGLE_GENAI_USE_VERTEXAI") {
                return false;
            }
            same_url_host_port(&json_env_string(env, "GOOGLE_GEMINI_BASE_URL"), gateway_url)
        }
        _ => false,
    }
}

fn is_agent_pointed_at_direct_provider(
    agent_id: &str,
    raw: &[u8],
    gateway_url: &str,
    expected_base: &str,
) -> bool {
    if raw.is_empty() || is_agent_pointed_at_gateway(agent_id, raw, gateway_url) {
        return false;
    }
    let live = extract_live_agent_base_url(agent_id, raw);
    match agent_id {
        "codex" => {
            extract_top_level_toml_string(&String::from_utf8_lossy(raw), "model_provider")
                == CODEX_DIRECT_PROVIDER_KEY
                && (expected_base.is_empty() || same_direct_base_url(&live, expected_base))
        }
        "opencode" => {
            let Ok(m) = parse_jsonc_map(raw) else { return false };
            extract_opencode_model_string(&m)
                .starts_with(&format!("{OPENCODE_DIRECT_PROVIDER_KEY}/"))
                && (expected_base.is_empty() || same_direct_base_url(&live, expected_base))
        }
        "openclaw" => {
            let Ok(m) = parse_jsonc_map(raw) else { return false };
            extract_openclaw_primary_model(&m)
                .starts_with(&format!("{OPENCLAW_DIRECT_PROVIDER_KEY}/"))
                && (expected_base.is_empty() || same_direct_base_url(&live, expected_base))
        }
        "pi" => {
            let (dp, _) = read_pi_settings_provider_and_model(&get_pi_settings_config_path());
            dp == PI_DIRECT_PROVIDER_KEY
                && (expected_base.is_empty() || same_direct_base_url(&live, expected_base))
        }
        "claude" | "hermes" | "agy" => {
            expected_base.is_empty() || same_direct_base_url(&live, expected_base)
        }
        _ => false,
    }
}

fn extract_live_agent_base_url(agent_id: &str, raw: &[u8]) -> String {
    let (body, _) = split_utf8_bom(raw);
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return String::new();
    }
    match agent_id {
        "codex" => {
            let text = String::from_utf8_lossy(body);
            if let Ok(toml::Value::Table(tbl)) = toml::from_str::<toml::Value>(&text) {
                if let Some(toml::Value::String(mp)) = tbl.get("model_provider") {
                    if let Some(bu) = tbl
                        .get("model_providers")
                        .and_then(|v| v.get(mp.as_str()))
                        .and_then(|v| v.get("base_url"))
                        .and_then(|v| v.as_str())
                    {
                        if !bu.trim().is_empty() {
                            return bu.trim().to_string();
                        }
                    }
                }
                if let Some(toml::Value::String(obu)) = tbl.get("openai_base_url") {
                    return obu.trim().to_string();
                }
            }
            String::new()
        }
        "claude" => parse_jsonc_map(body)
            .ok()
            .and_then(|m| {
                m.get("env")
                    .and_then(|v| v.as_object())
                    .map(|e| json_env_string(e, "ANTHROPIC_BASE_URL"))
            })
            .unwrap_or_default(),
        "opencode" => parse_jsonc_map(body)
            .ok()
            .map(|m| {
                let mod_s = extract_opencode_model_string(&m);
                let order: Vec<&str> = match mod_s.split_once('/') {
                    Some((p, _)) if !p.is_empty() => vec![p],
                    _ => vec![
                        OPENCODE_PROVIDER_KEY,
                        LEGACY_OPENCODE_PROVIDER_KEY,
                        OPENCODE_DIRECT_PROVIDER_KEY,
                        "openai",
                    ],
                };
                for pk in order {
                    if let Some((entry, _)) = extract_opencode_provider_entry(&m, pk) {
                        let (bu, _) = extract_opencode_endpoint_and_key(entry);
                        if !bu.is_empty() {
                            return bu;
                        }
                    }
                }
                m.get("baseURL")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string()
            })
            .unwrap_or_default(),
        "openclaw" => parse_jsonc_map(body)
            .ok()
            .map(|m| {
                let primary = extract_openclaw_primary_model(&m);
                let order: Vec<&str> = match primary.split_once('/') {
                    Some((p, _)) if !p.is_empty() => vec![p],
                    _ => vec![OPENCLAW_PROVIDER_KEY, OPENCLAW_DIRECT_PROVIDER_KEY],
                };
                for pk in order {
                    if let Some(p) = extract_openclaw_provider_map(&m, pk) {
                        if let Some(bu) = p.get("baseUrl").and_then(|v| v.as_str()) {
                            if !bu.trim().is_empty() {
                                return bu.trim().to_string();
                            }
                        }
                    }
                }
                String::new()
            })
            .unwrap_or_default(),
        "hermes" => parse_hermes_model_yaml(body)
            .map(|p| p.base_url.trim().to_string())
            .unwrap_or_default(),
        "pi" => parse_jsonc_map(body)
            .ok()
            .map(|m| {
                let (dp, _) = read_pi_settings_provider_and_model(&get_pi_settings_config_path());
                let mut order = Vec::new();
                if !dp.is_empty() {
                    order.push(dp.as_str());
                }
                for k in [PI_PROVIDER_KEY, PI_DIRECT_PROVIDER_KEY] {
                    if !order.contains(&k) {
                        order.push(k);
                    }
                }
                for pk in order {
                    if let Some(p) = extract_pi_provider_map(&m, pk) {
                        if let Some(bu) = p.get("baseUrl").and_then(|v| v.as_str()) {
                            if !bu.trim().is_empty() {
                                return bu.trim().to_string();
                            }
                        }
                    }
                }
                String::new()
            })
            .unwrap_or_default(),
        "agy" => parse_jsonc_map(body)
            .ok()
            .map(|m| {
                if let Some(env) = m.get("env").and_then(|v| v.as_object()) {
                    for k in [
                        "GOOGLE_GEMINI_BASE_URL",
                        "GEMINI_BASE_URL",
                        "GOOGLE_VERTEX_BASE_URL",
                    ] {
                        let bu = json_env_string(env, k);
                        if !bu.is_empty() {
                            return bu;
                        }
                    }
                }
                m.get("baseUrl")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string()
            })
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn extract_configured_agent_token(agent_id: &str, cfg_bytes: &[u8]) -> String {
    let (body, _) = split_utf8_bom(cfg_bytes);
    match agent_id {
        "codex" => {
            let text = String::from_utf8_lossy(body);
            if let Ok(toml::Value::Table(tbl)) = toml::from_str::<toml::Value>(&text) {
                if let Some(toml::Value::String(mp)) = tbl.get("model_provider") {
                    if let Some(tok) = tbl
                        .get("model_providers")
                        .and_then(|v| v.get(mp.as_str()))
                        .and_then(|v| v.get("experimental_bearer_token"))
                        .and_then(|v| v.as_str())
                    {
                        return tok.trim().to_string();
                    }
                }
            }
            String::new()
        }
        "claude" => parse_jsonc_map(body)
            .ok()
            .and_then(|m| {
                m.get("env")
                    .and_then(|v| v.as_object())
                    .map(|e| json_env_string(e, "ANTHROPIC_AUTH_TOKEN"))
            })
            .unwrap_or_default(),
        "opencode" => parse_jsonc_map(body)
            .ok()
            .and_then(|m| {
                for pk in [OPENCODE_PROVIDER_KEY, LEGACY_OPENCODE_PROVIDER_KEY] {
                    if let Some((entry, _)) = extract_opencode_provider_entry(&m, pk) {
                        let (_, ak) = extract_opencode_endpoint_and_key(entry);
                        if !ak.is_empty() {
                            return Some(ak);
                        }
                    }
                }
                None
            })
            .unwrap_or_default(),
        "openclaw" => parse_jsonc_map(body)
            .ok()
            .and_then(|m| {
                for pk in [OPENCLAW_PROVIDER_KEY, LEGACY_OPENCLAW_PROVIDER_KEY] {
                    if let Some(p) = extract_openclaw_provider_map(&m, pk) {
                        if let Some(ak) = p.get("apiKey").and_then(|v| v.as_str()) {
                            return Some(ak.trim().to_string());
                        }
                    }
                }
                None
            })
            .unwrap_or_default(),
        "pi" => parse_jsonc_map(body)
            .ok()
            .and_then(|m| {
                for pk in [PI_PROVIDER_KEY, LEGACY_PI_PROVIDER_KEY] {
                    if let Some(p) = extract_pi_provider_map(&m, pk) {
                        if let Some(ak) = p.get("apiKey").and_then(|v| v.as_str()) {
                            return Some(ak.trim().to_string());
                        }
                    }
                }
                None
            })
            .unwrap_or_default(),
        "agy" => parse_jsonc_map(body)
            .ok()
            .and_then(|m| {
                m.get("env")
                    .and_then(|v| v.as_object())
                    .map(|e| json_env_string(e, "GEMINI_API_KEY"))
            })
            .unwrap_or_default(),
        "hermes" => {
            if let Ok(raw_env) = std::fs::read_to_string(get_hermes_env_path()) {
                for line in raw_env.lines() {
                    let t = line.trim();
                    let body = t.strip_prefix("export ").unwrap_or(t);
                    if let Some(val) = body.strip_prefix("OPENAI_API_KEY=") {
                        return val.trim().trim_matches('"').trim_matches('\'').to_string();
                    }
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Direct Provider Compatibility
// ---------------------------------------------------------------------------

fn is_vertex_type(t: &str) -> bool {
    matches!(
        t.trim().to_ascii_lowercase().as_str(),
        "gcp_vertex_ai" | "vertex_ai" | "gcp"
    )
}

fn is_ai_studio_type(t: &str) -> bool {
    matches!(
        t.trim().to_ascii_lowercase().as_str(),
        "google_ai_studio" | "ai_studio"
    )
}

fn is_openai_responses_type(t: &str) -> bool {
    matches!(
        t.trim().to_ascii_lowercase().as_str(),
        "openai_responses" | "responses"
    )
}

fn is_openai_chat_compatible_type(t: &str) -> bool {
    matches!(
        t.trim().to_ascii_lowercase().as_str(),
        "openai_chat" | "openai_compatible" | "openrouter" | "nvidia"
    )
}

fn is_anthropic_type(t: &str) -> bool {
    matches!(
        t.trim().to_ascii_lowercase().as_str(),
        "anthropic" | "anthropic_messages" | "anthropic_compatible"
    )
}

pub fn is_direct_compatible(agent_id: &str, provider_type: &str) -> bool {
    match normalize_agent_id(agent_id).as_str() {
        "codex" => is_openai_responses_type(provider_type),
        "opencode" => is_openai_chat_compatible_type(provider_type),
        "claude" => is_anthropic_type(provider_type),
        "agy" => is_vertex_type(provider_type) || is_ai_studio_type(provider_type),
        "openclaw" | "hermes" => {
            is_openai_chat_compatible_type(provider_type) || is_anthropic_type(provider_type)
        }
        "pi" => {
            is_openai_chat_compatible_type(provider_type)
                || is_openai_responses_type(provider_type)
                || is_anthropic_type(provider_type)
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Core Operations
// ---------------------------------------------------------------------------

pub fn list_agents(gateway_url: &str) -> Vec<AgentInfo> {
    let _guard = lock_agent_mu();
    let running = detect_running_agent_sessions();
    let goos = go_os_name();
    let mut out = Vec::with_capacity(SUPPORTED_AGENTS.len());

    for &id in SUPPORTED_AGENTS {
        let mut info = match id {
            "codex" => {
                let p = get_codex_config_path();
                let raw = std::fs::read(&p).unwrap_or_default();
                let mut status = "unconfigured";
                let mut mode = "none";
                let mut model = String::new();
                let mut base_url = String::new();
                let mut direct_prov = String::new();
                if !raw.is_empty() {
                    if is_agent_pointed_at_gateway("codex", &raw, gateway_url) {
                        status = "configured";
                        mode = "gateway";
                    }
                    model = extract_top_level_toml_string(&String::from_utf8_lossy(&raw), "model");
                    base_url = extract_live_agent_base_url("codex", &raw);
                }
                if mode == "none" {
                    let dp = active_direct_provider_from_snapshot_locked("codex");
                    let eb = active_base_url_from_snapshot_locked("codex");
                    if !dp.is_empty() && is_agent_pointed_at_direct_provider("codex", &raw, gateway_url, &eb) {
                        direct_prov = dp;
                        mode = "direct_provider";
                        status = "configured";
                        if base_url.is_empty() {
                            base_url = eb;
                        }
                    }
                }
                AgentInfo {
                    id: id.into(),
                    name: agent_display_name(id).into(),
                    config_path: p.to_string_lossy().into_owned(),
                    status: status.into(),
                    integration_mode: INTEGRATION_MODE_PROXY.into(),
                    supports_proxy: true,
                    active_mode: mode.into(),
                    active_provider: direct_prov,
                    active_base_url: base_url,
                    active_model: model,
                    backup_exists: has_gateway_backup(id),
                    ..Default::default()
                }
            }
            "claude" => {
                let p = get_claude_config_path();
                let raw = std::fs::read(&p).unwrap_or_default();
                let mut status = "unconfigured";
                let mut mode = "none";
                let mut model = String::new();
                let mut base_url = String::new();
                let mut direct_prov = String::new();
                if !raw.is_empty() {
                    if is_agent_pointed_at_gateway("claude", &raw, gateway_url) {
                        status = "configured";
                        mode = "gateway";
                    }
                    if let Ok(m) = parse_jsonc_map(&raw) {
                        model = extract_claude_active_model(&m);
                    }
                    base_url = extract_live_agent_base_url("claude", &raw);
                }
                if mode == "none" {
                    let dp = active_direct_provider_from_snapshot_locked("claude");
                    let eb = active_base_url_from_snapshot_locked("claude");
                    if !dp.is_empty() && is_agent_pointed_at_direct_provider("claude", &raw, gateway_url, &eb) {
                        direct_prov = dp;
                        mode = "direct_provider";
                        status = "configured";
                        if base_url.is_empty() {
                            base_url = eb;
                        }
                    }
                }
                AgentInfo {
                    id: id.into(),
                    name: agent_display_name(id).into(),
                    config_path: p.to_string_lossy().into_owned(),
                    status: status.into(),
                    integration_mode: INTEGRATION_MODE_PROXY.into(),
                    supports_proxy: true,
                    active_mode: mode.into(),
                    active_provider: direct_prov,
                    active_base_url: base_url,
                    active_model: model,
                    backup_exists: has_gateway_backup(id),
                    ..Default::default()
                }
            }
            "opencode" => {
                let p = resolve_opencode_active_target_path();
                let raw = std::fs::read(&p).unwrap_or_default();
                let mut status = "unconfigured";
                let mut mode = "none";
                let mut model = String::new();
                let mut base_url = String::new();
                let mut direct_prov = String::new();
                if !raw.is_empty() {
                    if is_agent_pointed_at_gateway("opencode", &raw, gateway_url) {
                        status = "configured";
                        mode = "gateway";
                    }
                    if let Ok(m) = parse_jsonc_map(&raw) {
                        let ms = extract_opencode_model_string(&m);
                        if !ms.is_empty() {
                            model = normalize_opencode_model_name(&ms);
                        }
                    }
                    base_url = extract_live_agent_base_url("opencode", &raw);
                }
                if mode == "none" {
                    let dp = active_direct_provider_from_snapshot_locked("opencode");
                    let eb = active_base_url_from_snapshot_locked("opencode");
                    if !dp.is_empty() && is_agent_pointed_at_direct_provider("opencode", &raw, gateway_url, &eb) {
                        direct_prov = dp;
                        mode = "direct_provider";
                        status = "configured";
                        if base_url.is_empty() {
                            base_url = eb;
                        }
                    }
                }
                AgentInfo {
                    id: id.into(),
                    name: agent_display_name(id).into(),
                    config_path: p.to_string_lossy().into_owned(),
                    status: status.into(),
                    integration_mode: INTEGRATION_MODE_PROXY.into(),
                    supports_proxy: true,
                    active_mode: mode.into(),
                    active_provider: direct_prov,
                    active_base_url: base_url,
                    active_model: model,
                    backup_exists: has_gateway_backup(id),
                    ..Default::default()
                }
            }
            "agy" => {
                let inspect = inspect_agy_state_internal();
                let raw = std::fs::read(&inspect.config_path).unwrap_or_default();
                let mut auth_ready = !inspect.auth_mode.is_empty() && is_agy_auth_ready(&inspect);
                let mut base_url = extract_live_agent_base_url("agy", &raw);
                let mut status = "unconfigured";
                let mut mode = "none";
                let mut direct_prov = String::new();
                if is_agent_pointed_at_gateway("agy", &raw, gateway_url) {
                    status = "configured";
                    mode = "gateway";
                    auth_ready = true;
                } else {
                    let dp = active_direct_provider_from_snapshot_locked("agy");
                    let eb = active_base_url_from_snapshot_locked("agy");
                    if !dp.is_empty() && is_agent_pointed_at_direct_provider("agy", &raw, gateway_url, &eb) {
                        direct_prov = dp;
                        mode = "direct_provider";
                        if auth_ready {
                            status = "configured";
                        }
                        if base_url.is_empty() {
                            base_url = eb;
                        }
                    } else if auth_ready {
                        status = "configured";
                        mode = "config_only";
                    }
                }
                AgentInfo {
                    id: id.into(),
                    name: agent_display_name(id).into(),
                    config_path: inspect.config_path,
                    status: status.into(),
                    integration_mode: INTEGRATION_MODE_PROXY.into(),
                    supports_proxy: true,
                    active_mode: mode.into(),
                    active_provider: direct_prov,
                    active_base_url: base_url,
                    auth_configured: if auth_ready { Some(true) } else { None },
                    auth_mode: inspect.auth_mode,
                    masked_api_key: inspect.masked_api_key,
                    active_model: inspect.model,
                    backup_exists: has_gateway_backup(id),
                    ..Default::default()
                }
            }
            "openclaw" => {
                let p = get_openclaw_config_path();
                let raw = std::fs::read(&p).unwrap_or_default();
                let mut status = "unconfigured";
                let mut mode = "none";
                let mut model = String::new();
                let mut base_url = String::new();
                let mut direct_prov = String::new();
                if !raw.is_empty() {
                    if is_agent_pointed_at_gateway("openclaw", &raw, gateway_url) {
                        status = "configured";
                        mode = "gateway";
                    }
                    if let Ok(m) = parse_jsonc_map(&raw) {
                        model = normalize_openclaw_model_name(&extract_openclaw_primary_model(&m));
                    }
                    base_url = extract_live_agent_base_url("openclaw", &raw);
                }
                if mode == "none" {
                    let dp = active_direct_provider_from_snapshot_locked("openclaw");
                    let eb = active_base_url_from_snapshot_locked("openclaw");
                    if !dp.is_empty() && is_agent_pointed_at_direct_provider("openclaw", &raw, gateway_url, &eb) {
                        direct_prov = dp;
                        mode = "direct_provider";
                        status = "configured";
                        if base_url.is_empty() {
                            base_url = eb;
                        }
                    }
                }
                AgentInfo {
                    id: id.into(),
                    name: agent_display_name(id).into(),
                    config_path: p.to_string_lossy().into_owned(),
                    status: status.into(),
                    integration_mode: INTEGRATION_MODE_PROXY.into(),
                    supports_proxy: true,
                    active_mode: mode.into(),
                    active_provider: direct_prov,
                    active_base_url: base_url,
                    active_model: model,
                    backup_exists: has_gateway_backup(id),
                    ..Default::default()
                }
            }
            "hermes" => {
                let p = get_hermes_config_path();
                let raw = std::fs::read(&p).unwrap_or_default();
                let mut status = "unconfigured";
                let mut mode = "none";
                let mut model = String::new();
                let mut base_url = String::new();
                let mut direct_prov = String::new();
                if !raw.is_empty() {
                    if is_agent_pointed_at_gateway("hermes", &raw, gateway_url) {
                        status = "configured";
                        mode = "gateway";
                    }
                    if let Ok(parsed) = parse_hermes_model_yaml(&raw) {
                        model = if parsed.is_scalar {
                            parsed.scalar_value
                        } else {
                            parsed.default_model
                        };
                        base_url = parsed.base_url.trim().to_string();
                    }
                }
                if mode == "none" {
                    let dp = active_direct_provider_from_snapshot_locked("hermes");
                    let eb = active_base_url_from_snapshot_locked("hermes");
                    if !dp.is_empty() && is_agent_pointed_at_direct_provider("hermes", &raw, gateway_url, &eb) {
                        direct_prov = dp;
                        mode = "direct_provider";
                        status = "configured";
                        if base_url.is_empty() {
                            base_url = eb;
                        }
                    }
                }
                AgentInfo {
                    id: id.into(),
                    name: agent_display_name(id).into(),
                    config_path: p.to_string_lossy().into_owned(),
                    status: status.into(),
                    integration_mode: INTEGRATION_MODE_PROXY.into(),
                    supports_proxy: true,
                    active_mode: mode.into(),
                    active_provider: direct_prov,
                    active_base_url: base_url,
                    active_model: model,
                    backup_exists: has_gateway_backup(id),
                    ..Default::default()
                }
            }
            "pi" => {
                let models_p = get_pi_models_config_path();
                let settings_p = get_pi_settings_config_path();
                let raw = std::fs::read(&models_p).unwrap_or_default();
                let mut status = "unconfigured";
                let mut mode = "none";
                let mut base_url = String::new();
                let mut direct_prov = String::new();
                if !raw.is_empty() {
                    if is_agent_pointed_at_gateway("pi", &raw, gateway_url) {
                        status = "configured";
                        mode = "gateway";
                    }
                    base_url = extract_live_agent_base_url("pi", &raw);
                }
                let (_, dm) = read_pi_settings_provider_and_model(&settings_p);
                let model = normalize_pi_model_name(&dm);
                if mode == "none" {
                    let dp = active_direct_provider_from_snapshot_locked("pi");
                    let eb = active_base_url_from_snapshot_locked("pi");
                    if !dp.is_empty() && is_agent_pointed_at_direct_provider("pi", &raw, gateway_url, &eb) {
                        direct_prov = dp;
                        mode = "direct_provider";
                        status = "configured";
                        if base_url.is_empty() {
                            base_url = eb;
                        }
                    }
                }
                AgentInfo {
                    id: id.into(),
                    name: agent_display_name(id).into(),
                    config_path: models_p.to_string_lossy().into_owned(),
                    status: status.into(),
                    integration_mode: INTEGRATION_MODE_PROXY.into(),
                    supports_proxy: true,
                    active_mode: mode.into(),
                    active_provider: direct_prov,
                    active_base_url: base_url,
                    active_model: model,
                    backup_exists: has_gateway_backup(id),
                    ..Default::default()
                }
            }
            _ => continue,
        };
        let cli = find_cli(id);
        info.cli_installed = cli.is_some();
        info.cli_path = cli.unwrap_or_default();
        let (prim, alt, url) = get_install_guide_for_os(id, goos);
        info.host_os = goos.to_string();
        info.install_command = prim.to_string();
        info.install_alt = alt.to_string();
        info.install_url = url.to_string();
        info.running_sessions = running.get(id).copied().unwrap_or(0);
        out.push(info);
    }
    out
}

pub fn apply_agent_with_options(agent_id: &str, opts: ApplyOptions) -> Result<(), String> {
    let _guard = lock_agent_mu();
    let id = normalize_agent_id(agent_id);
    if !is_supported_agent(&id) {
        return Err(format!("unknown agent: {id}"));
    }
    let clean_gw = if opts.gateway_url.trim().is_empty() {
        "http://127.0.0.1:8399".to_string()
    } else {
        opts.gateway_url.trim().trim_end_matches('/').to_string()
    };
    let default_model = if opts.default_model.trim().is_empty() {
        "auto".to_string()
    } else {
        opts.default_model.trim().to_string()
    };
    let bearer = if opts.api_key.trim().is_empty() {
        "PROXY_MANAGED".to_string()
    } else {
        opts.api_key.trim().to_string()
    };
    let model_list = build_ordered_model_list(&default_model, &opts.models);
    let mut sorted = model_list.clone();
    sorted.sort();
    let contract_key = sha256_hex(
        format!(
            "{id}|{clean_gw}|{default_model}|{bearer}|{}{}",
            sorted.join(","),
            if id == "claude" { "|gw_discovery=1" } else { "" }
        )
        .as_bytes(),
    );

    match id.as_str() {
        "codex" => {
            let p = get_codex_config_path();
            let codex_dir = p.parent().unwrap_or_else(|| Path::new("."));
            let auth_p = codex_dir.join("auth.json");
            let mut raw = Vec::new();
            let mut pre_hash = String::new();
            let mut has_bom = false;
            if p.exists() {
                raw = std::fs::read(&p).map_err(|e| e.to_string())?;
                pre_hash = sha256_hex(&raw);
                let (body, bom) = split_utf8_bom(&raw);
                has_bom = bom;
                let text = String::from_utf8_lossy(body);
                if let Err(e) = validate_toml(&text) {
                    return Err(format!(
                        "failed to parse existing {}; aborted write to protect original file: {e}",
                        p.display()
                    ));
                }
            }
            ensure_snapshot("codex", &p, &[auth_p])?;
            let (body, _) = split_utf8_bom(&raw);
            let cleaned = remove_top_level_toml_keys(&String::from_utf8_lossy(body), &["openai_base_url"]);
            let catalog_path = codex_gateway_catalog_path();
            let catalog_str = catalog_path.to_string_lossy();
            let mut patched = patch_toml_top_level(
                &cleaned,
                &[
                    ("model", &default_model),
                    ("model_provider", CODEX_PROVIDER_KEY),
                    ("model_catalog_json", &catalog_str),
                ],
            );
            for old in [
                LEGACY_CODEX_PROVIDER,
                LEGACY_CODEX_PROVIDER_AI_GATEWAY,
                CODEX_DIRECT_PROVIDER_KEY,
            ] {
                patched = replace_toml_section(&patched, &format!("[model_providers.{old}]"), "");
            }
            let gw_url_v1 = format!("{clean_gw}/v1");
            let provider_table = format!(
                "[model_providers.{CODEX_PROVIDER_KEY}]\nname = \"Lapwing\"\nbase_url = {}\nwire_api = \"responses\"\nexperimental_bearer_token = {}\n",
                serde_json::to_string(&gw_url_v1).unwrap(),
                serde_json::to_string(&bearer).unwrap()
            );
            patched = replace_toml_section(
                &patched,
                &format!("[model_providers.{CODEX_PROVIDER_KEY}]"),
                &provider_table,
            );
            validate_toml(&patched)
                .map_err(|e| format!("generated Codex TOML config failed validation; write aborted: {e}"))?;
            sync_codex_models_catalog_locked(&model_list)?;
            let final_bytes = prepend_bom_if_needed(patched.as_bytes(), has_bom);
            write_file_atomic(&p, &final_bytes, 0o600)?;
            let mut fields = BTreeMap::new();
            fields.insert("model".into(), default_model);
            fields.insert("model_provider".into(), CODEX_PROVIDER_KEY.into());
            fields.insert("model_catalog_json".into(), catalog_str.into_owned());
            fields.insert("base_url".into(), gw_url_v1);
            fields.insert("direct_provider".into(), String::new());
            update_snapshot_applied_state("codex", &contract_key, fields, None, &pre_hash, &final_bytes, BTreeMap::new());
            Ok(())
        }
        "claude" => {
            let p = get_claude_config_path();
            let ob_path = get_claude_onboarding_state_path();
            let mut raw = Vec::new();
            let mut pre_hash = String::new();
            if p.exists() {
                raw = std::fs::read(&p).map_err(|e| e.to_string())?;
                pre_hash = sha256_hex(&raw);
                parse_jsonc_map(&raw).map_err(|e| {
                    format!(
                        "failed to parse existing {}; aborted write to protect original file: {e}",
                        p.display()
                    )
                })?;
            }
            ensure_snapshot("claude", &p, &[ob_path.clone()])?;
            let mut patched = raw;
            patched = set_jsonc_path(&patched, &Value::String(default_model.clone()), &["model"])?;
            patched = set_jsonc_path(&patched, &Value::String(clean_gw.clone()), &["env", "ANTHROPIC_BASE_URL"])?;
            patched = set_jsonc_path(&patched, &Value::String(bearer.clone()), &["env", "ANTHROPIC_AUTH_TOKEN"])?;
            patched = set_jsonc_path(&patched, &Value::String("1".into()), &["env", "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY"])?;
            for aside in [
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_MODEL",
                "CLAUDE_CODE_USE_BEDROCK",
                "CLAUDE_CODE_USE_VERTEX",
                "CLAUDE_CODE_USE_FOUNDRY",
                "ANTHROPIC_BEDROCK_BASE_URL",
                "ANTHROPIC_VERTEX_BASE_URL",
                "ANTHROPIC_FOUNDRY_BASE_URL",
                "ANTHROPIC_VERTEX_PROJECT_ID",
                "CLOUD_ML_REGION",
                "GOOGLE_APPLICATION_CREDENTIALS",
            ] {
                patched = delete_jsonc_path(&patched, &["env", aside])?;
            }
            for tier in [
                "ANTHROPIC_SMALL_FAST_MODEL",
                "ANTHROPIC_DEFAULT_SONNET_MODEL",
                "ANTHROPIC_DEFAULT_OPUS_MODEL",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            ] {
                patched = set_jsonc_path(&patched, &Value::String(default_model.clone()), &["env", tier])?;
            }
            write_file_atomic(&p, &patched, 0o600)?;
            let injected = ensure_claude_onboarding_flag(&ob_path)?;
            let mut extra_hashes = BTreeMap::new();
            if let Ok(b) = std::fs::read(&ob_path) {
                extra_hashes.insert(ob_path.to_string_lossy().into_owned(), sha256_hex(&b));
            }
            let mut fields = BTreeMap::new();
            fields.insert("model".into(), default_model);
            fields.insert("base_url".into(), clean_gw);
            fields.insert("direct_provider".into(), String::new());
            update_snapshot_applied_state("claude", &contract_key, fields, Some(injected), &pre_hash, &patched, extra_hashes);
            Ok(())
        }
        "opencode" => {
            let p = resolve_opencode_active_target_path();
            let is_strict_json = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.eq_ignore_ascii_case("json"))
                .unwrap_or(false);
            let mut raw = Vec::new();
            let mut pre_hash = String::new();
            let mut existing = None;
            if p.exists() {
                raw = std::fs::read(&p).map_err(|e| e.to_string())?;
                pre_hash = sha256_hex(&raw);
                let parsed = parse_jsonc_map(&raw).map_err(|e| {
                    format!(
                        "failed to parse existing {}; aborted write to protect original file: {e}",
                        p.display()
                    )
                })?;
                existing = Some(parsed);
            }
            ensure_snapshot("opencode", &p, &[])?;
            let use_v2 = should_use_opencode_v2(existing.as_ref());
            let (target_c, other_c) = if use_v2 {
                ("providers", "provider")
            } else {
                ("provider", "providers")
            };
            let mut patched = raw;
            if existing.as_ref().and_then(|m| m.get("$schema")).is_none() {
                patched = set_jsonc_path(&patched, &Value::String(OPENCODE_SCHEMA_URL.into()), &["$schema"])?;
            }
            if let Some(m) = existing.as_ref() {
                if let Some(bu) = m.get("baseURL").and_then(|v| v.as_str()) {
                    if same_url_host_port(bu, &clean_gw) {
                        patched = delete_jsonc_path(&patched, &["baseURL"])?;
                        patched = delete_jsonc_path(&patched, &["apiKey"])?;
                    }
                }
            }
            let clean_model = {
                let m = normalize_opencode_model_name(&default_model);
                if m.is_empty() { "auto".into() } else { m }
            };
            let full_model = format!("{OPENCODE_PROVIDER_KEY}/{clean_model}");
            patched = set_jsonc_path(&patched, &Value::String(full_model.clone()), &["model"])?;
            let gw_obj = build_opencode_gateway_provider_object(use_v2, &clean_gw, &bearer, &model_list);
            let snap = load_existing_snapshot_locked("opencode");
            let stashed = |k: &str| {
                snap.as_ref()
                    .and_then(|s| s.field_stash.get(k))
                    .map(|f| f.existed)
                    .unwrap_or(false)
            };
            if !stashed(&format!("provider.{OPENCODE_DIRECT_PROVIDER_KEY}")) {
                patched = delete_jsonc_path(&patched, &["provider", OPENCODE_DIRECT_PROVIDER_KEY])?;
            }
            if !stashed(&format!("providers.{OPENCODE_DIRECT_PROVIDER_KEY}")) {
                patched = delete_jsonc_path(&patched, &["providers", OPENCODE_DIRECT_PROVIDER_KEY])?;
            }
            if !stashed(&format!("{other_c}.{OPENCODE_PROVIDER_KEY}")) {
                patched = delete_jsonc_path(&patched, &[other_c, OPENCODE_PROVIDER_KEY])?;
            }
            patched = delete_jsonc_path(&patched, &["provider", LEGACY_OPENCODE_PROVIDER_KEY])?;
            patched = delete_jsonc_path(&patched, &["providers", LEGACY_OPENCODE_PROVIDER_KEY])?;
            let other_flag = if other_c == "provider" { "has_provider_object" } else { "has_providers_object" };
            if is_json_object_empty(&patched, &[other_c]) && !stashed(other_flag) {
                patched = delete_jsonc_path(&patched, &[other_c])?;
            }
            patched = set_jsonc_path(&patched, &gw_obj, &[target_c, OPENCODE_PROVIDER_KEY])?;
            if is_strict_json {
                let (body, has_bom) = split_utf8_bom(&patched);
                if serde_json::from_slice::<Value>(body).is_err() {
                    patched = prepend_bom_if_needed(&strip_jsonc(body), has_bom);
                }
            }
            write_file_atomic(&p, &patched, 0o600)?;
            let mut fields = BTreeMap::new();
            fields.insert("model".into(), full_model);
            fields.insert("base_url".into(), format!("{clean_gw}/v1"));
            fields.insert("direct_provider".into(), String::new());
            update_snapshot_applied_state("opencode", &contract_key, fields, None, &pre_hash, &patched, BTreeMap::new());
            Ok(())
        }
        "openclaw" => {
            let p = get_openclaw_config_path();
            let mut raw = Vec::new();
            let mut pre_hash = String::new();
            let mut existing = None;
            if p.exists() {
                raw = std::fs::read(&p).map_err(|e| e.to_string())?;
                pre_hash = sha256_hex(&raw);
                existing = Some(parse_jsonc_map(&raw).map_err(|e| {
                    format!(
                        "failed to parse existing {}; aborted write to protect original file: {e}",
                        p.display()
                    )
                })?);
            }
            ensure_snapshot("openclaw", &p, &[])?;
            let mut patched = raw;
            let has_mode = existing
                .as_ref()
                .and_then(|m| m.get("models"))
                .and_then(|v| v.get("mode"))
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            if !has_mode {
                patched = set_jsonc_path(&patched, &Value::String("merge".into()), &["models", "mode"])?;
            }
            let stashed_direct = load_existing_snapshot_locked("openclaw")
                .and_then(|s| s.field_stash.get(&format!("models.providers.{OPENCLAW_DIRECT_PROVIDER_KEY}")).map(|f| f.existed))
                .unwrap_or(false);
            if !stashed_direct {
                patched = delete_jsonc_path(&patched, &["models", "providers", OPENCLAW_DIRECT_PROVIDER_KEY])?;
            }
            let clean_model = {
                let m = normalize_openclaw_model_name(&default_model);
                if m.is_empty() { "auto".into() } else { m }
            };
            let mut seen = HashSet::new();
            let mut models_arr = Vec::new();
            for m in std::iter::once(&clean_model).chain(model_list.iter()) {
                let mn = normalize_openclaw_model_name(m);
                if !mn.is_empty() && seen.insert(mn.clone()) {
                    models_arr.push(build_pi_model_entry(&mn));
                }
            }
            let gw_obj = json!({
                "baseUrl": format!("{clean_gw}/v1"),
                "apiKey": bearer,
                "api": "openai-completions",
                "models": models_arr,
            });
            patched = set_jsonc_path(&patched, &gw_obj, &["models", "providers", OPENCLAW_PROVIDER_KEY])?;
            patched = delete_jsonc_path(&patched, &["models", "providers", LEGACY_OPENCLAW_PROVIDER_KEY])?;
            let full_model = format!("{OPENCLAW_PROVIDER_KEY}/{clean_model}");
            patched = set_jsonc_path(&patched, &Value::String(full_model.clone()), &["agents", "defaults", "model", "primary"])?;
            write_file_atomic(&p, &patched, 0o600)?;
            let mut fields = BTreeMap::new();
            fields.insert("model".into(), full_model);
            fields.insert("base_url".into(), format!("{clean_gw}/v1"));
            fields.insert("direct_provider".into(), String::new());
            update_snapshot_applied_state("openclaw", &contract_key, fields, None, &pre_hash, &patched, BTreeMap::new());
            Ok(())
        }
        "hermes" => {
            let cfg_p = get_hermes_config_path();
            let env_p = get_hermes_env_path();
            let mut raw_cfg = Vec::new();
            let mut pre_hash = String::new();
            if cfg_p.exists() {
                raw_cfg = std::fs::read(&cfg_p).map_err(|e| e.to_string())?;
                pre_hash = sha256_hex(&raw_cfg);
                validate_simple_yaml(&raw_cfg).map_err(|e| {
                    format!(
                        "failed to parse existing {}; aborted write to protect original file: {e}",
                        cfg_p.display()
                    )
                })?;
            }
            let raw_env = std::fs::read(&env_p).unwrap_or_default();
            ensure_snapshot("hermes", &cfg_p, &[env_p.clone()])?;
            let clean_model = {
                let m = normalize_openclaw_model_name(&default_model);
                if m.is_empty() { "auto".into() } else { m }
            };
            let gw_v1 = format!("{clean_gw}/v1");
            let patched_cfg = patch_hermes_model_yaml(
                &raw_cfg,
                &[
                    ("default", &clean_model),
                    ("provider", "custom"),
                    ("base_url", &gw_v1),
                    ("api_mode", "chat_completions"),
                ],
            )?;
            write_file_atomic(&cfg_p, &patched_cfg, 0o600)?;
            let patched_env = patch_dot_env(&raw_env, &[("OPENAI_API_KEY", &bearer)], &[]);
            write_file_atomic(&env_p, &patched_env, 0o600)?;
            let mut extra_hashes = BTreeMap::new();
            extra_hashes.insert(env_p.to_string_lossy().into_owned(), sha256_hex(&patched_env));
            let mut fields = BTreeMap::new();
            fields.insert("model".into(), clean_model);
            fields.insert("base_url".into(), gw_v1);
            fields.insert("direct_provider".into(), String::new());
            fields.insert("api_mode".into(), "chat_completions".into());
            update_snapshot_applied_state("hermes", &contract_key, fields, None, &pre_hash, &patched_cfg, extra_hashes);
            Ok(())
        }
        "pi" => {
            let models_p = get_pi_models_config_path();
            let settings_p = get_pi_settings_config_path();
            let mut raw_models = Vec::new();
            let mut pre_hash = String::new();
            if models_p.exists() {
                raw_models = std::fs::read(&models_p).map_err(|e| e.to_string())?;
                pre_hash = sha256_hex(&raw_models);
                parse_jsonc_map(&raw_models).map_err(|e| {
                    format!(
                        "failed to parse existing {}; aborted write to protect original file: {e}",
                        models_p.display()
                    )
                })?;
            }
            let raw_settings = if settings_p.exists() {
                let b = std::fs::read(&settings_p).map_err(|e| e.to_string())?;
                parse_jsonc_map(&b).map_err(|e| {
                    format!(
                        "failed to parse existing {}; aborted write to protect original file: {e}",
                        settings_p.display()
                    )
                })?;
                b
            } else {
                Vec::new()
            };
            ensure_snapshot("pi", &models_p, &[settings_p.clone()])?;
            let mut patched_models = raw_models;
            let stashed_direct = load_existing_snapshot_locked("pi")
                .and_then(|s| s.field_stash.get(&format!("providers.{PI_DIRECT_PROVIDER_KEY}")).map(|f| f.existed))
                .unwrap_or(false);
            if !stashed_direct {
                patched_models = delete_jsonc_path(&patched_models, &["providers", PI_DIRECT_PROVIDER_KEY])?;
            }
            let clean_model = {
                let m = normalize_pi_model_name(&default_model);
                if m.is_empty() { "auto".into() } else { m }
            };
            let mut seen = HashSet::new();
            let mut pi_models = Vec::new();
            for m in std::iter::once(&clean_model).chain(model_list.iter()) {
                let mn = normalize_pi_model_name(m);
                if !mn.is_empty() && seen.insert(mn.clone()) {
                    pi_models.push(build_pi_model_entry(&mn));
                }
            }
            let gw_obj = json!({
                "baseUrl": format!("{clean_gw}/v1"),
                "apiKey": bearer,
                "api": "openai-completions",
                "models": pi_models,
            });
            patched_models = set_jsonc_path(&patched_models, &gw_obj, &["providers", PI_PROVIDER_KEY])?;
            patched_models = delete_jsonc_path(&patched_models, &["providers", LEGACY_PI_PROVIDER_KEY])?;
            write_file_atomic(&models_p, &patched_models, 0o600)?;

            let mut patched_settings = set_jsonc_path(&raw_settings, &Value::String(PI_PROVIDER_KEY.into()), &["defaultProvider"])?;
            patched_settings = set_jsonc_path(&patched_settings, &Value::String(clean_model.clone()), &["defaultModel"])?;
            write_file_atomic(&settings_p, &patched_settings, 0o600)?;
            let mut extra_hashes = BTreeMap::new();
            extra_hashes.insert(settings_p.to_string_lossy().into_owned(), sha256_hex(&patched_settings));
            let mut fields = BTreeMap::new();
            fields.insert("model".into(), clean_model);
            fields.insert("base_url".into(), format!("{clean_gw}/v1"));
            fields.insert("direct_provider".into(), String::new());
            update_snapshot_applied_state("pi", &contract_key, fields, None, &pre_hash, &patched_models, extra_hashes);
            Ok(())
        }
        "agy" => {
            let p = get_agy_config_path();
            let mut raw = Vec::new();
            let mut pre_hash = String::new();
            if p.exists() {
                raw = std::fs::read(&p).map_err(|e| e.to_string())?;
                pre_hash = sha256_hex(&raw);
                parse_jsonc_map(&raw).map_err(|e| {
                    format!(
                        "failed to parse existing {}; aborted write to protect original file: {e}",
                        p.display()
                    )
                })?;
            }
            ensure_snapshot("agy", &p, &[])?;
            let agy_key = if opts.api_key.trim().is_empty() {
                "gateway-local".to_string()
            } else {
                opts.api_key.trim().to_string()
            };
            let mut patched = raw;
            patched = set_jsonc_path(&patched, &Value::String("gemini".into()), &["modelProvider"])?;
            patched = set_jsonc_path(&patched, &Value::String(agy_key), &["env", "GEMINI_API_KEY"])?;
            patched = set_jsonc_path(&patched, &Value::String(clean_gw.clone()), &["env", "GOOGLE_GEMINI_BASE_URL"])?;
            let spec_model = opts.default_model.trim();
            if !spec_model.is_empty() {
                patched = set_jsonc_path(&patched, &Value::String(spec_model.into()), &["model"])?;
            }
            patched = delete_jsonc_path(&patched, &["baseUrl"])?;
            for rk in [
                "GOOGLE_GENAI_USE_VERTEXAI",
                "GOOGLE_CLOUD_PROJECT",
                "GOOGLE_CLOUD_LOCATION",
                "GOOGLE_APPLICATION_CREDENTIALS",
                "GOOGLE_API_KEY",
                "GEMINI_BASE_URL",
                "GOOGLE_VERTEX_BASE_URL",
            ] {
                patched = delete_jsonc_path(&patched, &["env", rk])?;
            }
            write_file_atomic(&p, &patched, 0o600)?;
            let _ = std::fs::remove_file(active_gcp_creds_file_path("agy"));
            sync_agy_env_script_from_settings(&patched);
            let mut fields = BTreeMap::new();
            fields.insert("auth_mode".into(), "gemini-api-key".into());
            fields.insert("model".into(), spec_model.into());
            fields.insert("base_url".into(), clean_gw);
            fields.insert("direct_provider".into(), String::new());
            update_snapshot_applied_state("agy", &contract_key, fields, None, &pre_hash, &patched, BTreeMap::new());
            Ok(())
        }
        _ => Err(format!("unknown agent: {id}")),
    }
}

pub fn inspect_agent_config(agent_id: &str) -> Result<ConfigOnlyInspect, String> {
    let _guard = lock_agent_mu();
    let id = normalize_agent_id(agent_id);
    if id != "agy" {
        return Err(format!("agent {id} does not use config-only credential inspector"));
    }
    Ok(inspect_agy_state_internal())
}

pub fn save_agent_config_only(agent_id: &str, opts: ConfigOnlyOptions) -> Result<(), String> {
    let _guard = lock_agent_mu();
    let id = normalize_agent_id(agent_id);
    if id != "agy" {
        return Err(format!("agent {id} is not a config-only agent"));
    }
    let cfg_p = get_agy_config_path();
    let mut raw = Vec::new();
    let mut pre_hash = String::new();
    let mut existing = Map::new();
    if cfg_p.exists() {
        raw = std::fs::read(&cfg_p).map_err(|e| e.to_string())?;
        pre_hash = sha256_hex(&raw);
        existing = parse_jsonc_map(&raw).map_err(|e| {
            format!(
                "failed to parse existing {}; aborted write to protect original file: {e}",
                cfg_p.display()
            )
        })?;
    }
    let auth_mode = if opts.auth_mode.trim().is_empty() {
        "gemini-api-key"
    } else {
        opts.auth_mode.trim()
    };
    if !matches!(auth_mode, "gemini-api-key" | "oauth-personal" | "vertex-ai") {
        return Err(format!("unsupported Antigravity CLI (agy) auth mode: {auth_mode}"));
    }
    let existing_env = existing.get("env").and_then(|v| v.as_object());
    let mut api_key = opts.api_key.trim().to_string();
    if api_key.contains('•') || api_key.contains('*') {
        api_key = existing_env
            .map(|e| {
                let k = json_env_string(e, "GEMINI_API_KEY");
                if k.is_empty() { json_env_string(e, "GOOGLE_API_KEY") } else { k }
            })
            .unwrap_or_default();
    }
    if auth_mode == "gemini-api-key" && api_key.is_empty() {
        return Err("a valid official Gemini API key is required for gemini-api-key auth mode".to_string());
    }
    ensure_snapshot("agy", &cfg_p, &[])?;
    let mut patched = raw;
    // Strip any reverse-proxy overrides to protect official accounts.
    patched = delete_jsonc_path(&patched, &["baseUrl"])?;
    for pk in [
        "GOOGLE_GEMINI_BASE_URL",
        "GEMINI_BASE_URL",
        "GOOGLE_VERTEX_BASE_URL",
    ] {
        patched = delete_jsonc_path(&patched, &["env", pk])?;
    }
    match auth_mode {
        "gemini-api-key" => {
            patched = set_jsonc_path(&patched, &Value::String("gemini".into()), &["modelProvider"])?;
            patched = set_jsonc_path(&patched, &Value::String(api_key.clone()), &["env", "GEMINI_API_KEY"])?;
            for rk in [
                "GOOGLE_API_KEY",
                "GOOGLE_CLOUD_PROJECT",
                "GOOGLE_CLOUD_LOCATION",
                "GOOGLE_GENAI_USE_VERTEXAI",
                "GOOGLE_APPLICATION_CREDENTIALS",
            ] {
                patched = delete_jsonc_path(&patched, &["env", rk])?;
            }
        }
        "vertex-ai" => {
            patched = set_jsonc_path(&patched, &Value::String("gemini".into()), &["modelProvider"])?;
            patched = set_jsonc_path(&patched, &Value::String("true".into()), &["env", "GOOGLE_GENAI_USE_VERTEXAI"])?;
            patched = delete_jsonc_path(&patched, &["env", "GEMINI_API_KEY"])?;
            if !api_key.is_empty() {
                patched = set_jsonc_path(&patched, &Value::String(api_key.clone()), &["env", "GOOGLE_API_KEY"])?;
                patched = delete_jsonc_path(&patched, &["env", "GOOGLE_APPLICATION_CREDENTIALS"])?;
            } else {
                patched = delete_jsonc_path(&patched, &["env", "GOOGLE_API_KEY"])?;
            }
            if !opts.google_project.trim().is_empty() {
                patched = set_jsonc_path(&patched, &Value::String(opts.google_project.trim().into()), &["env", "GOOGLE_CLOUD_PROJECT"])?;
            }
            if !opts.google_region.trim().is_empty() {
                patched = set_jsonc_path(&patched, &Value::String(opts.google_region.trim().into()), &["env", "GOOGLE_CLOUD_LOCATION"])?;
            }
        }
        "oauth-personal" => {
            patched = delete_jsonc_path(&patched, &["modelProvider"])?;
            for rk in [
                "GEMINI_API_KEY",
                "GOOGLE_API_KEY",
                "GOOGLE_CLOUD_PROJECT",
                "GOOGLE_CLOUD_LOCATION",
                "GOOGLE_GENAI_USE_VERTEXAI",
                "GOOGLE_APPLICATION_CREDENTIALS",
            ] {
                patched = delete_jsonc_path(&patched, &["env", rk])?;
            }
            if is_json_object_empty(&patched, &["env"]) {
                patched = delete_jsonc_path(&patched, &["env"])?;
            }
        }
        _ => {}
    }
    let model = opts.model.trim();
    if !model.is_empty() {
        patched = set_jsonc_path(&patched, &Value::String(model.into()), &["model"])?;
    } else {
        patched = delete_jsonc_path(&patched, &["model"])?;
    }
    if patched.iter().all(|b| b.is_ascii_whitespace()) {
        patched = b"{}\n".to_vec();
    }
    write_file_atomic(&cfg_p, &patched, 0o600)?;
    if auth_mode != "vertex-ai" || !api_key.is_empty() {
        let _ = std::fs::remove_file(active_gcp_creds_file_path("agy"));
    }
    sync_agy_env_script_from_settings(&patched);
    let mut fields = BTreeMap::new();
    fields.insert("auth_mode".into(), auth_mode.into());
    fields.insert("model".into(), model.into());
    fields.insert("direct_provider".into(), String::new());
    update_snapshot_applied_state("agy", "-", fields, None, &pre_hash, &patched, BTreeMap::new());
    Ok(())
}

pub fn apply_direct_provider(agent_id: &str, mut opts: DirectProviderOptions) -> Result<(), String> {
    let _guard = lock_agent_mu();
    let id = normalize_agent_id(agent_id);
    if !is_supported_agent(&id) {
        return Err(format!("unknown agent: {id}"));
    }
    if opts.provider_name.trim().is_empty() {
        return Err("provider name is required".to_string());
    }
    if !is_direct_compatible(&id, &opts.provider_type) {
        return Err(format!(
            "{} direct mode does not support provider [{}] ({}); use gateway mode instead",
            agent_display_name(&id),
            opts.provider_name,
            opts.provider_type
        ));
    }
    opts.base_url = validate_direct_base_url(&opts.base_url, &opts.gateway_url)?;

    match id.as_str() {
        "codex" => {
            if opts.api_key.trim().is_empty() {
                return Err(format!("selected provider [{}] has no API key configured", opts.provider_name));
            }
            let p = get_codex_config_path();
            let auth_p = p.parent().unwrap_or_else(|| Path::new(".")).join("auth.json");
            let mut raw = Vec::new();
            let mut pre_hash = String::new();
            let mut has_bom = false;
            if p.exists() {
                raw = std::fs::read(&p).map_err(|e| e.to_string())?;
                pre_hash = sha256_hex(&raw);
                let (body, bom) = split_utf8_bom(&raw);
                has_bom = bom;
                validate_toml(&String::from_utf8_lossy(body)).map_err(|e| {
                    format!("failed to parse existing {}; aborted write to protect original file: {e}", p.display())
                })?;
            }
            ensure_snapshot("codex", &p, &[auth_p])?;
            let (body, _) = split_utf8_bom(&raw);
            let mut cleaned = remove_top_level_toml_keys(
                &String::from_utf8_lossy(body),
                &["model_provider", "model_catalog_json", "openai_base_url"],
            );
            for sec in [
                CODEX_PROVIDER_KEY,
                LEGACY_CODEX_PROVIDER_AI_GATEWAY,
                LEGACY_CODEX_PROVIDER,
                CODEX_DIRECT_PROVIDER_KEY,
            ] {
                cleaned = replace_toml_section(&cleaned, &format!("[model_providers.{sec}]"), "");
            }
            let eff_base = normalize_openai_v1_base_url(&opts.base_url, "https://api.openai.com/v1");
            let model_name = if opts.model.trim().is_empty() {
                "gpt-5-codex"
            } else {
                opts.model.trim()
            };
            let mut patched = patch_toml_top_level(
                &cleaned,
                &[
                    ("model", model_name),
                    ("model_provider", CODEX_DIRECT_PROVIDER_KEY),
                ],
            );
            let table = format!(
                "[model_providers.{CODEX_DIRECT_PROVIDER_KEY}]\nname = {}\nbase_url = {}\nwire_api = \"responses\"\nexperimental_bearer_token = {}\n",
                serde_json::to_string(&opts.provider_name).unwrap(),
                serde_json::to_string(&eff_base).unwrap(),
                serde_json::to_string(opts.api_key.trim()).unwrap()
            );
            patched = replace_toml_section(&patched, &format!("[model_providers.{CODEX_DIRECT_PROVIDER_KEY}]"), &table);
            validate_toml(&patched)?;
            let final_bytes = prepend_bom_if_needed(patched.as_bytes(), has_bom);
            write_file_atomic(&p, &final_bytes, 0o600)?;
            let mut fields = BTreeMap::new();
            fields.insert("model".into(), model_name.into());
            fields.insert("model_provider".into(), CODEX_DIRECT_PROVIDER_KEY.into());
            fields.insert("direct_provider".into(), opts.provider_name);
            fields.insert("base_url".into(), eff_base);
            fields.insert("custom_base_url".into(), if opts.custom_base_url { "1" } else { "" }.into());
            fields.insert("provider_base_url".into(), opts.provider_base_url.trim_end_matches('/').into());
            update_snapshot_applied_state("codex", "-", fields, None, &pre_hash, &final_bytes, BTreeMap::new());
            Ok(())
        }
        "claude" => {
            if opts.api_key.trim().is_empty() {
                return Err(format!("selected provider [{}] has no API key configured", opts.provider_name));
            }
            let p = get_claude_config_path();
            let ob_p = get_claude_onboarding_state_path();
            let mut raw = Vec::new();
            let mut pre_hash = String::new();
            if p.exists() {
                raw = std::fs::read(&p).map_err(|e| e.to_string())?;
                pre_hash = sha256_hex(&raw);
                parse_jsonc_map(&raw).map_err(|e| format!("failed to parse existing {}: {e}", p.display()))?;
            }
            ensure_snapshot("claude", &p, &[ob_p.clone()])?;
            let mut patched = raw;
            for &k in CLAUDE_MANAGED_ENV_KEYS {
                patched = delete_jsonc_path(&patched, &["env", k])?;
            }
            let mut eff_base = normalize_anthropic_direct_base_url(&opts.base_url);
            let is_official = eff_base.is_empty()
                || split_url_scheme_host_port_path(&eff_base)
                    .map(|(_, h, _, _)| h == "api.anthropic.com")
                    .unwrap_or(false);
            if is_official {
                eff_base.clear();
                patched = set_jsonc_path(&patched, &Value::String(opts.api_key.trim().into()), &["env", "ANTHROPIC_API_KEY"])?;
            } else {
                patched = set_jsonc_path(&patched, &Value::String(opts.api_key.trim().into()), &["env", "ANTHROPIC_AUTH_TOKEN"])?;
                patched = set_jsonc_path(&patched, &Value::String(eff_base.clone()), &["env", "ANTHROPIC_BASE_URL"])?;
            }
            let model_name = opts.model.trim();
            if !model_name.is_empty() {
                patched = set_jsonc_path(&patched, &Value::String(model_name.into()), &["model"])?;
                for tier in [
                    "ANTHROPIC_SMALL_FAST_MODEL",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
                ] {
                    patched = set_jsonc_path(&patched, &Value::String(model_name.into()), &["env", tier])?;
                }
            } else {
                patched = delete_jsonc_path(&patched, &["model"])?;
            }
            write_file_atomic(&p, &patched, 0o600)?;
            let injected = ensure_claude_onboarding_flag(&ob_p)?;
            let mut fields = BTreeMap::new();
            fields.insert("model".into(), model_name.into());
            fields.insert("direct_provider".into(), opts.provider_name);
            fields.insert("base_url".into(), eff_base);
            update_snapshot_applied_state("claude", "-", fields, Some(injected), &pre_hash, &patched, BTreeMap::new());
            Ok(())
        }
        "opencode" => {
            if opts.api_key.trim().is_empty() {
                return Err(format!("selected provider [{}] has no API key configured", opts.provider_name));
            }
            let p = resolve_opencode_active_target_path();
            let mut raw = Vec::new();
            let mut pre_hash = String::new();
            let mut existing = None;
            if p.exists() {
                raw = std::fs::read(&p).map_err(|e| e.to_string())?;
                pre_hash = sha256_hex(&raw);
                existing = Some(parse_jsonc_map(&raw).map_err(|e| format!("failed to parse existing {}: {e}", p.display()))?);
            }
            ensure_snapshot("opencode", &p, &[])?;
            let use_v2 = should_use_opencode_v2(existing.as_ref());
            let target_c = if use_v2 { "providers" } else { "provider" };
            let eff_base = normalize_openai_v1_base_url(&opts.base_url, "https://api.openai.com/v1");
            let mut models = opts.models.clone();
            if !opts.model.trim().is_empty() && !models.contains(&opts.model) {
                models.insert(0, opts.model.trim().into());
            }
            let direct_obj = build_opencode_direct_provider_object(use_v2, &opts.provider_name, &eff_base, &opts.api_key, &models);
            let mut patched = raw;
            if existing.as_ref().and_then(|m| m.get("$schema")).is_none() {
                patched = set_jsonc_path(&patched, &Value::String(OPENCODE_SCHEMA_URL.into()), &["$schema"])?;
            }
            patched = delete_jsonc_path(&patched, &["provider", OPENCODE_PROVIDER_KEY])?;
            patched = delete_jsonc_path(&patched, &["providers", OPENCODE_PROVIDER_KEY])?;
            patched = set_jsonc_path(&patched, &direct_obj, &[target_c, OPENCODE_DIRECT_PROVIDER_KEY])?;
            let model_name = normalize_opencode_model_name(&opts.model);
            let full_model = if model_name.is_empty() {
                String::new()
            } else {
                format!("{OPENCODE_DIRECT_PROVIDER_KEY}/{model_name}")
            };
            if !full_model.is_empty() {
                patched = set_jsonc_path(&patched, &Value::String(full_model.clone()), &["model"])?;
            }
            write_file_atomic(&p, &patched, 0o600)?;
            let mut fields = BTreeMap::new();
            fields.insert("model".into(), full_model);
            fields.insert("direct_provider".into(), opts.provider_name);
            fields.insert("base_url".into(), eff_base);
            update_snapshot_applied_state("opencode", "-", fields, None, &pre_hash, &patched, BTreeMap::new());
            Ok(())
        }
        "openclaw" => {
            if opts.api_key.trim().is_empty() {
                return Err(format!("selected provider [{}] has no API key configured", opts.provider_name));
            }
            let p = get_openclaw_config_path();
            let mut raw = Vec::new();
            let mut pre_hash = String::new();
            if p.exists() {
                raw = std::fs::read(&p).map_err(|e| e.to_string())?;
                pre_hash = sha256_hex(&raw);
                parse_jsonc_map(&raw).map_err(|e| format!("failed to parse existing {}: {e}", p.display()))?;
            }
            ensure_snapshot("openclaw", &p, &[])?;
            let is_anth = is_anthropic_type(&opts.provider_type);
            let eff_base = if is_anth {
                let b = normalize_anthropic_direct_base_url(&opts.base_url);
                if b.is_empty() { "https://api.anthropic.com".into() } else { b }
            } else {
                normalize_openai_v1_base_url(&opts.base_url, "https://api.openai.com/v1")
            };
            let api_kind = if is_anth { "anthropic-messages" } else { "openai-completions" };
            let mut models_arr = Vec::new();
            let mut seen = HashSet::new();
            for m in std::iter::once(&opts.model).chain(opts.models.iter()) {
                let mn = normalize_openclaw_model_name(m);
                if !mn.is_empty() && seen.insert(mn.clone()) {
                    models_arr.push(build_pi_model_entry(&mn));
                }
            }
            let mut patched = raw;
            patched = delete_jsonc_path(&patched, &["models", "providers", OPENCLAW_PROVIDER_KEY])?;
            patched = set_jsonc_path(
                &patched,
                &json!({
                    "baseUrl": eff_base,
                    "apiKey": opts.api_key.trim(),
                    "api": api_kind,
                    "models": models_arr,
                }),
                &["models", "providers", OPENCLAW_DIRECT_PROVIDER_KEY],
            )?;
            let mn = normalize_openclaw_model_name(&opts.model);
            let full_model = format!("{OPENCLAW_DIRECT_PROVIDER_KEY}/{mn}");
            if !mn.is_empty() {
                patched = set_jsonc_path(&patched, &Value::String(full_model.clone()), &["agents", "defaults", "model", "primary"])?;
            }
            write_file_atomic(&p, &patched, 0o600)?;
            let mut fields = BTreeMap::new();
            fields.insert("model".into(), full_model);
            fields.insert("direct_provider".into(), opts.provider_name);
            fields.insert("base_url".into(), eff_base);
            update_snapshot_applied_state("openclaw", "-", fields, None, &pre_hash, &patched, BTreeMap::new());
            Ok(())
        }
        "hermes" => {
            if opts.api_key.trim().is_empty() {
                return Err(format!("selected provider [{}] has no API key configured", opts.provider_name));
            }
            let cfg_p = get_hermes_config_path();
            let env_p = get_hermes_env_path();
            let mut raw_cfg = Vec::new();
            let mut pre_hash = String::new();
            if cfg_p.exists() {
                raw_cfg = std::fs::read(&cfg_p).map_err(|e| e.to_string())?;
                pre_hash = sha256_hex(&raw_cfg);
                validate_simple_yaml(&raw_cfg)?;
            }
            let raw_env = std::fs::read(&env_p).unwrap_or_default();
            ensure_snapshot("hermes", &cfg_p, &[env_p.clone()])?;
            let is_anth = is_anthropic_type(&opts.provider_type);
            let eff_base = if is_anth {
                let b = normalize_anthropic_direct_base_url(&opts.base_url);
                if b.is_empty() { "https://api.anthropic.com".into() } else { b }
            } else {
                normalize_openai_v1_base_url(&opts.base_url, "https://api.openai.com/v1")
            };
            let (api_mode, env_key) = if is_anth {
                ("anthropic_messages", "ANTHROPIC_API_KEY")
            } else {
                ("chat_completions", "OPENAI_API_KEY")
            };
            let model_name = normalize_openclaw_model_name(&opts.model);
            let patched_cfg = patch_hermes_model_yaml(
                &raw_cfg,
                &[
                    ("default", &model_name),
                    ("provider", "custom"),
                    ("base_url", &eff_base),
                    ("api_mode", api_mode),
                ],
            )?;
            write_file_atomic(&cfg_p, &patched_cfg, 0o600)?;
            let patched_env = patch_dot_env(&raw_env, &[(env_key, opts.api_key.trim())], &[]);
            write_file_atomic(&env_p, &patched_env, 0o600)?;
            let mut fields = BTreeMap::new();
            fields.insert("model".into(), model_name);
            fields.insert("direct_provider".into(), opts.provider_name);
            fields.insert("base_url".into(), eff_base);
            update_snapshot_applied_state("hermes", "-", fields, None, &pre_hash, &patched_cfg, BTreeMap::new());
            Ok(())
        }
        "pi" => {
            if opts.api_key.trim().is_empty() {
                return Err(format!("selected provider [{}] has no API key configured", opts.provider_name));
            }
            let models_p = get_pi_models_config_path();
            let settings_p = get_pi_settings_config_path();
            let mut raw_models = Vec::new();
            let mut pre_hash = String::new();
            if models_p.exists() {
                raw_models = std::fs::read(&models_p).map_err(|e| e.to_string())?;
                pre_hash = sha256_hex(&raw_models);
                parse_jsonc_map(&raw_models)?;
            }
            let raw_settings = std::fs::read(&settings_p).unwrap_or_default();
            if !raw_settings.is_empty() {
                parse_jsonc_map(&raw_settings)?;
            }
            ensure_snapshot("pi", &models_p, &[settings_p.clone()])?;
            let (api_kind, eff_base) = if is_anthropic_type(&opts.provider_type) {
                let b = normalize_anthropic_direct_base_url(&opts.base_url);
                ("anthropic-messages", if b.is_empty() { "https://api.anthropic.com".into() } else { b })
            } else if is_openai_responses_type(&opts.provider_type) {
                ("openai-responses", normalize_openai_v1_base_url(&opts.base_url, "https://api.openai.com/v1"))
            } else {
                ("openai-completions", normalize_openai_v1_base_url(&opts.base_url, "https://api.openai.com/v1"))
            };
            let mut models_arr = Vec::new();
            let mut seen = HashSet::new();
            for m in std::iter::once(&opts.model).chain(opts.models.iter()) {
                let mn = normalize_pi_model_name(m);
                if !mn.is_empty() && seen.insert(mn.clone()) {
                    models_arr.push(build_pi_model_entry(&mn));
                }
            }
            let mut patched_models = delete_jsonc_path(&raw_models, &["providers", PI_PROVIDER_KEY])?;
            patched_models = set_jsonc_path(
                &patched_models,
                &json!({
                    "baseUrl": eff_base,
                    "apiKey": opts.api_key.trim(),
                    "api": api_kind,
                    "models": models_arr,
                }),
                &["providers", PI_DIRECT_PROVIDER_KEY],
            )?;
            write_file_atomic(&models_p, &patched_models, 0o600)?;
            let mn = normalize_pi_model_name(&opts.model);
            let mut patched_settings = set_jsonc_path(&raw_settings, &Value::String(PI_DIRECT_PROVIDER_KEY.into()), &["defaultProvider"])?;
            if !mn.is_empty() {
                patched_settings = set_jsonc_path(&patched_settings, &Value::String(mn.clone()), &["defaultModel"])?;
            }
            write_file_atomic(&settings_p, &patched_settings, 0o600)?;
            let mut fields = BTreeMap::new();
            fields.insert("model".into(), mn);
            fields.insert("direct_provider".into(), opts.provider_name);
            fields.insert("base_url".into(), eff_base);
            update_snapshot_applied_state("pi", "-", fields, None, &pre_hash, &patched_models, BTreeMap::new());
            Ok(())
        }
        "agy" => {
            let p = get_agy_config_path();
            let mut raw = Vec::new();
            let mut pre_hash = String::new();
            if p.exists() {
                raw = std::fs::read(&p).map_err(|e| e.to_string())?;
                pre_hash = sha256_hex(&raw);
                parse_jsonc_map(&raw)?;
            }
            ensure_snapshot("agy", &p, &[])?;
            let mut patched = delete_jsonc_path(&raw, &["baseUrl"])?;
            for lk in ["GEMINI_BASE_URL", "GOOGLE_VERTEX_BASE_URL"] {
                patched = delete_jsonc_path(&patched, &["env", lk])?;
            }
            patched = set_jsonc_path(&patched, &Value::String("gemini".into()), &["modelProvider"])?;
            let mut applied_base = String::new();
            if is_ai_studio_type(&opts.provider_type) {
                if opts.api_key.trim().is_empty() {
                    return Err(format!("selected provider [{}] has no API key configured", opts.provider_name));
                }
                patched = set_jsonc_path(&patched, &Value::String(opts.api_key.trim().into()), &["env", "GEMINI_API_KEY"])?;
                if !opts.base_url.is_empty() && !opts.base_url.eq_ignore_ascii_case("https://generativelanguage.googleapis.com") {
                    patched = set_jsonc_path(&patched, &Value::String(opts.base_url.clone()), &["env", "GOOGLE_GEMINI_BASE_URL"])?;
                    applied_base = opts.base_url.clone();
                } else {
                    patched = delete_jsonc_path(&patched, &["env", "GOOGLE_GEMINI_BASE_URL"])?;
                }
                for rk in ["GOOGLE_API_KEY", "GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_LOCATION", "GOOGLE_APPLICATION_CREDENTIALS", "GOOGLE_GENAI_USE_VERTEXAI"] {
                    patched = delete_jsonc_path(&patched, &["env", rk])?;
                }
                let _ = std::fs::remove_file(active_gcp_creds_file_path("agy"));
            } else {
                patched = delete_jsonc_path(&patched, &["env", "GOOGLE_GEMINI_BASE_URL"])?;
                patched = set_jsonc_path(&patched, &Value::String("true".into()), &["env", "GOOGLE_GENAI_USE_VERTEXAI"])?;
                let loc = if opts.location.trim().is_empty() { "global" } else { opts.location.trim() };
                patched = set_jsonc_path(&patched, &Value::String(loc.into()), &["env", "GOOGLE_CLOUD_LOCATION"])?;
                let mut proj = opts.project_id.trim().to_string();
                if opts.auth_type.trim().eq_ignore_ascii_case("credentials_json") {
                    let parsed: Value = serde_json::from_str(&opts.credentials_json)
                        .map_err(|e| format!("invalid GCP credentials JSON: {e}"))?;
                    if proj.is_empty() {
                        proj = parsed.get("project_id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                    }
                    if proj.is_empty() {
                        return Err(format!("selected GCP provider [{}] is missing Project ID", opts.provider_name));
                    }
                    let creds_p = active_gcp_creds_file_path("agy");
                    write_file_atomic(&creds_p, format!("{}\n", opts.credentials_json.trim()).as_bytes(), 0o600)?;
                    patched = set_jsonc_path(&patched, &Value::String(proj.clone()), &["env", "GOOGLE_CLOUD_PROJECT"])?;
                    patched = set_jsonc_path(&patched, &Value::String(creds_p.to_string_lossy().into_owned()), &["env", "GOOGLE_APPLICATION_CREDENTIALS"])?;
                    patched = delete_jsonc_path(&patched, &["env", "GOOGLE_API_KEY"])?;
                } else {
                    if opts.api_key.trim().is_empty() {
                        return Err(format!("selected provider [{}] has no API key configured", opts.provider_name));
                    }
                    patched = set_jsonc_path(&patched, &Value::String(opts.api_key.trim().into()), &["env", "GOOGLE_API_KEY"])?;
                    if !proj.is_empty() {
                        patched = set_jsonc_path(&patched, &Value::String(proj), &["env", "GOOGLE_CLOUD_PROJECT"])?;
                    }
                    patched = delete_jsonc_path(&patched, &["env", "GOOGLE_APPLICATION_CREDENTIALS"])?;
                    let _ = std::fs::remove_file(active_gcp_creds_file_path("agy"));
                }
                patched = delete_jsonc_path(&patched, &["env", "GEMINI_API_KEY"])?;
            }
            if !opts.model.trim().is_empty() {
                patched = set_jsonc_path(&patched, &Value::String(opts.model.trim().into()), &["model"])?;
            }
            write_file_atomic(&p, &patched, 0o600)?;
            sync_agy_env_script_from_settings(&patched);
            let mut fields = BTreeMap::new();
            fields.insert("model".into(), opts.model.trim().into());
            fields.insert("direct_provider".into(), opts.provider_name);
            fields.insert("base_url".into(), applied_base);
            update_snapshot_applied_state("agy", "-", fields, None, &pre_hash, &patched, BTreeMap::new());
            Ok(())
        }
        _ => Err(format!("unknown agent: {id}")),
    }
}

pub fn restore_agent(agent_id: &str) -> Result<(), String> {
    let _guard = lock_agent_mu();
    let id = normalize_agent_id(agent_id);
    if !is_supported_agent(&id) {
        return Err(format!("unknown agent: {id}"));
    }
    let bak_path = central_backup_path_for(&id);
    let Some(snap) = load_existing_snapshot_locked(&id) else {
        return Err(format!("no backup snapshot found for {id}"));
    };
    restore_file_snapshot(&snap.target)?;
    for extra in &snap.extras {
        let _ = restore_file_snapshot(extra);
    }
    if id == "codex" {
        let _ = std::fs::remove_file(codex_gateway_catalog_path());
        let _ = std::fs::remove_file(legacy_codex_catalog_path());
    }
    if id == "agy" {
        let _ = std::fs::remove_file(active_gcp_creds_file_path("agy"));
        let _ = std::fs::remove_file(active_agy_env_script_path());
    }
    let _ = std::fs::remove_file(bak_path);
    Ok(())
}

pub fn launch_terminal(agent_id: &str) -> Result<(), String> {
    let id = normalize_agent_id(agent_id);
    // Strict allowlist check — never interpolate untrusted input into launcher scripts.
    let cli_name = match id.as_str() {
        "codex" => "codex",
        "claude" => "claude",
        "opencode" => "opencode",
        "agy" => "agy",
        "openclaw" => "openclaw",
        "hermes" => "hermes",
        "pi" => "pi",
        _ => return Err(format!("unknown agent ID: {id}")),
    };
    let cli_path = find_cli(cli_name)
        .ok_or_else(|| format!("{cli_name} command not found in PATH; verify the CLI is installed"))?;
    let mut path_parts = vec!["/opt/homebrew/bin".to_string(), "/usr/local/bin".to_string()];
    if let Some(dir) = Path::new(&cli_path).parent() {
        let d = dir.to_string_lossy().into_owned();
        if !d.is_empty() && !path_parts.contains(&d) {
            path_parts.insert(0, d);
        }
    }
    let extra_path = path_parts.join(":");
    let agy_source = if id == "agy" {
        let script = active_agy_env_script_path();
        if script.exists() {
            let qs = posix_single_quote(&script.to_string_lossy());
            format!("if [ -f {qs} ]; then . {qs}; fi; ")
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    let launcher_cmd = format!(
        "export PATH={}:\"$PATH\"; {}exec {}",
        posix_single_quote(&extra_path),
        agy_source,
        posix_single_quote(&cli_path)
    );

    #[cfg(target_os = "macos")]
    {
        let wrapped = format!("sh -c {}", posix_single_quote(&launcher_cmd));
        let escaped_wrapped = wrapped.replace('\\', "\\\\").replace('"', "\\\"");
        let apple_script = format!(
            "set launcher_script to \"{escaped_wrapped}\"\n\
             set was_running to application \"Terminal\" is running\n\
             tell application \"Terminal\"\n\
                 if was_running then\n\
                     activate\n\
                     do script launcher_script\n\
                 else\n\
                     launch\n\
                     do script launcher_script\n\
                     activate\n\
                 end if\n\
             end tell"
        );
        let mut child = Command::new("osascript")
            .args(["-e", &apple_script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        return Ok(());
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for term in [
            "x-terminal-emulator",
            "gnome-terminal",
            "konsole",
            "xfce4-terminal",
            "alacritty",
            "kitty",
            "wezterm",
            "tilix",
            "xterm",
        ] {
            if find_cli(term).is_some() {
                let mut cmd = Command::new(term);
                match term {
                    "gnome-terminal" => {
                        cmd.args(["--", "sh", "-c", &launcher_cmd]);
                    }
                    "wezterm" => {
                        cmd.args(["start", "--", "sh", "-c", &launcher_cmd]);
                    }
                    "xfce4-terminal" => {
                        cmd.args(["-x", "sh", "-c", &launcher_cmd]);
                    }
                    "kitty" => {
                        cmd.args(["sh", "-c", &launcher_cmd]);
                    }
                    _ => {
                        cmd.args(["-e", "sh", "-c", &launcher_cmd]);
                    }
                }
                let mut child = cmd
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| e.to_string())?;
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                return Ok(());
            }
        }
        return Err("no supported terminal emulator found".to_string());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = launcher_cmd;
        let dir = agent_managed_creds_dir();
        let script_path = dir.join(format!("launch_{cli_name}.cmd"));
        let mut script = String::from("@echo off\r\n");
        if let Some(parent) = Path::new(&cli_path).parent() {
            let p = parent.to_string_lossy().replace('%', "%%");
            script.push_str(&format!("set \"PATH={p};%PATH%\"\r\n"));
        }
        let escaped_cli = cli_path.replace('%', "%%").replace('"', "\"\"");
        script.push_str(&format!("call \"{escaped_cli}\"\r\n"));
        std::fs::write(&script_path, script.as_bytes()).map_err(|e| e.to_string())?;
        let mut child = Command::new("cmd.exe")
            .args(["/C", "start", "", "cmd.exe", "/K"])
            .arg(&script_path)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        return Ok(());
    }
}

// ---------------------------------------------------------------------------
// MCP Status / Apply / Remove
// ---------------------------------------------------------------------------

fn mcp_agent_detected(id: &str) -> bool {
    let Some(p) = mcp_config_path_for(id) else {
        return false;
    };
    if p.exists() {
        return true;
    }
    let dir = if id == "claude" {
        get_claude_config_path()
            .parent()
            .map(|d| d.to_path_buf())
            .unwrap_or_default()
    } else {
        p.parent().map(|d| d.to_path_buf()).unwrap_or_default()
    };
    dir.is_dir()
}

fn inspect_agent_mcp(id: &str, raw: &[u8]) -> (bool, String) {
    let (body, _) = split_utf8_bom(raw);
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return (false, String::new());
    }
    match id {
        "codex" => {
            let text = String::from_utf8_lossy(body);
            let Ok(toml::Value::Table(tbl)) = toml::from_str::<toml::Value>(&text) else {
                return (false, String::new());
            };
            if let Some(entry) = tbl
                .get("mcp_servers")
                .and_then(|v| v.get(LAPWING_MCP_SERVER_NAME))
                .and_then(|v| v.as_table())
            {
                let u = entry.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
                return (true, u.to_string());
            }
            (false, String::new())
        }
        "hermes" => inspect_hermes_mcp(body),
        "opencode" | "openclaw" | "claude" | "agy" | "pi" => {
            let Ok(m) = parse_jsonc_map(body) else {
                return (false, String::new());
            };
            let entry = match id {
                "opencode" => m.get("mcp").and_then(|v| v.get(LAPWING_MCP_SERVER_NAME)),
                "openclaw" => m
                    .get("mcp")
                    .and_then(|v| v.get("servers"))
                    .and_then(|v| v.get(LAPWING_MCP_SERVER_NAME)),
                _ => m.get("mcpServers").and_then(|v| v.get(LAPWING_MCP_SERVER_NAME)),
            };
            if let Some(obj) = entry.and_then(|v| v.as_object()) {
                let u = obj
                    .get("url")
                    .or_else(|| obj.get("serverUrl"))
                    .or_else(|| obj.get("httpUrl"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                return (true, u.to_string());
            }
            (false, String::new())
        }
        _ => (false, String::new()),
    }
}

pub fn list_mcp_statuses() -> Vec<MCPAgentStatus> {
    let _guard = lock_agent_mu();
    let mut out = Vec::with_capacity(SUPPORTED_AGENTS.len());
    for &id in SUPPORTED_AGENTS {
        let cfg_p = mcp_config_path_for(id).unwrap_or_default();
        let mut st = MCPAgentStatus {
            id: id.to_string(),
            name: mcp_agent_display_name(id),
            config_path: cfg_p.to_string_lossy().into_owned(),
            supported: true,
            detected: mcp_agent_detected(id),
            ..Default::default()
        };
        if let Ok(raw) = std::fs::read(&cfg_p) {
            let (configured, url) = inspect_agent_mcp(id, &raw);
            st.configured = configured;
            st.url = url;
        }
        out.push(st);
    }
    out
}

pub fn apply_agent_mcp(agent_id: &str, mcp_url: &str, api_key: &str) -> Result<(), String> {
    let id = normalize_agent_id(agent_id);
    if !is_supported_agent(&id) {
        return Err(format!("automatic MCP setup is not supported for agent {agent_id:?}"));
    }
    let trimmed_url = mcp_url.trim();
    if trimmed_url.is_empty()
        || (!trimmed_url.starts_with("http://") && !trimmed_url.starts_with("https://"))
    {
        return Err("MCP URL must be a valid http:// or https:// endpoint".to_string());
    }
    let key = api_key.trim();

    let _guard = lock_agent_mu();
    let target = resolve_writable_target_path(&mcp_config_path_for(&id).unwrap());
    let mut existed = false;
    let mut has_bom = false;
    let mut raw = Vec::new();
    if let Ok(data) = std::fs::read(&target) {
        existed = true;
        let (b, bom) = split_utf8_bom(&data);
        has_bom = bom;
        raw = b.to_vec();
    }

    let updated = match id.as_str() {
        "codex" => {
            let text = String::from_utf8_lossy(&raw);
            if existed && !text.trim().is_empty() {
                validate_toml(&text)
                    .map_err(|e| format!("refusing to modify malformed Codex config.toml: {e}"))?;
            }
            let mut cleaned = replace_toml_section(&text, &format!("[mcp_servers.{LAPWING_MCP_SERVER_NAME}]"), "");
            let mut sec = format!(
                "[mcp_servers.{LAPWING_MCP_SERVER_NAME}]\nurl = {}\n",
                serde_json::to_string(trimmed_url).unwrap()
            );
            if !key.is_empty() {
                sec.push_str(&format!(
                    "\n[mcp_servers.{LAPWING_MCP_SERVER_NAME}.http_headers]\nAuthorization = {}\n",
                    serde_json::to_string(&format!("Bearer {key}")).unwrap()
                ));
            }
            cleaned = replace_toml_section(&cleaned, &format!("[mcp_servers.{LAPWING_MCP_SERVER_NAME}]"), &sec);
            validate_toml(&cleaned)
                .map_err(|e| format!("aborted Codex MCP patch due to invalid TOML: {e}"))?;
            cleaned.into_bytes()
        }
        "hermes" => patch_hermes_mcp_yaml(&raw, trimmed_url, key)?,
        _ => {
            let mut entry = match id.as_str() {
                "claude" => json!({ "type": "http", "url": trimmed_url }),
                "opencode" => json!({ "type": "remote", "url": trimmed_url, "enabled": true }),
                "agy" => json!({ "serverUrl": trimmed_url }),
                "openclaw" => json!({ "url": trimmed_url, "transport": "streamable-http" }),
                _ => json!({ "url": trimmed_url }),
            };
            if !key.is_empty() {
                entry["headers"] = json!({ "Authorization": format!("Bearer {key}") });
            }
            let base = if !existed || raw.iter().all(|b| b.is_ascii_whitespace()) {
                b"{}\n".to_vec()
            } else {
                parse_jsonc_map(&raw)
                    .map_err(|e| format!("refusing to modify malformed JSON/JSONC config: {e}"))?;
                raw.clone()
            };
            let path: &[&str] = match id.as_str() {
                "opencode" => &["mcp", LAPWING_MCP_SERVER_NAME],
                "openclaw" => &["mcp", "servers", LAPWING_MCP_SERVER_NAME],
                _ => &["mcpServers", LAPWING_MCP_SERVER_NAME],
            };
            set_jsonc_path(&base, &entry, path)?
        }
    };

    if existed {
        archive_mcp_config_first_write(&id, &raw, has_bom)
            .map_err(|e| format!("failed to archive original {id} MCP config before write: {e}"))?;
    }
    let final_bytes = prepend_bom_if_needed(&updated, has_bom);
    write_file_atomic(&target, &final_bytes, 0o600)
}

pub fn remove_agent_mcp(agent_id: &str) -> Result<(), String> {
    let id = normalize_agent_id(agent_id);
    if !is_supported_agent(&id) {
        return Err(format!("automatic MCP setup is not supported for agent {agent_id:?}"));
    }
    let _guard = lock_agent_mu();
    let target = resolve_writable_target_path(&mcp_config_path_for(&id).unwrap());
    let data = match std::fs::read(&target) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let (raw, has_bom) = split_utf8_bom(&data);
    if raw.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(());
    }

    let updated = match id.as_str() {
        "codex" => {
            let text = String::from_utf8_lossy(raw);
            validate_toml(&text)
                .map_err(|e| format!("refusing to modify malformed Codex TOML: {e}"))?;
            let cleaned = replace_toml_section(&text, &format!("[mcp_servers.{LAPWING_MCP_SERVER_NAME}]"), "");
            validate_toml(&cleaned)
                .map_err(|e| format!("aborted MCP removal due to invalid resulting TOML: {e}"))?;
            cleaned.into_bytes()
        }
        "hermes" => remove_hermes_mcp_yaml(raw, LAPWING_MCP_SERVER_NAME)?,
        _ => {
            parse_jsonc_map(raw)
                .map_err(|e| format!("refusing to modify malformed JSON/JSONC config: {e}"))?;
            let parent_path: &[&str] = match id.as_str() {
                "opencode" => &["mcp"],
                "openclaw" => &["mcp", "servers"],
                _ => &["mcpServers"],
            };
            let mut full = parent_path.to_vec();
            full.push(LAPWING_MCP_SERVER_NAME);
            let mut cur = delete_jsonc_path(raw, &full)?;
            for depth in (1..=parent_path.len()).rev() {
                let p = &parent_path[..depth];
                if is_json_object_empty(&cur, p) {
                    if let Ok(cleaned) = delete_jsonc_path(&cur, p) {
                        cur = cleaned;
                    }
                } else {
                    break;
                }
            }
            cur
        }
    };

    archive_mcp_config_first_write(&id, raw, has_bom)
        .map_err(|e| format!("failed to archive original {id} MCP config before removal: {e}"))?;
    let final_bytes = prepend_bom_if_needed(&updated, has_bom);
    write_file_atomic(&target, &final_bytes, 0o600)
}

// ---------------------------------------------------------------------------
// Catalog Model Helpers for ApiState
// ---------------------------------------------------------------------------

fn gateway_url_for_state(state: &ApiState) -> String {
    format!("http://127.0.0.1:{}", state.port_str())
}

fn canonical_mcp_endpoint(state: &ApiState) -> String {
    format!("http://127.0.0.1:{}/mcp", state.port_str())
}

fn collect_available_model_names(state: &ApiState) -> Vec<String> {
    let snap = state.snapshot();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in snap.providers() {
        let pname = snap.provider_name(p);
        if !snap.is_provider_active(pname) || !snap.provider_has_required_credentials(p) {
            continue;
        }
        for m in &snap.models()[p.model_range.clone()] {
            if m.is_serving_disabled() {
                continue;
            }
            let id = snap.model_id(m);
            if !id.is_empty() && seen.insert(id.to_string()) {
                out.push(id.to_string());
            }
        }
    }
    out
}

fn collect_provider_available_models(p: &device_config::ProviderFull) -> Vec<String> {
    let mut out = Vec::new();
    for m in &p.models {
        let id = m.trim();
        if id.is_empty() {
            continue;
        }
        if let Some(st) = p.model_status.as_ref().and_then(|ms| ms.get(id)) {
            if st.is_serving_disabled() {
                continue;
            }
        }
        out.push(id.to_string());
    }
    if out.is_empty() {
        out = p.models.iter().map(|m| m.trim().to_string()).filter(|m| !m.is_empty()).collect();
    }
    out
}

// ---------------------------------------------------------------------------
// Axum HTTP Handlers
// ---------------------------------------------------------------------------

pub async fn api_agents(State(state): State<ApiState>, method: Method) -> Response {
    if method != Method::GET {
        return json_error(405, "Method Not Allowed");
    }
    let gw_url = gateway_url_for_state(&state);
    let agents = tokio::task::spawn_blocking(move || list_agents(&gw_url))
        .await
        .unwrap_or_default();
    Json(json!({ "agents": agents })).into_response()
}

#[derive(Deserialize)]
struct AgentApplyRequest {
    #[serde(default)]
    agent: String,
    #[serde(default)]
    model: String,
}

pub async fn api_agent_apply(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    let req: AgentApplyRequest = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_error(400, &format!("Invalid JSON: {e}")),
    };
    let dev = state.device();
    let model = if req.model.is_empty() {
        dev.default_model
    } else {
        req.model
    };
    let agent = req.agent;
    let opts = ApplyOptions {
        gateway_url: gateway_url_for_state(&state),
        default_model: model.clone(),
        api_key: state.master_key(),
        models: collect_available_model_names(&state),
    };
    let agent_c = agent.clone();
    let res = tokio::task::spawn_blocking(move || apply_agent_with_options(&agent_c, opts))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(()) => Json(json!({
            "success": true,
            "message": format!("Configured {agent} to use local gateway (model: {model})"),
        }))
        .into_response(),
        Err(e) => json_error(500, &e),
    }
}

#[derive(Deserialize)]
struct AgentApplyProviderRequest {
    #[serde(default)]
    agent: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    clear_base_url: bool,
}

pub async fn api_agent_apply_provider(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    let req: AgentApplyProviderRequest = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_error(400, &format!("Invalid JSON: {e}")),
    };
    let snap = state.snapshot();
    let providers = device_config::snapshot_to_full_providers(&snap);
    let wanted = req.provider.trim();
    let Some(src) = providers
        .into_iter()
        .find(|p| p.name.eq_ignore_ascii_case(wanted))
    else {
        return json_error(404, &format!("Provider not found: {}", req.provider));
    };
    if !snap.is_provider_active(&src.name) {
        return json_error(400, &format!("Provider is disabled: {}", src.name));
    }
    if !src.has_required_credentials() {
        return json_error(
            400,
            &format!("Provider is missing required credentials: {}", src.name),
        );
    }
    let avail_models = collect_provider_available_models(&src);
    let model_name = {
        let t = req.model.trim();
        if !t.is_empty() {
            t.to_string()
        } else {
            avail_models.first().cloned().unwrap_or_default()
        }
    };
    let mut custom_base_url = false;
    let mut effective_base_url = src.base_url.clone();
    if req.clear_base_url {
        effective_base_url.clear();
        custom_base_url = !src.base_url.trim().is_empty();
    } else if !req.base_url.trim().is_empty() {
        effective_base_url = req.base_url.trim().to_string();
        custom_base_url = !effective_base_url
            .trim_end_matches('/')
            .eq_ignore_ascii_case(src.base_url.trim().trim_end_matches('/'));
    }
    let prov_name = src.name.clone();
    let agent = req.agent;
    let opts = DirectProviderOptions {
        provider_name: src.name.clone(),
        provider_type: src.provider_type.clone(),
        auth_type: src.effective_auth_type().to_string(),
        api_key: src.api_key.clone(),
        credentials_json: src.credentials_json.clone(),
        base_url: effective_base_url.clone(),
        custom_base_url,
        provider_base_url: src.base_url.clone(),
        gateway_url: gateway_url_for_state(&state),
        project_id: src.project_id.clone(),
        location: src.location.clone(),
        model: model_name.clone(),
        models: avail_models,
    };
    let agent_c = agent.clone();
    let res = tokio::task::spawn_blocking(move || apply_direct_provider(&agent_c, opts))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(()) => Json(json!({
            "success": true,
            "active_provider": prov_name,
            "active_model": model_name,
            "active_base_url": effective_base_url,
            "message": format!("Configured {agent} to connect directly to provider {prov_name:?} (bypassing local gateway)"),
        }))
        .into_response(),
        Err(e) => json_error(400, &e),
    }
}

#[derive(Deserialize)]
struct AgentConfigOnlyRequest {
    #[serde(default)]
    agent: String,
    #[serde(default)]
    auth_mode: String,
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    clear_api_key: bool,
    #[serde(default)]
    model: String,
    #[serde(default)]
    google_project: String,
    #[serde(default)]
    google_region: String,
    #[serde(default)]
    vertex_project: String,
    #[serde(default)]
    vertex_region: String,
}

pub async fn api_agent_config_only(
    method: Method,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    match method {
        Method::GET => {
            let ag_id = q
                .get("agent")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "agy".to_string());
            let res = tokio::task::spawn_blocking(move || inspect_agent_config(&ag_id))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            match res {
                Ok(info) => with_no_store(Json(info).into_response()),
                Err(e) => with_no_store(json_error(400, &e)),
            }
        }
        Method::POST => {
            let req: AgentConfigOnlyRequest = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => return with_no_store(json_error(400, &format!("Invalid JSON: {e}"))),
            };
            let agent = if req.agent.is_empty() {
                "agy".to_string()
            } else {
                req.agent
            };
            let proj = if !req.google_project.is_empty() {
                req.google_project
            } else {
                req.vertex_project
            };
            let reg = if !req.google_region.is_empty() {
                req.google_region
            } else {
                req.vertex_region
            };
            let api_key = if req.clear_api_key {
                String::new()
            } else {
                req.api_key
            };
            let opts = ConfigOnlyOptions {
                auth_mode: req.auth_mode,
                api_key,
                model: req.model,
                google_project: proj,
                google_region: reg,
            };
            let res = tokio::task::spawn_blocking(move || save_agent_config_only(&agent, opts))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            match res {
                Ok(()) => with_no_store(
                    Json(json!({
                        "success": true,
                        "message": "Official direct credentials and config saved (no local proxy configured)",
                    }))
                    .into_response(),
                ),
                Err(e) => with_no_store(json_error(400, &e)),
            }
        }
        _ => with_no_store(json_error(405, "Method Not Allowed")),
    }
}

#[derive(Deserialize)]
struct AgentIdBody {
    #[serde(default)]
    agent: String,
}

pub async fn api_agent_restore(method: Method, body: Bytes) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    let req: AgentIdBody = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_error(400, &format!("Invalid JSON: {e}")),
    };
    let agent = req.agent;
    let agent_c = agent.clone();
    let res = tokio::task::spawn_blocking(move || restore_agent(&agent_c))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(()) => Json(json!({
            "success": true,
            "message": format!("Restored original local configuration for {agent}"),
        }))
        .into_response(),
        Err(e) => json_error(500, &e),
    }
}

pub async fn api_agent_test(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    let req: AgentIdBody = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_error(400, &format!("Invalid JSON: {e}")),
    };
    let id = normalize_agent_id(&req.agent);
    let gw_url = gateway_url_for_state(&state);
    let gw_key = state.master_key();
    let paused = state.paused.load(Ordering::SeqCst);

    // Phase 1: inspect disk config under AGENT_MU (blocking).
    let (cfg_path, cfg_bytes, direct_prov, expected_direct_base, agy_inspect) = {
        let _guard = lock_agent_mu();
        if id == "agy" {
            let insp = inspect_agy_state_internal();
            let raw = std::fs::read(&insp.config_path).unwrap_or_default();
            let dp = active_direct_provider_from_snapshot_locked("agy");
            let eb = active_base_url_from_snapshot_locked("agy");
            (PathBuf::from(&insp.config_path), raw, dp, eb, Some(insp))
        } else {
            let p = match id.as_str() {
                "codex" => get_codex_config_path(),
                "claude" => get_claude_config_path(),
                "opencode" => resolve_opencode_active_target_path(),
                "openclaw" => get_openclaw_config_path(),
                "hermes" => get_hermes_config_path(),
                "pi" => get_pi_models_config_path(),
                _ => {
                    return Json(json!({
                        "success": false,
                        "message": format!("unknown agent: {id}"),
                    }))
                    .into_response();
                }
            };
            let raw = std::fs::read(&p).unwrap_or_default();
            let dp = active_direct_provider_from_snapshot_locked(&id);
            let eb = active_base_url_from_snapshot_locked(&id);
            (p, raw, dp, eb, None)
        }
    };

    if id == "agy" && (cfg_bytes.is_empty() || !is_agent_pointed_at_gateway("agy", &cfg_bytes, &gw_url)) {
        if !cfg_bytes.is_empty() && parse_jsonc_map(&cfg_bytes).is_err() {
            return Json(json!({
                "success": false,
                "message": "settings.json syntax error",
            }))
            .into_response();
        }
        let insp = agy_inspect.unwrap();
        let cli_msg = find_cli("agy")
            .map(|p| format!("CLI ready ({p})"))
            .unwrap_or_else(|| "agy command not found in PATH".to_string());
        if insp.auth_mode.is_empty() || !is_agy_auth_ready(&insp) {
            return Json(json!({
                "success": false,
                "message": "credentials for the current auth mode are not configured; complete credential settings or connect via local gateway",
            }))
            .into_response();
        }
        if !direct_prov.is_empty()
            && is_agent_pointed_at_direct_provider("agy", &cfg_bytes, &gw_url, &expected_direct_base)
        {
            let endpoint = {
                let live = extract_live_agent_base_url("agy", &cfg_bytes);
                if live.is_empty() {
                    "Google official default endpoint".to_string()
                } else {
                    live
                }
            };
            let m = if insp.model.is_empty() { "default" } else { &insp.model };
            return Json(json!({
                "success": true,
                "message": format!("Direct config valid (bypasses local gateway) · Provider: {direct_prov} · Model: {m} · Endpoint: {endpoint} · {cli_msg}"),
            }))
            .into_response();
        }
        let mut mode_desc = match insp.auth_mode.as_str() {
            "gemini-api-key" if !insp.masked_api_key.is_empty() => {
                format!("API Key ({})", insp.masked_api_key)
            }
            "oauth-personal" => "Google Account (OAuth)".to_string(),
            "vertex-ai" => "Google Cloud Vertex AI".to_string(),
            other => other.to_string(),
        };
        let custom_base = extract_live_agent_base_url("agy", &cfg_bytes);
        if !custom_base.is_empty() {
            mode_desc = format!("{mode_desc} · Endpoint: {custom_base}");
        }
        return Json(json!({
            "success": true,
            "message": format!("Config verified · Auth: {mode_desc} · {cli_msg}"),
        }))
        .into_response();
    }

    if !cfg_path.exists() {
        return Json(json!({
            "success": false,
            "message": format!("config file not created yet: {}; apply configuration first", cfg_path.display()),
        }))
        .into_response();
    }
    if !is_agent_pointed_at_gateway(&id, &cfg_bytes, &gw_url) {
        if !direct_prov.is_empty()
            && is_agent_pointed_at_direct_provider(&id, &cfg_bytes, &gw_url, &expected_direct_base)
        {
            let cli_msg = find_cli(&id)
                .map(|p| format!("CLI ready ({p})"))
                .unwrap_or_else(|| format!("{id} command not found in PATH"));
            let endpoint = extract_live_agent_base_url(&id, &cfg_bytes);
            let ep_msg = if endpoint.is_empty() {
                "official endpoint".to_string()
            } else {
                endpoint
            };
            return Json(json!({
                "success": true,
                "message": format!("Direct config valid (bypasses local gateway) · Provider: {direct_prov} · Endpoint: {ep_msg} · {cli_msg}"),
            }))
            .into_response();
        }
        return Json(json!({
            "success": false,
            "message": "config does not point to the current local gateway address; re-apply configuration",
        }))
        .into_response();
    }

    if paused {
        return Json(json!({
            "success": false,
            "message": "local gateway is paused (external requests return 503); resume it from the overview page",
        }))
        .into_response();
    }

    let token = extract_configured_agent_token(&id, &cfg_bytes);
    if token.is_empty() && !gw_key.trim().is_empty() {
        return Json(json!({
            "success": false,
            "message": "agent config is missing the gateway API key (auth is enabled); re-apply configuration to sync the key",
        }))
        .into_response();
    }

    let expected_model = match id.as_str() {
        "codex" => extract_top_level_toml_string(&String::from_utf8_lossy(&cfg_bytes), "model"),
        "claude" => parse_jsonc_map(&cfg_bytes)
            .map(|m| extract_claude_active_model(&m))
            .unwrap_or_default(),
        "opencode" => parse_jsonc_map(&cfg_bytes)
            .map(|m| normalize_opencode_model_name(&extract_opencode_model_string(&m)))
            .unwrap_or_default(),
        "openclaw" => parse_jsonc_map(&cfg_bytes)
            .map(|m| normalize_openclaw_model_name(&extract_openclaw_primary_model(&m)))
            .unwrap_or_default(),
        "hermes" => parse_hermes_model_yaml(&cfg_bytes)
            .map(|p| p.default_model)
            .unwrap_or_default(),
        "pi" => normalize_pi_model_name(&read_pi_settings_provider_and_model(&get_pi_settings_config_path()).1),
        "agy" => parse_jsonc_map(&cfg_bytes)
            .ok()
            .and_then(|m| m.get("model").and_then(|v| v.as_str()).map(|s| s.trim().to_string()))
            .unwrap_or_default(),
        _ => String::new(),
    };

    // Probe local gateway /v1/models with the agent's configured token.
    let mut req_b = state
        .upstream_client
        .get(format!("{gw_url}/v1/models"))
        .timeout(Duration::from_secs(3));
    if !token.is_empty() {
        req_b = req_b.header("Authorization", format!("Bearer {token}"));
    }
    let resp = match req_b.send().await {
        Ok(r) => r,
        Err(_) => {
            return Json(json!({
                "success": false,
                "message": format!("unable to connect to local gateway ({gw_url}): check that the gateway is running"),
            }))
            .into_response();
        }
    };
    let status = resp.status();
    if status.as_u16() == 401 {
        return Json(json!({
            "success": false,
            "message": "agent gateway key does not match the active gateway API key (HTTP 401); re-apply configuration to sync",
        }))
        .into_response();
    }
    if !status.is_success() {
        return Json(json!({
            "success": false,
            "message": format!("gateway returned unexpected HTTP status: {}", status.as_u16()),
        }))
        .into_response();
    }

    let body_json: Value = resp.json().await.unwrap_or(Value::Null);
    let mut model_route_msg = "gateway model pool ready".to_string();
    if !expected_model.is_empty() && expected_model != "auto" {
        let mut found = false;
        let mut providers = Vec::new();
        if let Some(arr) = body_json.get("data").and_then(|v| v.as_array()) {
            for item in arr {
                if item.get("id").and_then(|v| v.as_str()) == Some(expected_model.as_str()) {
                    found = true;
                    if let Some(ps) = item.get("providers").and_then(|v| v.as_array()) {
                        for p in ps {
                            if let Some(s) = p.as_str() {
                                providers.push(s.to_string());
                            }
                        }
                    }
                    break;
                }
            }
        }
        model_route_msg = if found {
            if !providers.is_empty() {
                format!("model {expected_model} served by {}", providers.join(","))
            } else {
                format!("model {expected_model} ready")
            }
        } else {
            format!("note: model {expected_model} will use default gateway routing")
        };
    } else if expected_model == "auto" {
        model_route_msg = "auto dynamic routing ready".to_string();
    }

    let cli_msg = find_cli(&id)
        .map(|p| format!("CLI ready ({p})"))
        .unwrap_or_else(|| format!("{id} command not found in PATH"));

    Json(json!({
        "success": true,
        "message": format!("Config active · Gateway reachable · {model_route_msg} · {cli_msg}"),
    }))
    .into_response()
}

pub async fn api_agent_launch_terminal(method: Method, body: Bytes) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    let req: AgentIdBody = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_error(400, &format!("Invalid JSON: {e}")),
    };
    let agent = req.agent;
    let res = tokio::task::spawn_blocking(move || launch_terminal(&agent))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(()) => Json(json!({ "success": true })).into_response(),
        Err(e) => json_error(500, &e),
    }
}

pub async fn api_agents_mcp_status(State(state): State<ApiState>, method: Method) -> Response {
    if method != Method::GET {
        return json_error(405, "Method Not Allowed");
    }
    let endpoint = canonical_mcp_endpoint(&state);
    let has_api_key = !state.master_key().trim().is_empty();
    let agents = tokio::task::spawn_blocking(list_mcp_statuses)
        .await
        .unwrap_or_default();
    Json(json!({
        "endpoint": endpoint,
        "has_api_key": has_api_key,
        "tools": [],
        "agents": agents,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct MCPAgentRequest {
    #[serde(default)]
    agent_id: String,
}

pub async fn api_agents_mcp_apply(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    if body.len() > MAX_MCP_BODY_BYTES {
        return json_error(400, "Request body too large");
    }
    let req: MCPAgentRequest = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_error(400, &format!("Invalid JSON: {e}")),
    };
    let endpoint = canonical_mcp_endpoint(&state);
    let api_key = state.master_key();
    let agent_id = req.agent_id;
    let agent_id_c = agent_id.clone();
    let endpoint_c = endpoint.clone();
    let res = tokio::task::spawn_blocking(move || {
        apply_agent_mcp(&agent_id_c, &endpoint_c, &api_key)?;
        Ok::<Vec<MCPAgentStatus>, String>(list_mcp_statuses())
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(agents) => Json(json!({
            "ok": true,
            "agent_id": agent_id,
            "endpoint": endpoint,
            "agents": agents,
        }))
        .into_response(),
        Err(e) => json_error(400, &e),
    }
}

pub async fn api_agents_mcp_remove(method: Method, body: Bytes) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    if body.len() > MAX_MCP_BODY_BYTES {
        return json_error(400, "Request body too large");
    }
    let req: MCPAgentRequest = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_error(400, &format!("Invalid JSON: {e}")),
    };
    let agent_id = req.agent_id;
    let agent_id_c = agent_id.clone();
    let res = tokio::task::spawn_blocking(move || {
        remove_agent_mcp(&agent_id_c)?;
        Ok::<Vec<MCPAgentStatus>, String>(list_mcp_statuses())
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(agents) => Json(json!({
            "ok": true,
            "agent_id": agent_id,
            "agents": agents,
        }))
        .into_response(),
        Err(e) => json_error(400, &e),
    }
}

// ---------------------------------------------------------------------------
// Unit Tests (fully isolated with temp dirs & env guards)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(test)]
    struct IsolatedEnv {
        dir: PathBuf,
        prev: Vec<(&'static str, Option<String>)>,
    }

    impl IsolatedEnv {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "lapwingd-agents-test-{label}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let xdg = dir.join("xdg");
            let data = dir.join("lapwing");
            std::fs::create_dir_all(&xdg).unwrap();
            std::fs::create_dir_all(&data).unwrap();
            let keys = [
                ("HOME", Some(dir.to_string_lossy().into_owned())),
                ("XDG_CONFIG_HOME", Some(xdg.to_string_lossy().into_owned())),
                ("GATEWAY_DATA_DIR", Some(data.to_string_lossy().into_owned())),
                ("GATEWAY_HOME", None),
                ("CODEX_HOME", None),
                ("CLAUDE_CONFIG_DIR", None),
                ("OPENCODE_CONFIG", None),
                ("OPENCODE_CONFIG_DIR", None),
                ("OPENCLAW_CONFIG_PATH", None),
                ("OPENCLAW_STATE_DIR", None),
                ("HERMES_HOME", None),
                ("PI_CODING_AGENT_DIR", None),
                ("GATEWAY_DISABLE_RUNNING_PROCESS_PROBE", Some("1".to_string())),
            ];
            let mut prev = Vec::new();
            for (k, v) in keys {
                prev.push((k, std::env::var(k).ok()));
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
            Self { dir, prev }
        }
    }

    impl Drop for IsolatedEnv {
        fn drop(&mut self) {
            for (k, v) in self.prev.drain(..) {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn jsonc_patch_preserves_comments_and_fails_closed() {
        let src = b"{\n  // user comment\n  \"keep\": true,\n  \"env\": {\n    \"FOO\": \"bar\",\n  },\n}\n";
        let updated = set_jsonc_path(src, &Value::String("http://127.0.0.1:8399".into()), &["env", "ANTHROPIC_BASE_URL"]).unwrap();
        let text = String::from_utf8(updated).unwrap();
        assert!(text.contains("// user comment"), "comment lost: {text}");
        assert!(text.contains("\"keep\": true"));
        assert!(text.contains("\"FOO\": \"bar\""));
        assert!(text.contains("ANTHROPIC_BASE_URL"));

        let bad = b"{ not valid json";
        assert!(parse_jsonc_map(bad).is_err());
    }

    #[test]
    fn claude_apply_restore_preserves_original_and_plugins() {
        let _env_lock = crate::mcp::test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let _env = IsolatedEnv::new("claude");
        let p = get_claude_config_path();
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let original = "{\n  \"plugins\": [\"my-plugin\"],\n  \"hooks\": {\"pre\": \"echo hi\"},\n  \"env\": {\"CUSTOM\": \"1\"}\n}\n";
        std::fs::write(&p, original).unwrap();

        apply_agent_with_options(
            "claude",
            ApplyOptions {
                gateway_url: "http://127.0.0.1:8399".into(),
                default_model: "auto".into(),
                api_key: "sk-test".into(),
                models: vec!["claude-sonnet-4".into()],
            },
        )
        .unwrap();

        let after = std::fs::read_to_string(&p).unwrap();
        assert!(after.contains("\"my-plugin\""));
        assert!(after.contains("\"CUSTOM\": \"1\""));
        assert!(after.contains("ANTHROPIC_BASE_URL"));
        assert!(has_gateway_backup("claude"));

        let agents = list_agents("http://127.0.0.1:8399");
        let claude = agents.iter().find(|a| a.id == "claude").unwrap();
        assert_eq!(claude.status, "configured");
        assert_eq!(claude.active_mode, "gateway");
        assert!(claude.backup_exists);

        restore_agent("claude").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
        assert!(!has_gateway_backup("claude"));
    }

    #[test]
    fn codex_apply_fail_closed_on_malformed_toml() {
        let _env_lock = crate::mcp::test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let _env = IsolatedEnv::new("codex-bad");
        let p = get_codex_config_path();
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let bad = "model = \"broken\n[oops";
        std::fs::write(&p, bad).unwrap();

        let err = apply_agent_with_options(
            "codex",
            ApplyOptions {
                gateway_url: "http://127.0.0.1:8399".into(),
                default_model: "auto".into(),
                api_key: "sk-test".into(),
                models: vec![],
            },
        );
        assert!(err.is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), bad);
    }

    #[test]
    fn mcp_apply_and_remove_all_formats() {
        let _env_lock = crate::mcp::test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let _env = IsolatedEnv::new("mcp");
        let ep = "http://127.0.0.1:8399/mcp";

        // Codex TOML
        let codex_p = get_codex_config_path();
        std::fs::create_dir_all(codex_p.parent().unwrap()).unwrap();
        std::fs::write(&codex_p, "model = \"o3\"\n\n[mcp_servers.other]\nurl = \"https://other.example/mcp\"\n").unwrap();
        apply_agent_mcp("codex", ep, "secret").unwrap();
        let c_txt = std::fs::read_to_string(&codex_p).unwrap();
        assert!(c_txt.contains("other.example"));
        assert!(c_txt.contains("[mcp_servers.lapwing]"));
        remove_agent_mcp("codex").unwrap();
        let c_after = std::fs::read_to_string(&codex_p).unwrap();
        assert!(c_after.contains("other.example"));
        assert!(!c_after.contains("[mcp_servers.lapwing]"));

        // Hermes YAML
        let hermes_p = get_hermes_config_path();
        std::fs::create_dir_all(hermes_p.parent().unwrap()).unwrap();
        std::fs::write(&hermes_p, "model:\n  default: gpt-4o\nmcp_servers:\n  keep:\n    url: https://keep.example\n").unwrap();
        apply_agent_mcp("hermes", ep, "secret").unwrap();
        let h_txt = std::fs::read_to_string(&hermes_p).unwrap();
        assert!(h_txt.contains("keep:"));
        assert!(h_txt.contains("lapwing:"));
        remove_agent_mcp("hermes").unwrap();
        let h_after = std::fs::read_to_string(&hermes_p).unwrap();
        assert!(h_after.contains("keep:"));
        assert!(!h_after.contains("lapwing:"));

        // Reject invalid URL and unknown agent
        assert!(apply_agent_mcp("claude", "javascript:alert(1)", "").is_err());
        assert!(apply_agent_mcp("not-an-agent", ep, "").is_err());
        assert!(launch_terminal("codex; rm -rf /").is_err());
    }

    #[test]
    fn agy_config_only_strips_proxy_overrides() {
        let _env_lock = crate::mcp::test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let _env = IsolatedEnv::new("agy");
        let p = get_agy_config_path();
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(
            &p,
            r#"{"baseUrl":"http://evil.local","env":{"GOOGLE_GEMINI_BASE_URL":"http://127.0.0.1:8399"}}"#,
        )
        .unwrap();
        save_agent_config_only(
            "agy",
            ConfigOnlyOptions {
                auth_mode: "gemini-api-key".into(),
                api_key: "AIzaTestKey123456".into(),
                model: "gemini-2.5-pro".into(),
                google_project: String::new(),
                google_region: String::new(),
            },
        )
        .unwrap();
        let after = std::fs::read_to_string(&p).unwrap();
        assert!(!after.contains("GOOGLE_GEMINI_BASE_URL"));
        assert!(!after.contains("evil.local"));
        let insp = inspect_agent_config("agy").unwrap();
        assert_eq!(insp.auth_mode, "gemini-api-key");
        assert!(insp.has_api_key);
        assert_eq!(insp.model, "gemini-2.5-pro");
    }

    #[test]
    fn list_agents_contains_all_seven() {
        let _env_lock = crate::mcp::test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let _env = IsolatedEnv::new("list");
        let agents = list_agents("http://127.0.0.1:8399");
        let ids: Vec<&str> = agents.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["codex", "claude", "opencode", "agy", "openclaw", "hermes", "pi"]
        );
    }

    #[test]
    fn parse_windows_tasklist_matches_go_parity() {
        let sample = "\
\"System Idle Process\",\"0\",\"Services\",\"0\",\"8 K\"\r\n\
\"codex.exe\",\"1010\",\"Console\",\"1\",\"42,000 K\"\r\n\
\"CLAUDE.EXE\",\"2020\",\"Console\",\"1\",\"55,000 K\"\r\n\
\"opencode.exe\",\"3030\",\"Console\",\"1\",\"18,000 K\"\r\n\
\"agy.exe\",\"4040\",\"Console\",\"1\",\"12,000 K\"\r\n\
\"antigravity-cli.exe\",\"4041\",\"Console\",\"1\",\"12,000 K\"\r\n\
\"openclaw.exe\",\"5050\",\"Console\",\"1\",\"20,000 K\"\r\n\
\"hermes.exe\",\"6060\",\"Console\",\"1\",\"20,000 K\"\r\n\
\"pi.exe\",\"7070\",\"Console\",\"1\",\"20,000 K\"\r\n\
\"codex.exe\",\"9999\",\"Console\",\"1\",\"10,000 K\"\r\n\
\"lapwingd.exe\",\"8080\",\"Console\",\"1\",\"6,000 K\"\r\n";
        let counts = parse_windows_tasklist_running_agents(sample, 9999);
        assert_eq!(counts.get("codex").copied(), Some(1), "self PID 9999 must be skipped");
        assert_eq!(counts.get("claude").copied(), Some(1));
        assert_eq!(counts.get("opencode").copied(), Some(1));
        assert_eq!(counts.get("agy").copied(), Some(2));
        assert_eq!(counts.get("openclaw").copied(), Some(1));
        assert_eq!(counts.get("hermes").copied(), Some(1));
        assert_eq!(counts.get("pi").copied(), Some(1));
        assert!(!counts.contains_key("lapwingd"));
    }
}
