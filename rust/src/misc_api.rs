//! Misc admin API handlers mirroring Go `internal/server/`:
//! - `/api/providers/secret` (GET/POST) — returns secrets only behind the
//!   localhost/admin-token guard middleware (`Cache-Control: no-store`).
//! - `/api/providers/gcp-local-adc` (GET/POST) — discovers local gcloud ADC
//!   credentials without exposing raw JSON on GET.
//! - `/api/ui/settings` (GET/POST) — persists `ui_settings.json` (0600 atomic)
//!   with 13-language canonicalization and gettext OS-locale fallback.
//! - `/api/open-external` (POST) — strictly validates `http://`/`https://` URLs
//!   (no control chars, non-empty host) and spawns `open`/`xdg-open` without a shell.
//! - `/api/clipboard` (POST) — writes text via `pbcopy` (macOS) piped stdin with
//!   zero shell invocation.

use std::collections::HashMap;
#[cfg(unix)]
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{
    extract::{Query, State},
    http::{header, HeaderValue, Method},
    response::{IntoResponse, Response},
    Json,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::api::{json_error, ApiState};
use crate::device_config;

const MAX_OPEN_EXTERNAL_BYTES: usize = 64 * 1024;
const MAX_CLIPBOARD_WRITE_BYTES: usize = 128 * 1024;
const MAX_ADC_FILE_BYTES: u64 = 64 * 1024;

/// Canonical UI languages supported by the dashboard and desktop tray.
pub const SUPPORTED_UI_LANGUAGES: &[&str] = &[
    "en", "zh", "zh-TW", "ru", "fr", "pt", "es", "ja", "tr", "de", "nl", "id", "fi",
];

fn with_no_store(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn home_dir() -> String {
    #[cfg(windows)]
    {
        if let Ok(h) = std::env::var("USERPROFILE") {
            let t = h.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    std::env::var("HOME").unwrap_or_default().trim().to_string()
}

fn write_file_atomic_0600(path: &Path, data: &[u8]) -> Result<(), String> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let tmp_name = format!(
        ".{}.tmp-{}-{}",
        path.file_name()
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
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

// ---------------------------------------------------------------------------
// /api/providers/secret (GET/POST)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ProviderSecretRequest {
    #[serde(default)]
    provider: String,
}

/// Reveals gateway or provider credentials strictly for localhost/admin-token callers.
pub async fn api_providers_secret(
    State(state): State<ApiState>,
    method: Method,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let target = match method {
        Method::POST => {
            if body.len() > 64 * 1024 {
                return with_no_store(json_error(400, "Request body too large"));
            }
            let req: ProviderSecretRequest = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => return with_no_store(json_error(400, &format!("Invalid JSON: {e}"))),
            };
            req.provider.trim().to_string()
        }
        Method::GET => q
            .get("provider")
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
        _ => return with_no_store(json_error(405, "Method Not Allowed")),
    };

    if target == "__gateway__" {
        let api_key = state.master_key();
        return with_no_store(Json(json!({ "api_key": api_key })).into_response());
    }

    let snap = state.snapshot();
    let providers = device_config::snapshot_to_full_providers(&snap);
    for p in providers {
        if p.name == target {
            return with_no_store(
                Json(json!({
                    "api_key": p.api_key,
                    "credentials_json": p.credentials_json,
                }))
                .into_response(),
            );
        }
    }
    with_no_store(json_error(404, "provider not found"))
}

// ---------------------------------------------------------------------------
// /api/providers/gcp-local-adc (GET/POST)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize)]
pub struct LocalGCPCredentialsInfo {
    pub found: bool,
    #[serde(rename = "type", skip_serializing_if = "String::is_empty")]
    pub cred_type: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub project_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub client_email: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub display_path: String,
    #[serde(skip_serializing)]
    pub credentials_json: String,
}

#[derive(Deserialize)]
struct RawGCPCredentials {
    #[serde(rename = "type", default)]
    cred_type: String,
    #[serde(default)]
    project_id: String,
    #[serde(default)]
    quota_project_id: String,
    #[serde(default)]
    client_email: String,
    #[serde(default)]
    private_key: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    client_secret: String,
    #[serde(default)]
    refresh_token: String,
}

fn validate_gcp_adc_json(raw: &str) -> Option<RawGCPCredentials> {
    let mut creds: RawGCPCredentials = serde_json::from_str(raw).ok()?;
    let cred_type = creds.cred_type.trim().to_ascii_lowercase();
    match cred_type.as_str() {
        "service_account" => {
            if creds.client_email.trim().is_empty() || creds.private_key.trim().is_empty() {
                return None;
            }
        }
        "authorized_user" => {
            if creds.client_id.trim().is_empty()
                || creds.client_secret.trim().is_empty()
                || creds.refresh_token.trim().is_empty()
            {
                return None;
            }
        }
        _ => return None,
    }
    creds.cred_type = cred_type;
    Some(creds)
}

fn is_safe_gcloud_config_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
}

fn read_gcloud_default_project(gcloud_dir: &Path) -> String {
    let mut config_name = "default".to_string();
    if let Ok(env_cfg) = std::env::var("CLOUDSDK_ACTIVE_CONFIG_NAME") {
        let trimmed = env_cfg.trim();
        if is_safe_gcloud_config_name(trimmed) {
            config_name = trimmed.to_string();
        }
    } else if let Ok(active_bytes) = std::fs::read_to_string(gcloud_dir.join("active_config")) {
        let trimmed = active_bytes.trim();
        if is_safe_gcloud_config_name(trimmed) {
            config_name = trimmed.to_string();
        }
    }

    let mut candidates = vec![gcloud_dir
        .join("configurations")
        .join(format!("config_{config_name}"))];
    if config_name != "default" {
        candidates.push(gcloud_dir.join("configurations").join("config_default"));
    }
    for cand in candidates {
        let Ok(text) = std::fs::read_to_string(cand) else {
            continue;
        };
        let mut in_core = false;
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                in_core = line[1..line.len() - 1].trim().eq_ignore_ascii_case("core");
                continue;
            }
            if in_core {
                if let Some((k, v)) = line.split_once('=') {
                    if k.trim().eq_ignore_ascii_case("project") {
                        let proj = v.trim();
                        if !proj.is_empty() {
                            return proj.to_string();
                        }
                    }
                }
            }
        }
    }
    String::new()
}

pub fn discover_local_gcp_credentials() -> LocalGCPCredentialsInfo {
    let home = home_dir();
    let mut candidates: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    if let Ok(env_path) = std::env::var("GOOGLE_APPLICATION_CREDENTIALS") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            candidates.push((PathBuf::from(trimmed), None));
        }
    }
    if let Ok(cfg_dir) = std::env::var("CLOUDSDK_CONFIG") {
        let trimmed = cfg_dir.trim();
        if !trimmed.is_empty() {
            let dir = PathBuf::from(trimmed);
            candidates.push((dir.join("application_default_credentials.json"), Some(dir)));
        }
    } else {
        #[cfg(windows)]
        {
            if let Ok(app_data) = std::env::var("APPDATA") {
                let trimmed = app_data.trim();
                if !trimmed.is_empty() {
                    let dir = PathBuf::from(trimmed).join("gcloud");
                    candidates.push((dir.join("application_default_credentials.json"), Some(dir)));
                }
            }
        }
        #[cfg(not(windows))]
        {
            if !home.is_empty() {
                let dir = PathBuf::from(&home).join(".config").join("gcloud");
                candidates.push((dir.join("application_default_credentials.json"), Some(dir)));
            }
        }
    }

    for (file_path, gcloud_dir) in candidates {
        let Ok(meta) = std::fs::metadata(&file_path) else {
            continue;
        };
        if meta.is_dir() || meta.len() == 0 || meta.len() > MAX_ADC_FILE_BYTES {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&file_path) else {
            continue;
        };
        let Some(creds) = validate_gcp_adc_json(&raw) else {
            continue;
        };
        let mut project_id = creds.project_id.trim().to_string();
        if project_id.is_empty() {
            project_id = creds.quota_project_id.trim().to_string();
        }
        if project_id.is_empty() {
            if let Some(dir) = &gcloud_dir {
                project_id = read_gcloud_default_project(dir);
            }
        }
        let mut display_path = file_path.to_string_lossy().into_owned();
        if !home.is_empty() {
            let prefix = format!("{}{}", home.trim_end_matches(std::path::MAIN_SEPARATOR), std::path::MAIN_SEPARATOR);
            if let Some(rest) = display_path.strip_prefix(&prefix) {
                display_path = format!("~{}{}", std::path::MAIN_SEPARATOR, rest);
            }
        }
        return LocalGCPCredentialsInfo {
            found: true,
            cred_type: creds.cred_type,
            project_id,
            client_email: creds.client_email.trim().to_string(),
            display_path,
            credentials_json: raw.trim().to_string(),
        };
    }

    LocalGCPCredentialsInfo::default()
}

pub async fn api_providers_gcp_local_adc(method: Method) -> Response {
    match method {
        Method::GET => {
            let info = discover_local_gcp_credentials();
            with_no_store(Json(info).into_response())
        }
        Method::POST => {
            let info = discover_local_gcp_credentials();
            if !info.found {
                return with_no_store(json_error(404, "local gcloud ADC credentials not found"));
            }
            with_no_store(
                Json(json!({
                    "credentials_json": info.credentials_json,
                    "project_id": info.project_id,
                    "type": info.cred_type,
                    "display_path": info.display_path,
                }))
                .into_response(),
            )
        }
        _ => with_no_store(json_error(405, "Method Not Allowed")),
    }
}

// ---------------------------------------------------------------------------
// /api/ui/settings (GET/POST)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UISettings {
    #[serde(default)]
    pub language: String,
}

pub fn is_supported_ui_language(lang: &str) -> bool {
    SUPPORTED_UI_LANGUAGES.contains(&lang)
}

fn detect_language_from_locale_tag(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_lowercase();
    if lower.is_empty() {
        return None;
    }
    let parts: Vec<&str> = lower
        .split(|c: char| matches!(c, '-' | '_' | '.' | '@' | ' ' | '\t' | '"' | '\'' | ','))
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    if parts[0] == "zh" {
        for sub in &parts[1..] {
            if *sub == "hans" {
                return Some("zh");
            }
        }
        for sub in &parts[1..] {
            if matches!(*sub, "tw" | "hk" | "mo" | "hant") {
                return Some("zh-TW");
            }
        }
        return Some("zh");
    }
    SUPPORTED_UI_LANGUAGES
        .iter()
        .copied()
        .find(|code| code.eq_ignore_ascii_case(parts[0]))
}

/// Maps a locale tag or language code to a canonical supported UI language, falling back to `"en"`.
pub fn normalize_ui_language(raw: &str) -> &'static str {
    detect_language_from_locale_tag(raw).unwrap_or("en")
}

fn is_c_posix_locale(val: &str) -> bool {
    let lv = val.trim().to_lowercase();
    lv == "c" || lv == "posix" || lv.starts_with("c.")
}

pub fn detect_system_language() -> &'static str {
    let lc_all = std::env::var("LC_ALL").unwrap_or_default();
    if !lc_all.trim().is_empty() {
        if let Some(lang) = detect_language_from_locale_tag(&lc_all) {
            return lang;
        }
    }
    let lang_env = std::env::var("LANG").unwrap_or_default();
    if !is_c_posix_locale(&lc_all) && !is_c_posix_locale(&lang_env) {
        if let Ok(language) = std::env::var("LANGUAGE") {
            for entry in language.split(':') {
                if let Some(lang) = detect_language_from_locale_tag(entry) {
                    return lang;
                }
            }
        }
    }
    for key in ["LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(key) {
            if !val.trim().is_empty() {
                if let Some(lang) = detect_language_from_locale_tag(&val) {
                    return lang;
                }
            }
        }
    }
    "en"
}

fn ui_settings_path(data_dir: &Path) -> PathBuf {
    if data_dir == Path::new(".") {
        PathBuf::from("data").join("ui_settings.json")
    } else {
        data_dir.join("ui_settings.json")
    }
}

pub fn load_ui_settings(data_dir: &Path) -> UISettings {
    let p = ui_settings_path(data_dir);
    let mut s = std::fs::read_to_string(&p)
        .ok()
        .and_then(|raw| serde_json::from_str::<UISettings>(&raw).ok())
        .unwrap_or_default();
    if !is_supported_ui_language(&s.language) {
        s.language = detect_system_language().to_string();
    }
    s
}

pub fn save_ui_settings(data_dir: &Path, mut s: UISettings) -> Result<UISettings, String> {
    s.language = normalize_ui_language(&s.language).to_string();
    let p = ui_settings_path(data_dir);
    let bytes = serde_json::to_vec_pretty(&s).map_err(|e| e.to_string())?;
    write_file_atomic_0600(&p, &bytes)?;
    Ok(s)
}

pub async fn api_ui_settings(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    match method {
        Method::GET => Json(load_ui_settings(&state.data_dir)).into_response(),
        Method::POST => {
            if body.len() > 64 * 1024 {
                return json_error(400, "request body too large");
            }
            let req: UISettings = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(_) => return json_error(400, "invalid json"),
            };
            match save_ui_settings(&state.data_dir, req) {
                Ok(saved) => Json(json!({ "success": true, "settings": saved })).into_response(),
                Err(e) => json_error(500, &format!("failed to save settings: {e}")),
            }
        }
        _ => json_error(405, "method not allowed"),
    }
}

// ---------------------------------------------------------------------------
// /api/open-external (POST)
// ---------------------------------------------------------------------------

/// Strictly validates that `raw` is an `http://` or `https://` URL with a
/// non-empty host and no ASCII control characters before handing it to OS launchers.
pub fn validate_external_http_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("invalid url: empty".to_string());
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("invalid url: control characters are not allowed".to_string());
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err("invalid url: only http and https URLs are allowed".to_string());
    };
    let lower_scheme = scheme.to_ascii_lowercase();
    if lower_scheme != "http" && lower_scheme != "https" {
        return Err("invalid url: only http and https URLs are allowed".to_string());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.chars().any(|c| c.is_whitespace() || c == '\\') {
        return Err("invalid url: only http and https URLs are allowed".to_string());
    }
    let host_part = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let host = if let Some(after) = host_part.strip_prefix('[') {
        let Some(end) = after.find(']') else {
            return Err("invalid url: only http and https URLs are allowed".to_string());
        };
        &after[..end]
    } else {
        host_part.split(':').next().unwrap_or("")
    };
    if host.trim().is_empty() {
        return Err("invalid url: only http and https URLs are allowed".to_string());
    }
    Ok(trimmed.to_string())
}

pub fn spawn_open_external(safe_url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("open");
        cmd.arg(safe_url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        return Ok(());
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(safe_url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        return Ok(());
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        let url_w: Vec<u16> = safe_url.encode_utf16().chain(std::iter::once(0)).collect();
        let ret = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                url_w.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        } as isize;
        if ret <= 32 {
            return Err(format!("ShellExecuteW failed (code {ret})"));
        }
        return Ok(());
    }
}

#[derive(Deserialize)]
struct OpenExternalRequest {
    #[serde(default)]
    url: String,
}

pub async fn api_open_external(method: Method, body: Bytes) -> Response {
    if method != Method::POST {
        return json_error(405, "method not allowed");
    }
    if body.len() > MAX_OPEN_EXTERNAL_BYTES {
        return json_error(400, "Failed to read request body: payload too large");
    }
    let req: OpenExternalRequest = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return json_error(400, "invalid json"),
    };
    let safe_url = match validate_external_http_url(&req.url) {
        Ok(u) => u,
        Err(e) => return json_error(400, &e),
    };
    match spawn_open_external(&safe_url) {
        Ok(()) => Json(json!({ "success": true })).into_response(),
        Err(e) => json_error(500, &format!("failed to open external URL: {e}")),
    }
}

// ---------------------------------------------------------------------------
// /api/clipboard (POST)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ClipboardWriteRequest {
    #[serde(default)]
    text: String,
}

fn write_clipboard_native(text: &str) -> Result<(), (u16, String)> {
    #[cfg(target_os = "macos")]
    {
        let mut child = Command::new("pbcopy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| (500, format!("Failed to write clipboard: {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .map_err(|e| (500, format!("Failed to write clipboard: {e}")))?;
        }
        let status = child
            .wait()
            .map_err(|e| (500, format!("Failed to write clipboard: {e}")))?;
        if !status.success() {
            return Err((500, "Failed to write clipboard".to_string()));
        }
        return Ok(());
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for (bin, args) in [
            ("wl-copy", &[][..]),
            ("xclip", &["-selection", "clipboard"][..]),
            ("xsel", &["--clipboard", "--input"][..]),
        ] {
            let Ok(mut child) = Command::new(bin)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                continue;
            };
            if let Some(mut stdin) = child.stdin.take() {
                if stdin.write_all(text.as_bytes()).is_err() {
                    let _ = child.wait();
                    continue;
                }
            }
            if child.wait().map(|s| s.success()).unwrap_or(false) {
                return Ok(());
            }
        }
        return Err((501, "Native clipboard bridge is unavailable".to_string()));
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::GlobalFree;
        use windows_sys::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows_sys::Win32::System::Memory::{
            GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
        };
        const CF_UNICODETEXT: u32 = 13;
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = wide.len() * std::mem::size_of::<u16>();
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return Err((500, "Failed to open clipboard".to_string()));
            }
            if EmptyClipboard() == 0 {
                CloseClipboard();
                return Err((500, "Failed to clear clipboard".to_string()));
            }
            let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if hmem.is_null() {
                CloseClipboard();
                return Err((500, "Failed to allocate clipboard memory".to_string()));
            }
            let dst = GlobalLock(hmem) as *mut u16;
            if dst.is_null() {
                GlobalFree(hmem);
                CloseClipboard();
                return Err((500, "Failed to lock clipboard memory".to_string()));
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
            GlobalUnlock(hmem);
            if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                GlobalFree(hmem);
                CloseClipboard();
                return Err((500, "Failed to write clipboard".to_string()));
            }
            CloseClipboard();
        }
        return Ok(());
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = text;
        Err((501, "Native clipboard bridge is unavailable".to_string()))
    }
}

pub async fn api_clipboard(method: Method, body: Bytes) -> Response {
    if method != Method::POST {
        return with_no_store(json_error(405, "Method Not Allowed"));
    }
    if body.len() > MAX_CLIPBOARD_WRITE_BYTES {
        return with_no_store(json_error(400, "Failed to read request body"));
    }
    let req: ClipboardWriteRequest = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return with_no_store(json_error(400, &format!("Invalid JSON: {e}"))),
    };
    if req.text.is_empty() {
        return with_no_store(json_error(400, "text must not be empty"));
    }
    let text = req.text;
    let result = tokio::task::spawn_blocking(move || write_clipboard_native(&text))
        .await
        .unwrap_or_else(|e| Err((500, format!("Failed to write clipboard: {e}"))));
    match result {
        Ok(()) => with_no_store(Json(json!({ "success": true })).into_response()),
        Err((status, msg)) => with_no_store(json_error(status, &msg)),
    }
}

// Keep unused imports silenced on builds where `Value` isn't referenced directly.
#[allow(dead_code)]
fn _unused_marker(_: &Value) {}

#[cfg(test)]
mod tests {
    use super::*;


    struct TempEnvGuard {
        prev: Vec<(&'static str, Option<String>)>,
        dir: PathBuf,
    }

    impl TempEnvGuard {
        fn new(label: &str, vars: &[(&'static str, Option<String>)]) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "lapwingd-misc-test-{label}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let mut prev = Vec::new();
            for (k, v) in vars {
                prev.push((*k, std::env::var(k).ok()));
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
            Self { prev, dir }
        }
    }

    impl Drop for TempEnvGuard {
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
    fn validate_external_http_url_strict() {
        assert_eq!(
            validate_external_http_url("https://example.com/docs?a=1").unwrap(),
            "https://example.com/docs?a=1"
        );
        assert_eq!(
            validate_external_http_url("  http://127.0.0.1:8399/path  ").unwrap(),
            "http://127.0.0.1:8399/path"
        );
        assert!(validate_external_http_url("https://[::1]:8399/").is_ok());

        for bad in [
            "",
            "   ",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:text/html,hi",
            "ftp://example.com",
            "https://",
            "https:///path",
            "https://example.com/\nfoo",
            "https://example.com/\rfoo",
            "https://example.com/\x00foo",
            "https://evil host.com",
            "https://evil\\host.com",
            "example.com",
        ] {
            assert!(
                validate_external_http_url(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn ui_language_normalization_and_persistence() {
        let _lock = crate::mcp::test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("lapwingd-ui-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let g = TempEnvGuard::new(
            "ui",
            &[
                ("LC_ALL", Some("zh_TW.UTF-8".to_string())),
                ("LANG", None),
                ("LANGUAGE", None),
                ("LC_MESSAGES", None),
            ],
        );
        assert_eq!(normalize_ui_language("zh-Hant"), "zh-TW");
        assert_eq!(normalize_ui_language("zh-HK"), "zh-TW");
        assert_eq!(normalize_ui_language("zh-Hans"), "zh");
        assert_eq!(normalize_ui_language("zh_CN.UTF-8"), "zh");
        assert_eq!(normalize_ui_language("fr-FR"), "fr");
        assert_eq!(normalize_ui_language("xx-YY"), "en");
        for code in SUPPORTED_UI_LANGUAGES {
            assert_eq!(normalize_ui_language(code), *code);
        }
        assert_eq!(load_ui_settings(&g.dir).language, "zh-TW");
        let saved = save_ui_settings(
            &g.dir,
            UISettings {
                language: "ja-JP".to_string(),
            },
        )
        .unwrap();
        assert_eq!(saved.language, "ja");
        assert_eq!(load_ui_settings(&g.dir).language, "ja");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(g.dir.join("ui_settings.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_local_gcp_adc_isolated() {
        let _lock = crate::mcp::test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let g = TempEnvGuard::new(
            "adc",
            &[
                ("GOOGLE_APPLICATION_CREDENTIALS", None),
                ("CLOUDSDK_CONFIG", None),
                ("HOME", None),
                ("USERPROFILE", None),
            ],
        );
        let gcloud_dir = g.dir.join(".config").join("gcloud");
        std::fs::create_dir_all(gcloud_dir.join("configurations")).unwrap();
        std::fs::write(
            gcloud_dir.join("configurations").join("config_default"),
            "[core]\nproject = demo-project-123\n",
        )
        .unwrap();
        let adc_path = gcloud_dir.join("application_default_credentials.json");
        std::fs::write(
            &adc_path,
            r#"{"type":"authorized_user","client_id":"cid","client_secret":"csec","refresh_token":"rtok"}"#,
        )
        .unwrap();
        std::env::set_var("HOME", &g.dir);
        std::env::set_var("USERPROFILE", &g.dir);
        std::env::set_var("CLOUDSDK_CONFIG", &gcloud_dir);

        let info = discover_local_gcp_credentials();
        assert!(info.found);
        assert_eq!(info.cred_type, "authorized_user");
        assert_eq!(info.project_id, "demo-project-123");
        assert!(
            info.display_path.starts_with("~/") || info.display_path.starts_with("~\\"),
            "unexpected display_path: {}",
            info.display_path
        );
        assert!(!info.credentials_json.is_empty());

        let json_val = serde_json::to_value(&info).unwrap();
        assert!(json_val.get("credentials_json").is_none());
    }
}
