//! Skills management, built-in multimodal skill, registry search, and
//! GitHub / local / ZIP installation parity module.
//!
//! Mirrors the Go implementations:
//! - `internal/agent/skills.go`
//! - `internal/agent/skills_builtin.go`
//! - `internal/agent/skills_install.go`
//! - `internal/server/skills_api.go`
//!
//! Security invariants:
//! - Rejects path traversal (`..`, absolute paths, drive letters, backslashes,
//!   symlinks escaping target dir) on all ZIP and local skill operations.
//! - Enforces archive size, unpacked per-skill size, cumulative unpacked size,
//!   entry count, file count, and scan depth limits against zip bombs.
//! - Pure-Rust ZIP reader supporting STORED (0) and DEFLATE (8) — no external
//!   crates and no shell invocation.
//! - Never deletes real user skill folders without explicit confirmation; moves
//!   them to `<private_dir>/skill-backups/`.
//! - SSRF-safe outbound HTTP requests to `skills.sh` and GitHub with strict
//!   HTTPS + redirect host allowlists.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    extract::{Query, State},
    http::{HeaderMap, Method},
    response::{IntoResponse, Response},
    Json,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::api::{json_error, ApiState};
use crate::mcp;
use crate::paths;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

pub const BUILTIN_MULTIMODAL_SKILL_NAME: &str = "lapwing-multimodal";
const BUILTIN_MULTIMODAL_SKILL_DESCRIPTION: &str =
    "Generate images, TTS speech, audio transcriptions (STT), music, and videos via the local OpenLapwing gateway (prefers lapwing MCP tools, with curl HTTP fallback).";

const SKILL_ORIGIN_FILE_NAME: &str = ".lapwing-skill.json";
const MAX_SKILL_ZIP_BYTES: usize = 25 << 20;
const MAX_UPLOAD_MULTIPART_BYTES: usize = MAX_SKILL_ZIP_BYTES + (1 << 20);
const MAX_SKILL_UNPACKED_BYTES: usize = 32 << 20;
const MAX_TOTAL_ZIP_UNPACKED_BYTES: usize = 64 << 20;
const MAX_ZIP_ARCHIVE_ENTRIES: usize = 2000;
const MAX_SKILL_FILES_PER_SKILL: usize = 500;
const MAX_SKILL_SCAN_DEPTH: usize = 6;
const MAX_ADMIN_JSON_BYTES: usize = 1 << 20;

const GITHUB_API_BASE_URL: &str = "https://api.github.com";
const SKILLS_REGISTRY_BASE_URL: &str = "https://skills.sh";

static SKILL_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn skill_lock() -> &'static Mutex<()> {
    SKILL_LOCK.get_or_init(|| Mutex::new(()))
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Types (exact match to web/src/api/index.ts & internal/agent/skills*.go)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillAgent {
    pub id: String,
    pub name: String,
    pub dir: String,
    pub detected: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkillCell {
    pub present: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub broken: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_source: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_copy: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependents: Vec<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkillOrigin {
    #[serde(rename = "type")]
    pub origin_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repo: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub r#ref: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub subpath: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub local_path: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub installed_at: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub updated_at: i64,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub managed_by: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub builtin: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SkillOrigin>,
    pub cells: BTreeMap<String, SkillCell>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredSkill {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub subpath: String,
    pub file_count: usize,
    pub already_installed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillSearchHit {
    pub id: String,
    pub name: String,
    pub source: String,
    pub skill_id: String,
    pub installs: i64,
    pub installable: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkillInstallResult {
    pub installed: Vec<String>,
    pub skipped: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_errors: Option<BTreeMap<String, String>>,
}

#[derive(Debug)]
enum SkillError {
    IsRealDir,
    Conflict(String),
    BadRequest(String),
}

impl SkillError {
    fn status_and_msg(&self) -> (u16, String) {
        match self {
            SkillError::IsRealDir => (
                409,
                "skill is a real folder, not a link; confirm to back it up and remove it".into(),
            ),
            SkillError::Conflict(s) => (409, s.clone()),
            SkillError::BadRequest(s) => (400, s.clone()),
        }
    }
}

// ---------------------------------------------------------------------------
// Paths & agent helpers
// ---------------------------------------------------------------------------

fn home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(h) = std::env::var("USERPROFILE") {
            if !h.trim().is_empty() {
                return PathBuf::from(h.trim());
            }
        }
    }
    if let Ok(h) = std::env::var("HOME") {
        if !h.trim().is_empty() {
            return PathBuf::from(h.trim());
        }
    }
    PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default())
}

fn private_dir() -> PathBuf {
    for k in ["GATEWAY_HOME", "GATEWAY_DATA_DIR"] {
        if let Ok(v) = std::env::var(k) {
            if !v.trim().is_empty() {
                return PathBuf::from(v.trim());
            }
        }
    }
    home_dir().join(paths::DEFAULT_DIR_NAME)
}

pub fn lapwing_skills_dir() -> PathBuf {
    private_dir().join("skills")
}

pub fn supported_skill_agents() -> &'static [&'static str] {
    &["codex", "claude", "opencode", "agy", "pi", "openclaw", "hermes"]
}

fn env_non_empty(k: &str) -> Option<String> {
    std::env::var(k)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn skills_dir(agent_id: &str) -> Option<PathBuf> {
    match agent_id {
        "claude" => Some(
            env_non_empty("CLAUDE_CONFIG_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| home_dir().join(".claude"))
                .join("skills"),
        ),
        "codex" => Some(
            env_non_empty("CODEX_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home_dir().join(".codex"))
                .join("skills"),
        ),
        "agy" => Some(home_dir().join(".gemini").join("config").join("skills")),
        "opencode" => {
            let p = mcp::mcp_agent_config_path("opencode");
            p.parent().map(|d| d.join("skills"))
        }
        "pi" => {
            let p = mcp::mcp_agent_config_path("pi");
            p.parent().map(|d| d.join("skills"))
        }
        "openclaw" => {
            let p = mcp::mcp_agent_config_path("openclaw");
            p.parent().map(|d| d.join("skills"))
        }
        "hermes" => {
            let p = mcp::mcp_agent_config_path("hermes");
            p.parent().map(|d| d.join("skills"))
        }
        _ => None,
    }
}

fn skill_agent_name(id: &str) -> &'static str {
    mcp::mcp_agent_display_name(id)
}

pub fn is_valid_skill_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('.') || name == ".." {
        return false;
    }
    if name.contains('/') || name.contains('\\') || name.contains(':') {
        return false;
    }
    !name.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f)
}

fn skill_managed_by(source: &str) -> &'static str {
    let s = source.replace('\\', "/");
    let lw = lapwing_skills_dir().to_string_lossy().replace('\\', "/");
    if !lw.is_empty() && (s.starts_with(&format!("{lw}/")) || s == lw) {
        return "lapwing";
    }
    if s.contains("/.cc-switch/") {
        return "cc-switch";
    }
    if s.contains("/.lapwing/skills/") {
        return "lapwing";
    }
    ""
}

fn read_skill_origin(dir: &Path) -> Option<SkillOrigin> {
    let raw = std::fs::read(dir.join(SKILL_ORIGIN_FILE_NAME)).ok()?;
    let o: SkillOrigin = serde_json::from_slice(&raw).ok()?;
    if o.origin_type.is_empty() {
        return None;
    }
    Some(o)
}

fn write_skill_origin(dir: &Path, origin: &SkillOrigin) -> Result<(), String> {
    let mut b = serde_json::to_vec_pretty(origin).map_err(|e| e.to_string())?;
    b.push(b'\n');
    let path = dir.join(SKILL_ORIGIN_FILE_NAME);
    std::fs::write(&path, &b).map_err(|e| e.to_string())?;
    let _ = paths::chmod_0600(&path);
    Ok(())
}

fn parse_skill_frontmatter(bytes: &[u8]) -> (String, String) {
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(8192)]);
    let mut name = String::new();
    let mut desc = String::new();
    let mut in_front = false;
    for (i, raw_line) in text.lines().take(60).enumerate() {
        let line = raw_line.trim();
        if i == 0 {
            if line != "---" {
                return (String::new(), String::new());
            }
            in_front = true;
            continue;
        }
        if line == "---" && in_front {
            break;
        }
        if let Some(rest) = line.strip_prefix("name:") {
            if name.is_empty() {
                name = rest.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
            }
        }
        if let Some(rest) = line.strip_prefix("description:") {
            if desc.is_empty() {
                let v = rest.trim().trim_matches(|c| c == '"' || c == '\'');
                if !matches!(v, ">" | "|" | ">-" | "|-") {
                    desc = v.to_string();
                }
            }
        }
    }
    (name, desc)
}

fn skill_description(dir: &Path) -> String {
    let Ok(bytes) = std::fs::read(dir.join("SKILL.md")) else {
        return String::new();
    };
    parse_skill_frontmatter(&bytes).1
}

fn normalize_skill_name(preferred: &str, fallback: &str) -> String {
    for cand in [preferred, fallback] {
        let mut s = String::new();
        let mut last_dash = false;
        for ch in cand.trim().chars() {
            if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
                s.push(ch);
                last_dash = false;
            } else if !last_dash {
                s.push('-');
                last_dash = true;
            }
        }
        let trimmed = s.trim_matches(|c| c == '.' || c == '-' || c == '_');
        let capped: String = trimmed.chars().take(64).collect();
        if is_valid_skill_name(&capped) {
            return capped;
        }
    }
    String::new()
}

// ---------------------------------------------------------------------------
// Built-in multimodal skill (mirroring internal/agent/skills_builtin.go)
// ---------------------------------------------------------------------------

pub fn render_builtin_multimodal_skill_md(base_url: &str, has_api_key: bool) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let base = if base.is_empty() {
        "http://127.0.0.1:8399"
    } else {
        base
    };
    let (auth_line, auth_note) = if has_api_key {
        (
            " \\\n  -H \"Authorization: Bearer $LAPWING_API_KEY\"",
            "Gateway API key auth is enabled — export `LAPWING_API_KEY` in your shell before running curl commands (never hardcode secrets in project files).",
        )
    } else {
        ("", "No gateway API key is currently required on localhost.")
    };

    format!(
        "---\n\
name: {BUILTIN_MULTIMODAL_SKILL_NAME}\n\
description: {BUILTIN_MULTIMODAL_SKILL_DESCRIPTION}\n\
---\n\n\
# OpenLapwing Multimodal Generation Skill\n\n\
Use this skill whenever the user asks to generate images, icons, illustrations, speech/voiceovers (TTS), transcribe audio files (STT), compose music, or generate videos using the local OpenLapwing gateway (`{base}`).\n\n\
## Golden Rules\n\n\
1. **Discover real models first**: Never guess vendor model IDs. Start with `model: \"auto\"` or query `list_models` / `GET {base}/v1/models` to see ready models and custom multimodal routes (such as `image-fast`).\n\
2. **Prefer the `lapwing` MCP server when available**: If the `lapwing` MCP tools are exposed in this session, call them directly instead of shelling out to `curl`.\n\
3. **Save outputs into the workspace**: Download returned `/v1/media/{{id}}` or `/v1/tasks/{{id}}/content` files into a clear path inside the user's workspace and report the exact file path.\n\
4. **Poll async tasks cleanly**: Video (and some music) jobs return `status: \"queued\"` or `\"in_progress\"` with a `task_id`. Poll every 3–5 seconds until `completed` or `failed`.\n\n\
## Option 1: Using Built-in `lapwing` MCP Tools (Recommended)\n\n\
MCP endpoint: `{base}/mcp` (enable the built-in `lapwing` row in OpenLapwing → MCP Server).\n\n\
- `list_models` — Pass `{{}}` or `{{\"modality\":\"image\"|\"audio_tts\"|\"audio_stt\"|\"music\"|\"video\"}}` to list ready models and custom routes.\n\
- `generate_image` — Args: `{{\"prompt\":\"...\",\"model\":\"auto\",\"size\":\"1024x1024\"}}` (optional: `aspect_ratio`, `quality`, `negative_prompt`, `n`, `provider`).\n\
- `generate_speech` — Args: `{{\"text\":\"...\",\"model\":\"auto\",\"voice\":\"alloy\",\"format\":\"mp3\",\"speed\":1.0}}`.\n\
- `transcribe_audio` — Args: `{{\"file_path\":\"/abs/path/to/audio.wav\",\"model\":\"auto\",\"language\":\"en\"}}` (or pass public `audio_url`).\n\
- `generate_music` — Args: `{{\"prompt\":\"...\",\"model\":\"auto\",\"duration\":30,\"instrumental\":false}}` (optional: `title`, `style`, `lyrics`, `negative_prompt`).\n\
- `generate_video` — Args: `{{\"prompt\":\"...\",\"model\":\"auto\",\"duration\":5,\"aspect_ratio\":\"16:9\"}}` → returns `task_id`.\n\
- `get_media_task` — Args: `{{\"task_id\":\"...\"}}` → poll until `status == \"completed\"`, then download the returned `resource_url` (`/v1/media/...`) or `content_url` (`/v1/tasks/{{id}}/content`) asset.\n\n\
## Option 2: Direct Local HTTP API (`curl` Fallback)\n\n\
{auth_note}\n\n\
### 1. List available models & routes\n```bash\ncurl -s {base}/v1/models{auth_line}\n```\n\n\
### 2. Generate an image\n```bash\ncurl -s {base}/v1/images/generations \\\n  -H \"Content-Type: application/json\"{auth_line} \\\n  -d '{{\"model\":\"auto\",\"prompt\":\"A minimalist purple lapwing icon on white background\",\"size\":\"1024x1024\"}}'\n```\n\n\
### 3. Text-to-Speech (TTS)\n```bash\ncurl -s {base}/v1/audio/speech \\\n  -H \"Content-Type: application/json\"{auth_line} \\\n  -d '{{\"model\":\"auto\",\"input\":\"Hello from OpenLapwing\",\"voice\":\"alloy\",\"response_format\":\"mp3\"}}' \\\n  --output speech.mp3\n```\n\n\
### 4. Audio Transcription (STT)\n```bash\ncurl -s {base}/v1/audio/transcriptions{auth_line} \\\n  -F \"model=auto\" \\\n  -F \"file=@sample.wav\"\n```\n\n\
### 5. Music Generation\n```bash\ncurl -s {base}/v1/audio/music \\\n  -H \"Content-Type: application/json\"{auth_line} \\\n  -d '{{\"model\":\"auto\",\"prompt\":\"Warm lo-fi synth coding track\",\"duration\":30}}'\n```\n\n\
### 6. Video Generation (Async)\n```bash\n# Step A: submit job and capture id\ncurl -s {base}/v1/videos \\\n  -H \"Content-Type: application/json\"{auth_line} \\\n  -d '{{\"model\":\"auto\",\"prompt\":\"A sleek purple bird gliding above misty peaks\",\"duration\":5,\"aspect_ratio\":\"16:9\"}}'\n\n# Step B: poll status until completed\ncurl -s {base}/v1/tasks/<TASK_ID>{auth_line}\n\n# Step C: download finished video\ncurl -sL {base}/v1/tasks/<TASK_ID>/content{auth_line} --output video.mp4\n```\n"
    )
}

pub fn ensure_builtin_multimodal_skill(base_url: &str, has_api_key: bool) -> Result<PathBuf, String> {
    let dir = lapwing_skills_dir().join(BUILTIN_MULTIMODAL_SKILL_NAME);
    let content = render_builtin_multimodal_skill_md(base_url, has_api_key);
    let _g = skill_lock().lock().unwrap_or_else(|e| e.into_inner());
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let md_path = dir.join("SKILL.md");
    let same = std::fs::read(&md_path)
        .map(|existing| existing == content.as_bytes())
        .unwrap_or(false);
    if !same {
        let tmp = dir.join("SKILL.md.tmp");
        std::fs::write(&tmp, content.as_bytes()).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &md_path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e.to_string()
        })?;
        let now = now_unix();
        let installed_at = read_skill_origin(&dir)
            .map(|o| o.installed_at)
            .filter(|&t| t > 0)
            .unwrap_or(now);
        let _ = write_skill_origin(
            &dir,
            &SkillOrigin {
                origin_type: "builtin".into(),
                installed_at,
                updated_at: now,
                ..Default::default()
            },
        );
    }
    Ok(dir)
}

// ---------------------------------------------------------------------------
// Scanning, linking, unlinking, relinking
// ---------------------------------------------------------------------------

fn annotate_skill_cells(info: &mut SkillInfo) {
    let mut real_paths: HashMap<String, PathBuf> = HashMap::new();
    for (id, c) in &info.cells {
        if !c.present || c.broken {
            continue;
        }
        if let Ok(r) = std::fs::canonicalize(&c.path) {
            real_paths.insert(id.clone(), r);
        }
    }
    let mut best_dep_id = String::new();
    let mut best_dep_count = 0usize;
    let keys: Vec<String> = info.cells.keys().cloned().collect();
    for id in &keys {
        let c = info.cells.get(id).cloned().unwrap_or_default();
        if !c.present || c.broken || c.kind != "dir" {
            continue;
        }
        let Some(own) = real_paths.get(id) else {
            continue;
        };
        let mut deps = Vec::new();
        for (oid, oc) in &info.cells {
            if oid != id
                && oc.present
                && !oc.broken
                && oc.kind == "symlink"
                && real_paths.get(oid) == Some(own)
            {
                deps.push(oid.clone());
            }
        }
        deps.sort();
        if deps.len() > best_dep_count {
            best_dep_count = deps.len();
            best_dep_id = id.clone();
        }
        if let Some(cell) = info.cells.get_mut(id) {
            cell.dependents = deps;
        }
    }
    if skill_managed_by(&info.source).is_empty() && !best_dep_id.is_empty() {
        if let Some(c) = info.cells.get(&best_dep_id) {
            info.source = c.path.clone();
        }
    }
    let src_real = std::fs::canonicalize(&info.source).ok();
    for id in &keys {
        if let Some(c) = info.cells.get_mut(id) {
            if !c.present || c.broken || c.kind != "dir" {
                continue;
            }
            let own = real_paths.get(id);
            if (src_real.is_some() && own == src_real.as_ref()) || !c.dependents.is_empty() {
                c.is_source = true;
            } else if !info.source.is_empty() {
                c.is_copy = true;
            }
        }
    }
}

pub fn scan_skills() -> (Vec<SkillAgent>, Vec<SkillInfo>) {
    let mut agents = Vec::new();
    let mut by_name: BTreeMap<String, SkillInfo> = BTreeMap::new();

    for &id in supported_skill_agents() {
        let dir = skills_dir(id).unwrap_or_default();
        let detected = dir.parent().map(|p| p.is_dir()).unwrap_or(false);
        agents.push(SkillAgent {
            id: id.into(),
            name: skill_agent_name(id).into(),
            dir: dir.to_string_lossy().into_owned(),
            detected,
        });
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for ent in entries.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if !is_valid_skill_name(&name) {
                continue;
            }
            let p = dir.join(&name);
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            let mut cell = SkillCell {
                present: true,
                kind: "dir".into(),
                path: p.to_string_lossy().into_owned(),
                ..Default::default()
            };
            let mut resolved = p.clone();
            if meta.file_type().is_symlink() {
                cell.kind = "symlink".into();
                cell.target = std::fs::read_link(&p)
                    .map(|t| t.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match std::fs::canonicalize(&p) {
                    Ok(r) => resolved = r,
                    Err(_) => cell.broken = true,
                }
            } else if !meta.is_dir() {
                continue;
            }
            if !cell.broken && !resolved.join("SKILL.md").is_file() {
                continue;
            }
            let info = by_name.entry(name.clone()).or_insert_with(|| SkillInfo {
                name: name.clone(),
                description: String::new(),
                source: String::new(),
                managed_by: String::new(),
                builtin: false,
                origin: None,
                cells: BTreeMap::new(),
            });
            info.cells.insert(id.into(), cell.clone());
            if !cell.broken {
                let res_str = resolved.to_string_lossy().into_owned();
                if info.source.is_empty()
                    || (cell.kind == "symlink"
                        && skill_managed_by(&info.source).is_empty()
                        && !skill_managed_by(&res_str).is_empty())
                {
                    info.source = res_str;
                }
                if info.description.is_empty() {
                    info.description = skill_description(&resolved);
                }
            }
        }
    }

    let lw_dir = lapwing_skills_dir();
    if let Ok(entries) = std::fs::read_dir(&lw_dir) {
        for ent in entries.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if !is_valid_skill_name(&name) {
                continue;
            }
            let p = lw_dir.join(&name);
            if !p.is_dir() || !p.join("SKILL.md").is_file() {
                continue;
            }
            let info = by_name.entry(name.clone()).or_insert_with(|| SkillInfo {
                name: name.clone(),
                description: String::new(),
                source: String::new(),
                managed_by: String::new(),
                builtin: false,
                origin: None,
                cells: BTreeMap::new(),
            });
            if info.source.is_empty() || skill_managed_by(&info.source).is_empty() {
                info.source = p.to_string_lossy().into_owned();
            }
            if info.description.is_empty() {
                info.description = skill_description(&p);
            }
            if let Some(origin) = read_skill_origin(&p) {
                info.origin = Some(origin);
            }
        }
    }

    let mut out = Vec::with_capacity(by_name.len());
    for (_, mut info) in by_name {
        info.managed_by = skill_managed_by(&info.source).into();
        if info.origin.is_none() && info.managed_by == "lapwing" {
            info.origin = read_skill_origin(Path::new(&info.source));
        }
        for &id in supported_skill_agents() {
            info.cells.entry(id.into()).or_default();
        }
        annotate_skill_cells(&mut info);
        out.push(info);
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    (agents, out)
}

pub fn scan_skills_with_builtin(base_url: &str, has_api_key: bool) -> (Vec<SkillAgent>, Vec<SkillInfo>) {
    let md_path = lapwing_skills_dir()
        .join(BUILTIN_MULTIMODAL_SKILL_NAME)
        .join("SKILL.md");
    if md_path.exists() {
        let _ = ensure_builtin_multimodal_skill(base_url, has_api_key);
    }
    let (agents, mut skills) = scan_skills();
    let builtin = if let Some(pos) = skills
        .iter()
        .position(|s| s.name == BUILTIN_MULTIMODAL_SKILL_NAME)
    {
        let mut b = skills.remove(pos);
        b.builtin = true;
        if b.managed_by.is_empty() {
            b.managed_by = "lapwing".into();
        }
        if b.description.is_empty() {
            b.description = BUILTIN_MULTIMODAL_SKILL_DESCRIPTION.into();
        }
        b
    } else {
        let mut cells = BTreeMap::new();
        for a in &agents {
            cells.insert(a.id.clone(), SkillCell::default());
        }
        SkillInfo {
            name: BUILTIN_MULTIMODAL_SKILL_NAME.into(),
            description: BUILTIN_MULTIMODAL_SKILL_DESCRIPTION.into(),
            source: lapwing_skills_dir()
                .join(BUILTIN_MULTIMODAL_SKILL_NAME)
                .to_string_lossy()
                .into_owned(),
            managed_by: "lapwing".into(),
            builtin: true,
            origin: Some(SkillOrigin {
                origin_type: "builtin".into(),
                ..Default::default()
            }),
            cells,
        }
    };
    let mut out = Vec::with_capacity(skills.len() + 1);
    out.push(builtin);
    out.extend(skills);
    (agents, out)
}

fn copy_skill_dir_recursive(
    root: &Path,
    cur: &Path,
    dst_root: &Path,
    files: &mut usize,
    total_bytes: &mut usize,
) -> Result<(), String> {
    let entries = std::fs::read_dir(cur).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dst_root).map_err(|e| e.to_string())?;
    for ent in entries.flatten() {
        let src_path = ent.path();
        let meta = match std::fs::symlink_metadata(&src_path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        // Never follow symlinks or read FIFOs/devices.
        if meta.file_type().is_symlink() {
            continue;
        }
        let Ok(rel) = src_path.strip_prefix(root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str == SKILL_ORIGIN_FILE_NAME
            || rel_str.starts_with(&format!("{SKILL_ORIGIN_FILE_NAME}/"))
        {
            continue;
        }
        let target = dst_root.join(rel);
        if meta.is_dir() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if name == ".git" || name == "node_modules" {
                continue;
            }
            std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
            copy_skill_dir_recursive(root, &src_path, dst_root, files, total_bytes)?;
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        *files += 1;
        if *files > MAX_SKILL_FILES_PER_SKILL {
            return Err(format!(
                "skill directory exceeds {MAX_SKILL_FILES_PER_SKILL} file limit"
            ));
        }
        if let Some(p) = target.parent() {
            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let mut inp = std::fs::File::open(&src_path).map_err(|e| e.to_string())?;
        let mut out = std::fs::File::create(&target).map_err(|e| e.to_string())?;
        let mut buf = [0u8; 8192];
        loop {
            let n = inp.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            *total_bytes += n;
            if *total_bytes > MAX_SKILL_UNPACKED_BYTES {
                return Err(format!(
                    "skill directory exceeds {} MiB size limit",
                    MAX_SKILL_UNPACKED_BYTES >> 20
                ));
            }
            out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perm = (meta.permissions().mode() & 0o755) | 0o600;
            let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(perm));
        }
    }
    Ok(())
}

fn remove_symlink(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::remove_file(path)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink_dir() {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::remove_file(path)
    }
}

fn copy_skill_dir(src: &Path, dst: &Path) -> Result<(), String> {
    let mut files = 0usize;
    let mut bytes = 0usize;
    copy_skill_dir_recursive(src, src, dst, &mut files, &mut bytes)
}

fn create_symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst)
    }
    #[cfg(windows)]
    {
        let is_dir = src.is_dir();
        let res = if is_dir {
            std::os::windows::fs::symlink_dir(src, dst)
        } else {
            std::os::windows::fs::symlink_file(src, dst)
        };
        match res {
            Ok(()) => Ok(()),
            // ERROR_PRIVILEGE_NOT_HELD (1314): Developer Mode / elevation is off.
            // Fall back to copying the skill so enabling skills still works on Windows.
            Err(e) if e.raw_os_error() == Some(1314) => {
                if is_dir {
                    copy_skill_dir(src, dst)
                        .map_err(|msg| std::io::Error::new(std::io::ErrorKind::Other, msg))
                } else {
                    std::fs::copy(src, dst).map(|_| ())
                }
            }
            Err(e) => Err(e),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (src, dst);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symlinks not supported on this platform",
        ))
    }
}

fn backup_skill_to_archive(src: &Path, tag: &str) -> Result<(), String> {
    let backup_dir = private_dir().join("skill-backups");
    std::fs::create_dir_all(&backup_dir).map_err(|e| e.to_string())?;
    let _ = paths::chmod(&backup_dir, 0o700);
    let bak = backup_dir.join(format!("{tag}-{}", now_nanos()));
    if std::fs::rename(src, &bak).is_ok() {
        return Ok(());
    }
    copy_skill_dir(src, &bak)?;
    std::fs::remove_dir_all(src).map_err(|e| e.to_string())
}

fn enable_skill(name: &str, agent_id: &str) -> Result<(), SkillError> {
    if !is_valid_skill_name(name) {
        return Err(SkillError::BadRequest(format!("invalid skill name {name:?}")));
    }
    let dir = skills_dir(agent_id)
        .ok_or_else(|| SkillError::BadRequest(format!("unsupported agent {agent_id:?}")))?;
    let _g = skill_lock().lock().unwrap_or_else(|e| e.into_inner());
    let (_, skills) = scan_skills();
    let Some(info) = skills.iter().find(|s| s.name == name) else {
        return Err(SkillError::BadRequest(format!("skill {name:?} not found")));
    };
    if info.source.is_empty() {
        return Err(SkillError::BadRequest(format!("skill {name:?} not found")));
    }
    if let Some(c) = info.cells.get(agent_id) {
        if c.present && !c.broken {
            return Ok(());
        }
    }
    let dest = dir.join(name);
    if std::fs::symlink_metadata(&dest).is_ok() {
        return Err(SkillError::Conflict(format!(
            "destination already exists: {}",
            dest.to_string_lossy()
        )));
    }
    std::fs::create_dir_all(&dir).map_err(|e| SkillError::BadRequest(e.to_string()))?;
    let src_path = Path::new(&info.source);
    if let Err(link_err) = create_symlink(src_path, &dest) {
        if let Err(copy_err) = copy_skill_dir(src_path, &dest) {
            let _ = std::fs::remove_dir_all(&dest);
            return Err(SkillError::BadRequest(format!(
                "link failed ({link_err}) and copy failed ({copy_err})"
            )));
        }
    }
    Ok(())
}

fn disable_skill(name: &str, agent_id: &str, confirm: bool) -> Result<(), SkillError> {
    if !is_valid_skill_name(name) {
        return Err(SkillError::BadRequest(format!("invalid skill name {name:?}")));
    }
    let dir = skills_dir(agent_id)
        .ok_or_else(|| SkillError::BadRequest(format!("unsupported agent {agent_id:?}")))?;
    let _g = skill_lock().lock().unwrap_or_else(|e| e.into_inner());
    let dest = dir.join(name);
    let meta = match std::fs::symlink_metadata(&dest) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(SkillError::BadRequest(e.to_string())),
    };
    if meta.file_type().is_symlink() {
        return remove_symlink(&dest).map_err(|e| SkillError::BadRequest(e.to_string()));
    }
    if !confirm {
        return Err(SkillError::IsRealDir);
    }
    backup_skill_to_archive(&dest, &format!("{agent_id}-{name}"))
        .map_err(SkillError::BadRequest)
}

fn relink_skill(name: &str, agent_id: &str) -> Result<(), SkillError> {
    if !is_valid_skill_name(name) {
        return Err(SkillError::BadRequest(format!("invalid skill name {name:?}")));
    }
    let dir = skills_dir(agent_id)
        .ok_or_else(|| SkillError::BadRequest(format!("unsupported agent {agent_id:?}")))?;
    let _g = skill_lock().lock().unwrap_or_else(|e| e.into_inner());
    let (_, skills) = scan_skills();
    let Some(info) = skills.iter().find(|s| s.name == name) else {
        return Err(SkillError::BadRequest(format!(
            "skill {name:?} has no valid source folder to link to"
        )));
    };
    if info.source.is_empty() {
        return Err(SkillError::BadRequest(format!(
            "skill {name:?} has no valid source folder to link to"
        )));
    }
    let Some(cell) = info.cells.get(agent_id) else {
        return Err(SkillError::BadRequest(format!(
            "skill {name:?} is not present in {}",
            skill_agent_name(agent_id)
        )));
    };
    if !cell.present {
        return Err(SkillError::BadRequest(format!(
            "skill {name:?} is not present in {}",
            skill_agent_name(agent_id)
        )));
    }
    if cell.kind == "symlink" && !cell.broken {
        if let (Ok(r), Ok(sr)) = (
            std::fs::canonicalize(&cell.path),
            std::fs::canonicalize(&info.source),
        ) {
            if r == sr {
                return Ok(());
            }
        }
    }
    if cell.kind == "dir" && cell.is_source && !cell.is_copy {
        return Err(SkillError::BadRequest(format!(
            "skill {name:?} in {} is already the source folder",
            skill_agent_name(agent_id)
        )));
    }

    let dest = dir.join(name);
    let meta = std::fs::symlink_metadata(&dest).map_err(|e| SkillError::BadRequest(e.to_string()))?;
    let src_path = Path::new(&info.source);
    if meta.file_type().is_symlink() {
        let old_target = std::fs::read_link(&dest).ok();
        remove_symlink(&dest).map_err(|e| SkillError::BadRequest(e.to_string()))?;
        if let Err(e) = create_symlink(src_path, &dest) {
            if let Some(old) = old_target {
                let _ = create_symlink(&old, &dest);
            }
            return Err(SkillError::BadRequest(format!("failed to create symlink: {e}")));
        }
        return Ok(());
    }

    let backup_dir = private_dir().join("skill-backups");
    std::fs::create_dir_all(&backup_dir).map_err(|e| SkillError::BadRequest(e.to_string()))?;
    let _ = paths::chmod(&backup_dir, 0o700);
    let bak = backup_dir.join(format!("{agent_id}-{name}-relink-{}", now_nanos()));
    let moved = if std::fs::rename(&dest, &bak).is_ok() {
        true
    } else {
        copy_skill_dir(&dest, &bak).map_err(SkillError::BadRequest)?;
        std::fs::remove_dir_all(&dest).map_err(|e| SkillError::BadRequest(e.to_string()))?;
        false
    };
    if let Err(e) = create_symlink(src_path, &dest) {
        if moved {
            let _ = std::fs::rename(&bak, &dest);
        } else {
            let _ = copy_skill_dir(&bak, &dest);
        }
        return Err(SkillError::BadRequest(format!(
            "symlinks are unavailable on this system ({e}); original copy restored"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// GitHub source parsing & SSRF-safe HTTP helpers
// ---------------------------------------------------------------------------

fn is_github_repo_slug(s: &str) -> bool {
    let trimmed = s.trim().trim_matches('/');
    let mut parts = trimmed.split('/');
    let Some(owner) = parts.next() else { return false };
    let Some(repo) = parts.next() else { return false };
    if parts.next().is_some() {
        return false;
    }
    if owner.is_empty() || repo.is_empty() || owner.contains('.') || owner == ".." || repo == ".." {
        return false;
    }
    let valid_seg = |seg: &str| {
        seg.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-')
    };
    valid_seg(owner) && valid_seg(repo)
}

pub fn parse_github_source(input: &str) -> Result<(String, String, String), String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err("GitHub repository is required (e.g. owner/repo)".into());
    }
    if raw.starts_with("http://") || raw.starts_with("https://") {
        let u = reqwest::Url::parse(raw)
            .map_err(|_| "only github.com URLs or owner/repo shorthand are supported".to_string())?;
        let host = u.host_str().unwrap_or("");
        if !host.eq_ignore_ascii_case("github.com") {
            return Err("only github.com URLs or owner/repo shorthand are supported".into());
        }
        let segs: Vec<&str> = u.path().trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
        if segs.len() < 2 {
            return Err("GitHub URL must include owner and repository".into());
        }
        let owner = segs[0];
        let repo_name = segs[1].strip_suffix(".git").unwrap_or(segs[1]);
        let repo = format!("{owner}/{repo_name}");
        if !is_github_repo_slug(&repo) {
            return Err(format!("invalid GitHub repository {repo:?}"));
        }
        let mut ref_name = String::new();
        let mut subpath = String::new();
        if segs.len() >= 4 && (segs[2] == "tree" || segs[2] == "blob") {
            ref_name = segs[3].to_string();
            if segs.len() > 4 {
                let mut sub = clean_posix_path(&segs[4..].join("/"));
                if segs[2] == "blob"
                    && sub
                        .rsplit('/')
                        .next()
                        .map(|b| b.eq_ignore_ascii_case("SKILL.md"))
                        .unwrap_or(false)
                {
                    if let Some(pos) = sub.rfind('/') {
                        sub.truncate(pos);
                    } else {
                        sub.clear();
                    }
                }
                if sub != "." && !sub.is_empty() && !sub.starts_with("..") {
                    subpath = sub.trim_start_matches('/').to_string();
                }
            }
        }
        return Ok((repo, ref_name, subpath));
    }

    let cleaned = raw.trim_matches('/');
    let cleaned = cleaned.strip_prefix("github.com/").unwrap_or(cleaned);
    let segs: Vec<&str> = cleaned.split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() < 2 {
        return Err("expected owner/repo or a https://github.com/owner/repo URL".into());
    }
    let owner = segs[0];
    let mut repo_seg = segs[1];
    let mut ref_name = String::new();
    if let Some(at) = repo_seg.find('@') {
        if at > 0 {
            ref_name = repo_seg[at + 1..].trim().to_string();
            repo_seg = &repo_seg[..at];
        }
    }
    repo_seg = repo_seg.strip_suffix(".git").unwrap_or(repo_seg);
    let repo = format!("{owner}/{repo_seg}");
    if !is_github_repo_slug(&repo) {
        return Err(format!("invalid GitHub repository {repo:?}"));
    }
    let mut subpath = String::new();
    if segs.len() > 2 {
        let sub = clean_posix_path(&segs[2..].join("/"));
        if sub != "." && !sub.is_empty() && !sub.starts_with("..") {
            subpath = sub.trim_start_matches('/').to_string();
        }
    }
    Ok((repo, ref_name, subpath))
}

fn clean_posix_path(raw: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if let Some(last) = parts.last() {
                    if *last != ".." {
                        parts.pop();
                        continue;
                    }
                }
                parts.push("..");
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn query_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn ipv4_in_cidr(ip: Ipv4Addr, network: [u8; 4], prefix_len: u8) -> bool {
    let mask = if prefix_len == 0 {
        0
    } else {
        !0u32 << (32 - prefix_len)
    };
    (u32::from(ip) & mask) == (u32::from(Ipv4Addr::from(network)) & mask)
}

fn is_blocked_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || ipv4_in_cidr(v4, [0, 0, 0, 0], 8)
                || ipv4_in_cidr(v4, [100, 64, 0, 0], 10)
                || ipv4_in_cidr(v4, [169, 254, 0, 0], 16)
                || ipv4_in_cidr(v4, [240, 0, 0, 0], 4)
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_public_ip(IpAddr::V4(mapped));
            }
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00
                || (seg[0] & 0xffc0) == 0xfe80
                || (seg[0] == 0x0064 && seg[1] == 0xff9b)
                || v6 == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254)
        }
    }
}

fn build_allowlist_client(timeout: Duration, allowed_hosts: &'static [&'static str]) -> Result<reqwest::Client, String> {
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many redirects");
        }
        if attempt.url().scheme() != "https" {
            return attempt.error("blocked non-HTTPS redirect");
        }
        let host = attempt
            .url()
            .host_str()
            .unwrap_or("")
            .trim_matches(|c| c == '[' || c == ']')
            .to_ascii_lowercase();
        if !allowed_hosts.iter().any(|h| *h == host) {
            return attempt.error("blocked redirect to untrusted host");
        }
        if let Ok(ip) = host.parse::<IpAddr>() {
            if is_blocked_public_ip(ip) {
                return attempt.error("blocked private IP redirect");
            }
        }
        attempt.follow()
    });
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(policy)
        .build()
        .map_err(|e| e.to_string())
}

pub async fn search_skills_registry(query: &str, limit_in: usize) -> Result<Vec<SkillSearchHit>, String> {
    let q = if query.trim().is_empty() {
        "skill"
    } else {
        query.trim()
    };
    let limit = if limit_in == 0 || limit_in > 40 {
        20
    } else {
        limit_in
    };
    let endpoint = format!(
        "{}/api/search?q={}&limit={}",
        SKILLS_REGISTRY_BASE_URL.trim_end_matches('/'),
        query_escape(q),
        limit
    );
    let valid = mcp::validate_external_https_url(&endpoint, false).await?;
    let client = build_allowlist_client(Duration::from_secs(15), &["skills.sh"])?;
    let resp = client
        .get(valid)
        .header("Accept", "application/json")
        .header("User-Agent", "OpenLapwing/1.0")
        .send()
        .await
        .map_err(|e| format!("failed to reach skills.sh: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("skills.sh returned HTTP {}", status.as_u16()));
    }
    let body = resp.bytes().await.map_err(|e| e.to_string())?;
    if body.len() > 4 << 20 {
        return Err("skills.sh response exceeds size limit".into());
    }
    let parsed: Value = serde_json::from_slice(&body)
        .map_err(|e| format!("invalid skills.sh response: {e}"))?;
    let mut out = Vec::new();
    if let Some(arr) = parsed.get("skills").and_then(|v| v.as_array()) {
        for it in arr {
            let id = it.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let skill_id = it.get("skillId").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let mut name = it.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if name.is_empty() {
                name = skill_id.trim().to_string();
            }
            if name.is_empty() {
                continue;
            }
            let source = it.get("source").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let installs = it.get("installs").and_then(|v| v.as_i64()).unwrap_or(0);
            let installable = is_github_repo_slug(&source);
            out.push(SkillSearchHit {
                id,
                name,
                source,
                skill_id,
                installs,
                installable,
            });
        }
    }
    Ok(out)
}

async fn fetch_github_zipball(repo: &str, ref_name: &str) -> Result<Vec<u8>, String> {
    if !is_github_repo_slug(repo) {
        return Err(format!("invalid GitHub repo {repo:?}"));
    }
    let mut url_str = format!(
        "{}/repos/{}/zipball",
        GITHUB_API_BASE_URL.trim_end_matches('/'),
        repo
    );
    if !ref_name.trim().is_empty() {
        url_str.push('/');
        url_str.push_str(&query_escape(ref_name.trim()));
    }
    let valid = mcp::validate_external_https_url(&url_str, false).await?;
    let client = build_allowlist_client(
        Duration::from_secs(45),
        &[
            "api.github.com",
            "codeload.github.com",
            "github.com",
            "objects.githubusercontent.com",
        ],
    )?;
    let resp = client
        .get(valid)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "OpenLapwing/1.0")
        .send()
        .await
        .map_err(|e| format!("failed to download {repo}: {e}"))?;
    let status = resp.status();
    if status.as_u16() == 404 {
        return Err(format!(
            "GitHub repository {repo:?} (ref {ref_name:?}) not found or private"
        ));
    }
    if !status.is_success() {
        return Err(format!("GitHub returned HTTP {} for {repo}", status.as_u16()));
    }
    use futures_util::StreamExt;
    let mut stream = resp.bytes_stream();
    let mut data = Vec::new();
    while let Some(chunk) = stream.next().await {
        let b = chunk.map_err(|e| e.to_string())?;
        if data.len() + b.len() > MAX_SKILL_ZIP_BYTES {
            return Err(format!(
                "repository archive exceeds {} MiB limit",
                MAX_SKILL_ZIP_BYTES >> 20
            ));
        }
        data.extend_from_slice(&b);
    }
    Ok(data)
}

// ---------------------------------------------------------------------------
// Pure-Rust ZIP reader (STORED=0 + DEFLATE=8) with strict bounds & zip-slip guard
// ---------------------------------------------------------------------------

struct ZipEntryMeta {
    name: String,
    compression_method: u16,
    compressed_size: usize,
    local_header_offset: usize,
    is_symlink: bool,
    is_dir: bool,
}

fn read_u16_le(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32_le(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn parse_zip_directory(data: &[u8]) -> Result<Vec<ZipEntryMeta>, String> {
    if data.len() < 22 {
        return Err("invalid ZIP archive: too short".into());
    }
    // Locate EOCD signature (0x06054b50) searching backwards up to 65535 + 22 bytes.
    let search_start = data.len().saturating_sub(65535 + 22);
    let mut eocd_off = None;
    for i in (search_start..=data.len() - 22).rev() {
        if data[i..i + 4] == [0x50, 0x4b, 0x05, 0x06] {
            eocd_off = Some(i);
            break;
        }
    }
    let eocd = eocd_off.ok_or_else(|| "invalid ZIP archive: EOCD not found".to_string())?;
    let total_entries = read_u16_le(data, eocd + 10).unwrap_or(0) as usize;
    if total_entries > MAX_ZIP_ARCHIVE_ENTRIES {
        return Err(format!(
            "ZIP archive contains too many entries ({total_entries} > {MAX_ZIP_ARCHIVE_ENTRIES})"
        ));
    }
    let cd_size = read_u32_le(data, eocd + 12).ok_or("invalid ZIP EOCD")? as usize;
    let cd_offset = read_u32_le(data, eocd + 16).ok_or("invalid ZIP EOCD")? as usize;
    let cd_end = cd_offset.checked_add(cd_size).ok_or("ZIP central directory overflow")?;
    if cd_end > data.len() {
        return Err("invalid ZIP archive: truncated central directory".into());
    }

    let mut entries = Vec::with_capacity(total_entries);
    let mut pos = cd_offset;
    for _ in 0..total_entries {
        if pos + 46 > cd_end || data[pos..pos + 4] != [0x50, 0x4b, 0x01, 0x02] {
            return Err("invalid ZIP central directory entry".into());
        }
        let version_made_by = read_u16_le(data, pos + 4).unwrap_or(0);
        let method = read_u16_le(data, pos + 10).unwrap_or(0);
        let comp_size = read_u32_le(data, pos + 20).unwrap_or(0) as usize;
        let name_len = read_u16_le(data, pos + 28).unwrap_or(0) as usize;
        let extra_len = read_u16_le(data, pos + 30).unwrap_or(0) as usize;
        let comment_len = read_u16_le(data, pos + 32).unwrap_or(0) as usize;
        let ext_attr = read_u32_le(data, pos + 38).unwrap_or(0);
        let local_off = read_u32_le(data, pos + 42).unwrap_or(0) as usize;
        let name_end = pos + 46 + name_len;
        if name_end > cd_end {
            return Err("invalid ZIP filename bounds".into());
        }
        let name = String::from_utf8_lossy(&data[pos + 46..name_end]).into_owned();
        let unix_mode = ext_attr >> 16;
        let made_by_unix = (version_made_by >> 8) == 3;
        let is_symlink = made_by_unix && (unix_mode & 0o170000) == 0o120000;
        let is_dir = name.ends_with('/') || (made_by_unix && (unix_mode & 0o170000) == 0o040000);
        entries.push(ZipEntryMeta {
            name,
            compression_method: method,
            compressed_size: comp_size,
            local_header_offset: local_off,
            is_symlink,
            is_dir,
        });
        pos = name_end + extra_len + comment_len;
    }
    Ok(entries)
}

fn read_zip_entry_bytes(data: &[u8], entry: &ZipEntryMeta, max_out: usize) -> Result<Vec<u8>, String> {
    let lo = entry.local_header_offset;
    if lo + 30 > data.len() || data[lo..lo + 4] != [0x50, 0x4b, 0x03, 0x04] {
        return Err("invalid ZIP local file header".into());
    }
    let name_len = read_u16_le(data, lo + 26).unwrap_or(0) as usize;
    let extra_len = read_u16_le(data, lo + 28).unwrap_or(0) as usize;
    let payload_start = lo
        .checked_add(30 + name_len + extra_len)
        .ok_or("ZIP payload overflow")?;
    let payload_end = payload_start
        .checked_add(entry.compressed_size)
        .ok_or("ZIP payload end overflow")?;
    if payload_end > data.len() {
        return Err("invalid ZIP entry payload bounds".into());
    }
    let raw = &data[payload_start..payload_end];
    match entry.compression_method {
        0 => {
            if raw.len() > max_out {
                return Err("ZIP entry exceeds unpacked size limit".into());
            }
            Ok(raw.to_vec())
        }
        8 => inflate_raw(raw, max_out),
        other => Err(format!("unsupported ZIP compression method {other}")),
    }
}

// Compact RFC 1951 DEFLATE inflater with strict output size bound.
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit_buf: u64,
    bits: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, bit_buf: 0, bits: 0 }
    }
    fn fill(&mut self, need: u32) {
        while self.bits < need && self.pos < self.data.len() {
            self.bit_buf |= (self.data[self.pos] as u64) << self.bits;
            self.pos += 1;
            self.bits += 8;
        }
    }
    fn read_bits(&mut self, n: u32) -> Result<u32, String> {
        if n == 0 {
            return Ok(0);
        }
        self.fill(n);
        if self.bits < n {
            return Err("unexpected end of DEFLATE stream".into());
        }
        let val = (self.bit_buf & ((1u64 << n) - 1)) as u32;
        self.bit_buf >>= n;
        self.bits -= n;
        Ok(val)
    }
    fn align_byte(&mut self) {
        let drop = self.bits & 7;
        self.bit_buf >>= drop;
        self.bits -= drop;
    }
    fn read_bytes(&mut self, count: usize) -> Result<Vec<u8>, String> {
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            if self.bits >= 8 {
                out.push((self.bit_buf & 0xff) as u8);
                self.bit_buf >>= 8;
                self.bits -= 8;
            } else if self.pos < self.data.len() {
                out.push(self.data[self.pos]);
                self.pos += 1;
            } else {
                return Err("unexpected EOF in stored DEFLATE block".into());
            }
        }
        Ok(out)
    }
}

struct HuffTable {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl HuffTable {
    fn build(lengths: &[u8]) -> Result<Self, String> {
        let mut counts = [0u16; 16];
        for &l in lengths {
            if l as usize > 15 {
                return Err("invalid Huffman code length".into());
            }
            if l > 0 {
                counts[l as usize] += 1;
            }
        }
        let mut offsets = [0usize; 16];
        let mut sum = 0usize;
        for len in 1..=15 {
            offsets[len] = sum;
            sum += counts[len] as usize;
        }
        let mut symbols = vec![0u16; sum];
        for (sym, &l) in lengths.iter().enumerate() {
            if l > 0 {
                let idx = offsets[l as usize];
                symbols[idx] = sym as u16;
                offsets[l as usize] += 1;
            }
        }
        Ok(Self { counts, symbols })
    }

    fn decode(&self, br: &mut BitReader<'_>) -> Result<u16, String> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0usize;
        for len in 1..=15 {
            code |= br.read_bits(1)? as i32;
            let count = self.counts[len] as i32;
            if code - count < first {
                return self
                    .symbols
                    .get(index + (code - first) as usize)
                    .copied()
                    .ok_or_else(|| "Huffman decode out of bounds".into());
            }
            index += count as usize;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err("invalid Huffman code".into())
    }
}

fn inflate_raw(input: &[u8], max_out: usize) -> Result<Vec<u8>, String> {
    const LEN_BASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u32; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DIST_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u32; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];
    const CL_ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];

    let mut br = BitReader::new(input);
    let mut out = Vec::new();
    loop {
        let bfinal = br.read_bits(1)?;
        let btype = br.read_bits(2)?;
        if btype == 0 {
            br.align_byte();
            let lb = br.read_bytes(4)?;
            let len = u16::from_le_bytes([lb[0], lb[1]]) as usize;
            let nlen = u16::from_le_bytes([lb[2], lb[3]]);
            if len as u16 != !nlen {
                return Err("invalid stored DEFLATE block length".into());
            }
            if out.len() + len > max_out {
                return Err("DEFLATE output exceeds size limit".into());
            }
            out.extend_from_slice(&br.read_bytes(len)?);
        } else if btype == 1 || btype == 2 {
            let (lit_tab, dist_tab) = if btype == 1 {
                let mut lit_len = [0u8; 288];
                for x in &mut lit_len[0..144] { *x = 8; }
                for x in &mut lit_len[144..256] { *x = 9; }
                for x in &mut lit_len[256..280] { *x = 7; }
                for x in &mut lit_len[280..288] { *x = 8; }
                let dist_len = [5u8; 32];
                (HuffTable::build(&lit_len)?, HuffTable::build(&dist_len)?)
            } else {
                let hlit = br.read_bits(5)? as usize + 257;
                let hdist = br.read_bits(5)? as usize + 1;
                let hclen = br.read_bits(4)? as usize + 4;
                let mut cl_len = [0u8; 19];
                for i in 0..hclen {
                    cl_len[CL_ORDER[i]] = br.read_bits(3)? as u8;
                }
                let cl_tab = HuffTable::build(&cl_len)?;
                let mut lengths = Vec::with_capacity(hlit + hdist);
                while lengths.len() < hlit + hdist {
                    let sym = cl_tab.decode(&mut br)?;
                    if sym < 16 {
                        lengths.push(sym as u8);
                    } else if sym == 16 {
                        let prev = *lengths.last().ok_or("invalid repeat code")?;
                        let rep = br.read_bits(2)? as usize + 3;
                        for _ in 0..rep {
                            lengths.push(prev);
                        }
                    } else if sym == 17 {
                        let rep = br.read_bits(3)? as usize + 3;
                        lengths.resize(lengths.len() + rep, 0);
                    } else if sym == 18 {
                        let rep = br.read_bits(7)? as usize + 11;
                        lengths.resize(lengths.len() + rep, 0);
                    } else {
                        return Err("invalid code length symbol".into());
                    }
                }
                if lengths.len() < hlit + hdist {
                    return Err("truncated dynamic Huffman tables".into());
                }
                (
                    HuffTable::build(&lengths[..hlit])?,
                    HuffTable::build(&lengths[hlit..hlit + hdist])?,
                )
            };

            loop {
                let sym = lit_tab.decode(&mut br)?;
                if sym < 256 {
                    if out.len() + 1 > max_out {
                        return Err("DEFLATE output exceeds size limit".into());
                    }
                    out.push(sym as u8);
                } else if sym == 256 {
                    break;
                } else {
                    let lidx = (sym - 257) as usize;
                    if lidx >= LEN_BASE.len() {
                        return Err("invalid DEFLATE length symbol".into());
                    }
                    let length = LEN_BASE[lidx] as usize + br.read_bits(LEN_EXTRA[lidx])? as usize;
                    let dsym = dist_tab.decode(&mut br)? as usize;
                    if dsym >= DIST_BASE.len() {
                        return Err("invalid DEFLATE distance symbol".into());
                    }
                    let dist = DIST_BASE[dsym] as usize + br.read_bits(DIST_EXTRA[dsym])? as usize;
                    if dist == 0 || dist > out.len() {
                        return Err("invalid DEFLATE back-reference".into());
                    }
                    if out.len() + length > max_out {
                        return Err("DEFLATE output exceeds size limit".into());
                    }
                    for _ in 0..length {
                        let b = out[out.len() - dist];
                        out.push(b);
                    }
                }
            }
        } else {
            return Err("invalid DEFLATE block type".into());
        }
        if bfinal != 0 {
            break;
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// ZIP & local skill discovery / extraction
// ---------------------------------------------------------------------------

fn sanitize_zip_rel_path(raw: &str) -> Result<String, String> {
    let s = raw.replace('\\', "/");
    if s.starts_with('/') || s.contains(':') || s.contains('\0') {
        return Err(format!("unsafe archive path {raw:?}"));
    }
    let clean = clean_posix_path(&s);
    if clean == "." || clean.is_empty() {
        return Ok(String::new());
    }
    if clean == ".." || clean.starts_with("../") {
        return Err(format!("path traversal in archive: {raw:?}"));
    }
    Ok(clean)
}

fn detect_single_top_dir(entries: &[ZipEntryMeta]) -> String {
    let mut top = String::new();
    for e in entries {
        let Ok(clean) = sanitize_zip_rel_path(&e.name) else {
            continue;
        };
        if clean.is_empty() || clean.starts_with("__MACOSX") {
            continue;
        }
        let seg = if let Some(idx) = clean.find('/') {
            &clean[..idx]
        } else if !e.is_dir {
            return String::new();
        } else {
            &clean
        };
        if top.is_empty() {
            top = seg.to_string();
        } else if top != seg {
            return String::new();
        }
    }
    top
}

struct ZipSkillEntry<'a> {
    disc: DiscoveredSkill,
    files: Vec<(&'a ZipEntryMeta, String)>,
    prefix: String,
}

fn existing_installed_set() -> HashSet<String> {
    let (_, skills) = scan_skills();
    skills.into_iter().map(|s| s.name.to_ascii_lowercase()).collect()
}

fn scan_zip_for_skills<'a>(
    data: &'a [u8],
    entries: &'a [ZipEntryMeta],
    subpath_filter: &str,
) -> Result<(Vec<ZipSkillEntry<'a>>, String), String> {
    let top_dir = detect_single_top_dir(entries);
    let filter = subpath_filter.trim().trim_matches('/');

    let mut all: Vec<(&'a ZipEntryMeta, String)> = Vec::new();
    let mut skill_dirs: BTreeMap<String, &'a ZipEntryMeta> = BTreeMap::new();

    for e in entries {
        if e.is_symlink {
            continue;
        }
        let clean = sanitize_zip_rel_path(&e.name)?;
        if clean.is_empty() || clean.starts_with("__MACOSX") {
            continue;
        }
        let rel = if !top_dir.is_empty() {
            if clean == top_dir {
                continue;
            }
            clean
                .strip_prefix(&format!("{top_dir}/"))
                .unwrap_or(&clean)
                .to_string()
        } else {
            clean
        };
        if rel.is_empty() || e.is_dir {
            continue;
        }
        let base = rel.rsplit('/').next().unwrap_or(&rel);
        if base == "SKILL.md" {
            let dir = if let Some(idx) = rel.rfind('/') {
                rel[..idx].to_string()
            } else {
                String::new()
            };
            if !filter.is_empty() && dir != filter && !dir.starts_with(&format!("{filter}/")) {
                all.push((e, rel));
                continue;
            }
            let skip = dir.split('/').any(|seg| {
                !seg.is_empty() && (seg.starts_with('.') || seg == "node_modules")
            });
            let depth = if dir.is_empty() {
                0
            } else {
                dir.matches('/').count() + 1
            };
            if !skip && depth <= MAX_SKILL_SCAN_DEPTH {
                skill_dirs.insert(dir, e);
            }
        }
        all.push((e, rel));
    }

    if skill_dirs.is_empty() {
        return Err("no SKILL.md found in archive".into());
    }
    let installed = existing_installed_set();
    let mut out = Vec::with_capacity(skill_dirs.len());
    for (dir, sf) in skill_dirs {
        let md_bytes = read_zip_entry_bytes(data, sf, 16 * 1024).unwrap_or_default();
        let (fm_name, fm_desc) = parse_skill_frontmatter(&md_bytes);
        let fallback = if dir.is_empty() {
            top_dir.as_str()
        } else {
            dir.rsplit('/').next().unwrap_or(&dir)
        };
        let name = normalize_skill_name(&fm_name, fallback);
        if name.is_empty() {
            continue;
        }
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let matched: Vec<(&'a ZipEntryMeta, String)> = all
            .iter()
            .filter(|(_, rel)| dir.is_empty() || rel.starts_with(&prefix))
            .map(|(m, rel)| (*m, rel.clone()))
            .collect();
        out.push(ZipSkillEntry {
            disc: DiscoveredSkill {
                already_installed: installed.contains(&name.to_ascii_lowercase()),
                name,
                description: fm_desc,
                subpath: dir,
                file_count: matched.len(),
            },
            files: matched,
            prefix,
        });
    }
    if out.is_empty() {
        return Err("no valid skills found in archive".into());
    }
    Ok((out, top_dir))
}

fn ensure_safe_child_path(base: &Path, rel: &str) -> Result<PathBuf, String> {
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(format!("refusing absolute path {rel:?}"));
    }
    let mut target = base.to_path_buf();
    for comp in p.components() {
        match comp {
            Component::Normal(c) => target.push(c),
            Component::CurDir => {}
            _ => return Err(format!("refusing path traversal {rel:?}")),
        }
    }
    if !target.starts_with(base) || target == base {
        return Err(format!("refusing to write outside skill directory: {rel:?}"));
    }
    Ok(target)
}

fn extract_zip_skill_entry(
    data: &[u8],
    entry: &ZipSkillEntry<'_>,
    dst_dir: &Path,
    max_budget: usize,
) -> Result<usize, String> {
    if entry.files.len() > MAX_SKILL_FILES_PER_SKILL {
        return Err(format!(
            "skill {:?} exceeds {MAX_SKILL_FILES_PER_SKILL} file limit",
            entry.disc.name
        ));
    }
    let limit = max_budget.min(MAX_SKILL_UNPACKED_BYTES);
    std::fs::create_dir_all(dst_dir).map_err(|e| e.to_string())?;
    let mut total = 0usize;
    for (meta, rel_full) in &entry.files {
        let rel = if !entry.prefix.is_empty() {
            rel_full.strip_prefix(&entry.prefix).unwrap_or(rel_full)
        } else {
            rel_full.as_str()
        };
        let rel = clean_posix_path(rel);
        if rel.is_empty()
            || rel == "."
            || rel.starts_with("..")
            || rel == SKILL_ORIGIN_FILE_NAME
            || rel.starts_with(&format!("{SKILL_ORIGIN_FILE_NAME}/"))
        {
            continue;
        }
        let target = ensure_safe_child_path(dst_dir, &rel)?;
        if let Some(p) = target.parent() {
            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let remaining = limit.saturating_sub(total);
        let bytes = read_zip_entry_bytes(data, meta, remaining)?;
        total += bytes.len();
        if total > limit {
            return Err(format!(
                "skill {:?} exceeds unpacked size limit",
                entry.disc.name
            ));
        }
        std::fs::write(&target, &bytes).map_err(|e| e.to_string())?;
    }
    Ok(total)
}

fn matches_selection(disc: &DiscoveredSkill, selected: &HashSet<String>) -> bool {
    if selected.is_empty() {
        return true;
    }
    let base = disc
        .subpath
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    selected.contains(&disc.subpath)
        || selected.contains(&disc.name)
        || selected.contains(&disc.name.to_ascii_lowercase())
        || (!base.is_empty() && base != "." && selected.contains(&base))
}

pub fn preview_zip_skills(zip_bytes: &[u8]) -> Result<Vec<DiscoveredSkill>, String> {
    if zip_bytes.len() > MAX_SKILL_ZIP_BYTES {
        return Err(format!(
            "ZIP archive exceeds {} MiB limit",
            MAX_SKILL_ZIP_BYTES >> 20
        ));
    }
    let entries = parse_zip_directory(zip_bytes)?;
    let (found, _) = scan_zip_for_skills(zip_bytes, &entries, "")?;
    Ok(found.into_iter().map(|e| e.disc).collect())
}

pub fn install_skills_from_zip(
    zip_bytes: &[u8],
    origin: SkillOrigin,
    selected: &[String],
    target_agents: &[String],
    overwrite: bool,
) -> Result<SkillInstallResult, String> {
    if zip_bytes.len() > MAX_SKILL_ZIP_BYTES {
        return Err(format!(
            "ZIP archive exceeds {} MiB limit",
            MAX_SKILL_ZIP_BYTES >> 20
        ));
    }
    let raw_entries = parse_zip_directory(zip_bytes)?;
    let (entries, _) = scan_zip_for_skills(zip_bytes, &raw_entries, &origin.subpath)?;
    let mut sel = HashSet::new();
    for s in selected {
        sel.insert(s.trim().to_string());
        sel.insert(s.trim().to_ascii_lowercase());
    }
    let lw_dir = lapwing_skills_dir();
    std::fs::create_dir_all(&lw_dir).map_err(|e| e.to_string())?;
    let mut res = SkillInstallResult::default();
    let mut agent_errors = BTreeMap::new();
    let mut cumulative = 0usize;
    let now = now_unix();

    for e in entries {
        if !matches_selection(&e.disc, &sel) {
            continue;
        }
        if e.disc.name.eq_ignore_ascii_case(BUILTIN_MULTIMODAL_SKILL_NAME) {
            return Err(format!(
                "cannot overwrite protected built-in skill {BUILTIN_MULTIMODAL_SKILL_NAME:?}"
            ));
        }
        let dst = lw_dir.join(&e.disc.name);
        if std::fs::symlink_metadata(&dst).is_ok() && !overwrite {
            res.skipped.push(e.disc.name);
            continue;
        }
        let remaining = MAX_TOTAL_ZIP_UNPACKED_BYTES.saturating_sub(cumulative);
        if remaining == 0 {
            return Err(format!(
                "ZIP archive exceeds cumulative {} MiB unpacked limit",
                MAX_TOTAL_ZIP_UNPACKED_BYTES >> 20
            ));
        }
        let tmp = lw_dir.join(format!("{}.tmp-{}", e.disc.name, now_nanos()));
        let written = match extract_zip_skill_entry(zip_bytes, &e, &tmp, remaining) {
            Ok(w) => w,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&tmp);
                return Err(err);
            }
        };
        cumulative += written;
        let mut item_origin = origin.clone();
        item_origin.subpath = e.disc.subpath.clone();
        if item_origin.installed_at == 0 {
            item_origin.installed_at = now;
        }
        item_origin.updated_at = now;
        if let Err(err) = write_skill_origin(&tmp, &item_origin) {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(format!("failed to write skill origin metadata: {err}"));
        }
        {
            let _g = skill_lock().lock().unwrap_or_else(|e| e.into_inner());
            if std::fs::symlink_metadata(&dst).is_ok() {
                if !overwrite {
                    let _ = std::fs::remove_dir_all(&tmp);
                    res.skipped.push(e.disc.name);
                    continue;
                }
                if let Err(err) = backup_skill_to_archive(&dst, &format!("lapwing-{}", e.disc.name)) {
                    let _ = std::fs::remove_dir_all(&tmp);
                    return Err(err);
                }
            }
            if let Err(err) = std::fs::rename(&tmp, &dst) {
                let _ = std::fs::remove_dir_all(&tmp);
                return Err(err.to_string());
            }
        }
        res.installed.push(e.disc.name.clone());
        for aid in target_agents {
            if skills_dir(aid).is_none() {
                continue;
            }
            if let Err(err) = enable_skill(&e.disc.name, aid) {
                agent_errors.insert(format!("{}:{aid}", e.disc.name), err.status_and_msg().1);
            }
        }
    }
    if !agent_errors.is_empty() {
        res.agent_errors = Some(agent_errors);
    }
    Ok(res)
}

fn count_files_bounded(dir: &Path, walked: &mut usize) -> usize {
    let mut count = 0usize;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for ent in entries.flatten() {
        *walked += 1;
        if *walked > 5000 {
            break;
        }
        let name = ent.file_name().to_string_lossy().into_owned();
        let Ok(meta) = ent.metadata() else {
            continue;
        };
        if meta.is_dir() {
            if name == ".git" || name == "node_modules" {
                continue;
            }
            count += count_files_bounded(&ent.path(), walked);
        } else if meta.is_file() {
            count += 1;
        }
    }
    count
}

pub fn preview_local_skills(local_path: &str) -> Result<Vec<DiscoveredSkill>, String> {
    let clean = mcp::expand_user_home(local_path);
    if clean.as_os_str().is_empty() || !clean.is_dir() {
        return Err(format!("local directory {local_path:?} not found"));
    }
    let installed = existing_installed_set();
    let mut dirs: Vec<String> = Vec::new();
    if clean.join("SKILL.md").is_file() {
        dirs.push(String::new());
    } else if let Ok(entries) = std::fs::read_dir(&clean) {
        for ent in entries.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let p = ent.path();
            if p.is_dir() && p.join("SKILL.md").is_file() {
                dirs.push(name);
            }
        }
    }
    if dirs.is_empty() {
        return Err("no SKILL.md found in the selected folder".into());
    }
    dirs.sort();
    let mut out = Vec::with_capacity(dirs.len());
    for sub in dirs {
        let full = if sub.is_empty() {
            clean.clone()
        } else {
            clean.join(&sub)
        };
        let fallback = if sub.is_empty() {
            clean
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("skill")
                .to_string()
        } else {
            sub.clone()
        };
        let md = std::fs::read(full.join("SKILL.md")).unwrap_or_default();
        let (fm_name, fm_desc) = parse_skill_frontmatter(&md);
        let name = normalize_skill_name(&fm_name, &fallback);
        if name.is_empty() {
            continue;
        }
        let mut walked = 0usize;
        let file_count = count_files_bounded(&full, &mut walked);
        out.push(DiscoveredSkill {
            already_installed: installed.contains(&name.to_ascii_lowercase()),
            name,
            description: fm_desc,
            subpath: sub,
            file_count,
        });
    }
    Ok(out)
}

pub fn install_skills_from_local(
    local_path: &str,
    selected: &[String],
    target_agents: &[String],
    overwrite: bool,
) -> Result<SkillInstallResult, String> {
    let clean = mcp::expand_user_home(local_path);
    let discovered = preview_local_skills(local_path)?;
    let mut sel = HashSet::new();
    for s in selected {
        sel.insert(s.trim().to_string());
        sel.insert(s.trim().to_ascii_lowercase());
    }
    let lw_dir = lapwing_skills_dir();
    std::fs::create_dir_all(&lw_dir).map_err(|e| e.to_string())?;
    let mut res = SkillInstallResult::default();
    let mut agent_errors = BTreeMap::new();
    let now = now_unix();

    for d in discovered {
        if !matches_selection(&d, &sel) {
            continue;
        }
        if d.name.eq_ignore_ascii_case(BUILTIN_MULTIMODAL_SKILL_NAME) {
            return Err(format!(
                "cannot overwrite protected built-in skill {BUILTIN_MULTIMODAL_SKILL_NAME:?}"
            ));
        }
        let src = if d.subpath.is_empty() {
            clean.clone()
        } else {
            clean.join(&d.subpath)
        };
        let dst = lw_dir.join(&d.name);
        if std::fs::symlink_metadata(&dst).is_ok() && !overwrite {
            res.skipped.push(d.name);
            continue;
        }
        let tmp = lw_dir.join(format!("{}.tmp-{}", d.name, now_nanos()));
        if let Err(err) = copy_skill_dir(&src, &tmp) {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(err);
        }
        if let Err(err) = write_skill_origin(
            &tmp,
            &SkillOrigin {
                origin_type: "local".into(),
                local_path: src.to_string_lossy().into_owned(),
                installed_at: now,
                updated_at: now,
                ..Default::default()
            },
        ) {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(format!("failed to write skill origin metadata: {err}"));
        }
        {
            let _g = skill_lock().lock().unwrap_or_else(|e| e.into_inner());
            if std::fs::symlink_metadata(&dst).is_ok() {
                if !overwrite {
                    let _ = std::fs::remove_dir_all(&tmp);
                    res.skipped.push(d.name);
                    continue;
                }
                if let Err(err) = backup_skill_to_archive(&dst, &format!("lapwing-{}", d.name)) {
                    let _ = std::fs::remove_dir_all(&tmp);
                    return Err(err);
                }
            }
            if let Err(err) = std::fs::rename(&tmp, &dst) {
                let _ = std::fs::remove_dir_all(&tmp);
                return Err(err.to_string());
            }
        }
        res.installed.push(d.name.clone());
        for aid in target_agents {
            if skills_dir(aid).is_none() {
                continue;
            }
            if let Err(err) = enable_skill(&d.name, aid) {
                agent_errors.insert(format!("{}:{aid}", d.name), err.status_and_msg().1);
            }
        }
    }
    if !agent_errors.is_empty() {
        res.agent_errors = Some(agent_errors);
    }
    Ok(res)
}

pub fn uninstall_lapwing_skill(name: &str) -> Result<(), String> {
    if !is_valid_skill_name(name) {
        return Err(format!("invalid skill name {name:?}"));
    }
    if name.eq_ignore_ascii_case(BUILTIN_MULTIMODAL_SKILL_NAME) {
        return Err(format!(
            "built-in skill {BUILTIN_MULTIMODAL_SKILL_NAME:?} cannot be uninstalled; toggle it off per agent instead"
        ));
    }
    let dst = lapwing_skills_dir().join(name);
    if !dst.exists() {
        return Err(format!("Lapwing-managed skill {name:?} not found"));
    }
    let dst_real = std::fs::canonicalize(&dst).ok();
    let _g = skill_lock().lock().unwrap_or_else(|e| e.into_inner());
    for &aid in supported_skill_agents() {
        let Some(dir) = skills_dir(aid) else { continue };
        let link = dir.join(name);
        let Ok(meta) = std::fs::symlink_metadata(&link) else {
            continue;
        };
        if !meta.file_type().is_symlink() {
            continue;
        }
        if let (Ok(r), Some(ref dr)) = (std::fs::canonicalize(&link), &dst_real) {
            if &r == dr {
                let _ = remove_symlink(&link);
            }
        }
    }
    backup_skill_to_archive(&dst, &format!("lapwing-uninstall-{name}"))
}

// ---------------------------------------------------------------------------
// Minimal multipart/form-data parser for ZIP uploads
// ---------------------------------------------------------------------------

struct MultipartData {
    file: Option<Vec<u8>>,
    fields: HashMap<String, String>,
}

fn parse_multipart(headers: &HeaderMap, body: &[u8]) -> Result<MultipartData, String> {
    if body.len() > MAX_UPLOAD_MULTIPART_BYTES {
        return Err(format!(
            "ZIP archive exceeds {} MiB limit",
            MAX_SKILL_ZIP_BYTES >> 20
        ));
    }
    let ct = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let boundary = ct
        .split(';')
        .map(str::trim)
        .find_map(|p| {
            let lower = p.to_ascii_lowercase();
            if lower.starts_with("boundary=") {
                Some(p[9..].trim().trim_matches('"').to_string())
            } else {
                None
            }
        })
        .ok_or_else(|| "invalid multipart upload: missing boundary".to_string())?;
    if boundary.is_empty() {
        return Err("invalid multipart upload: empty boundary".into());
    }
    let delim = format!("--{boundary}").into_bytes();
    let mut file_bytes = None;
    let mut fields = HashMap::new();

    let mut pos = 0usize;
    while let Some(rel) = find_bytes(&body[pos..], &delim) {
        let part_start = pos + rel + delim.len();
        if body[part_start..].starts_with(b"--") {
            break;
        }
        let content_start = if body[part_start..].starts_with(b"\r\n") {
            part_start + 2
        } else if body[part_start..].starts_with(b"\n") {
            part_start + 1
        } else {
            pos = part_start;
            continue;
        };
        let Some(next_rel) = find_bytes(&body[content_start..], &delim) else {
            break;
        };
        let mut part_end = content_start + next_rel;
        if part_end >= 2 && &body[part_end - 2..part_end] == b"\r\n" {
            part_end -= 2;
        } else if part_end >= 1 && body[part_end - 1] == b'\n' {
            part_end -= 1;
        }
        let part = &body[content_start..part_end];
        let (hdr_end, sep_len) = if let Some(i) = find_bytes(part, b"\r\n\r\n") {
            (i, 4)
        } else if let Some(i) = find_bytes(part, b"\n\n") {
            (i, 2)
        } else {
            pos = content_start + next_rel;
            continue;
        };
        let hdr_str = String::from_utf8_lossy(&part[..hdr_end]);
        let payload = &part[hdr_end + sep_len..];
        let mut field_name = String::new();
        for line in hdr_str.lines() {
            if line.to_ascii_lowercase().starts_with("content-disposition:") {
                for seg in line.split(';').map(str::trim) {
                    if let Some(rest) = seg.strip_prefix("name=") {
                        field_name = rest.trim().trim_matches('"').to_string();
                    }
                }
            }
        }
        if field_name == "file" {
            if payload.len() > MAX_SKILL_ZIP_BYTES {
                return Err(format!(
                    "ZIP archive exceeds {} MiB limit",
                    MAX_SKILL_ZIP_BYTES >> 20
                ));
            }
            file_bytes = Some(payload.to_vec());
        } else if !field_name.is_empty() {
            fields.insert(field_name, String::from_utf8_lossy(payload).trim().to_string());
        }
        pos = content_start + next_rel;
    }
    Ok(MultipartData {
        file: file_bytes,
        fields,
    })
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn decode_json<T: for<'de> Deserialize<'de>>(body: &Bytes) -> Result<T, Response> {
    if body.len() > MAX_ADMIN_JSON_BYTES {
        return Err(json_error(400, "request body too large"));
    }
    serde_json::from_slice(body).map_err(|e| json_error(400, &format!("Invalid JSON: {e}")))
}

fn canonical_gateway_base_url(state: &ApiState) -> (String, bool) {
    let base = format!("http://127.0.0.1:{}", state.port_str());
    let has_key = !state.master_key().trim().is_empty();
    (base, has_key)
}

// ---------------------------------------------------------------------------
// HTTP Handlers (/api/skills*)
// ---------------------------------------------------------------------------

/// Handles GET `/api/skills`.
pub async fn handle_api_skills(State(state): State<ApiState>, method: Method) -> Response {
    if method != Method::GET {
        return json_error(405, "Method Not Allowed");
    }
    let (base_url, has_api_key) = canonical_gateway_base_url(&state);
    let (agents, skills) = scan_skills_with_builtin(&base_url, has_api_key);
    Json(json!({
        "agents": agents,
        "skills": skills,
        "builtin_skill_name": BUILTIN_MULTIMODAL_SKILL_NAME,
        "builtin_skill_content": render_builtin_multimodal_skill_md(&base_url, has_api_key),
    }))
    .into_response()
}

/// Handles POST `/api/skills/toggle`.
pub async fn handle_api_skills_toggle(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    #[derive(Deserialize)]
    struct Req {
        name: String,
        agent_id: String,
        enabled: bool,
        #[serde(default)]
        confirm: bool,
    }
    let req: Req = match decode_json(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    if skills_dir(&req.agent_id).is_none() {
        return json_error(400, &format!("unsupported agent {:?}", req.agent_id));
    }
    let res = if req.enabled {
        if req.name == BUILTIN_MULTIMODAL_SKILL_NAME {
            let (base_url, has_api_key) = canonical_gateway_base_url(&state);
            if let Err(e) = ensure_builtin_multimodal_skill(&base_url, has_api_key) {
                return json_error(500, &e);
            }
        }
        enable_skill(&req.name, &req.agent_id)
    } else {
        disable_skill(&req.name, &req.agent_id, req.confirm)
    };
    match res {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => {
            let (code, msg) = e.status_and_msg();
            json_error(code, &msg)
        }
    }
}

/// Handles POST `/api/skills/relink`.
pub async fn handle_api_skills_relink(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    #[derive(Deserialize)]
    struct Req {
        name: String,
        agent_id: String,
    }
    let req: Req = match decode_json(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    if skills_dir(&req.agent_id).is_none() {
        return json_error(400, &format!("unsupported agent {:?}", req.agent_id));
    }
    if req.name == BUILTIN_MULTIMODAL_SKILL_NAME {
        let (base_url, has_api_key) = canonical_gateway_base_url(&state);
        if let Err(e) = ensure_builtin_multimodal_skill(&base_url, has_api_key) {
            return json_error(500, &e);
        }
    }
    match relink_skill(&req.name, &req.agent_id) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => {
            let (_, msg) = e.status_and_msg();
            json_error(400, &msg)
        }
    }
}

/// Handles GET `/api/skills/search`.
pub async fn handle_api_skills_search(
    method: Method,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if method != Method::GET {
        return json_error(405, "Method Not Allowed");
    }
    let query = q.get("q").map(|s| s.as_str()).unwrap_or("");
    let limit = q
        .get("limit")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(20);
    match search_skills_registry(query, limit).await {
        Ok(skills) => Json(json!({ "skills": skills })).into_response(),
        Err(e) => json_error(502, &e),
    }
}

/// Handles POST `/api/skills/preview` (JSON github/local or multipart ZIP).
pub async fn handle_api_skills_preview(
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    let is_multipart = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_ascii_lowercase().starts_with("multipart/form-data"))
        .unwrap_or(false);
    if is_multipart {
        let mp = match parse_multipart(&headers, &body) {
            Ok(m) => m,
            Err(e) => return json_error(400, &e),
        };
        let Some(zip_bytes) = mp.file else {
            return json_error(400, "missing ZIP file field \"file\"");
        };
        return match preview_zip_skills(&zip_bytes) {
            Ok(skills) => Json(json!({ "source_type": "zip", "skills": skills })).into_response(),
            Err(e) => json_error(400, &e),
        };
    }

    #[derive(Deserialize)]
    struct Req {
        #[serde(default)]
        source_type: String,
        #[serde(default)]
        input: String,
    }
    let req: Req = match decode_json(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    match req.source_type.trim().to_ascii_lowercase().as_str() {
        "github" | "" => {
            let (repo, ref_name, subpath) = match parse_github_source(&req.input) {
                Ok(t) => t,
                Err(e) => return json_error(400, &e),
            };
            let zip_bytes = match fetch_github_zipball(&repo, &ref_name).await {
                Ok(b) => b,
                Err(e) => return json_error(400, &e),
            };
            let entries = match parse_zip_directory(&zip_bytes) {
                Ok(e) => e,
                Err(e) => return json_error(400, &e),
            };
            let (found, _) = match scan_zip_for_skills(&zip_bytes, &entries, &subpath) {
                Ok(x) => x,
                Err(e) => return json_error(400, &e),
            };
            let skills: Vec<DiscoveredSkill> = found.into_iter().map(|e| e.disc).collect();
            Json(json!({
                "source_type": "github",
                "repo": repo,
                "ref": ref_name,
                "skills": skills,
            }))
            .into_response()
        }
        "local" => match preview_local_skills(&req.input) {
            Ok(skills) => Json(json!({ "source_type": "local", "skills": skills })).into_response(),
            Err(e) => json_error(400, &e),
        },
        _ => json_error(400, "unsupported source_type (expected github, local, or multipart zip)"),
    }
}

/// Handles POST `/api/skills/install` (JSON github/local or multipart ZIP).
pub async fn handle_api_skills_install(
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    let is_multipart = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_ascii_lowercase().starts_with("multipart/form-data"))
        .unwrap_or(false);
    if is_multipart {
        let mp = match parse_multipart(&headers, &body) {
            Ok(m) => m,
            Err(e) => return json_error(400, &e),
        };
        let Some(zip_bytes) = mp.file else {
            return json_error(400, "missing ZIP file field \"file\"");
        };
        let selected: Vec<String> = match mp.fields.get("selected").filter(|s| !s.is_empty()) {
            Some(raw) => match serde_json::from_str(raw) {
                Ok(v) => v,
                Err(_) => return json_error(400, "invalid selected JSON array"),
            },
            None => Vec::new(),
        };
        let agents: Vec<String> = match mp.fields.get("agents").filter(|s| !s.is_empty()) {
            Some(raw) => match serde_json::from_str(raw) {
                Ok(v) => v,
                Err(_) => return json_error(400, "invalid agents JSON array"),
            },
            None => Vec::new(),
        };
        let overwrite = mp
            .fields
            .get("overwrite")
            .map(|s| s.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let origin = SkillOrigin {
            origin_type: "zip".into(),
            ..Default::default()
        };
        return match install_skills_from_zip(&zip_bytes, origin, &selected, &agents, overwrite) {
            Ok(res) => Json(json!({
                "ok": true,
                "installed": res.installed,
                "skipped": res.skipped,
                "agent_errors": res.agent_errors,
            }))
            .into_response(),
            Err(e) => json_error(400, &e),
        };
    }

    #[derive(Deserialize)]
    struct Req {
        #[serde(default)]
        source_type: String,
        #[serde(default)]
        input: String,
        #[serde(default)]
        selected: Vec<String>,
        #[serde(default)]
        agents: Vec<String>,
        #[serde(default)]
        overwrite: bool,
    }
    let req: Req = match decode_json(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let res = match req.source_type.trim().to_ascii_lowercase().as_str() {
        "github" | "" => {
            let (repo, ref_name, subpath) = match parse_github_source(&req.input) {
                Ok(t) => t,
                Err(e) => return json_error(400, &e),
            };
            let zip_bytes = match fetch_github_zipball(&repo, &ref_name).await {
                Ok(b) => b,
                Err(e) => return json_error(400, &e),
            };
            let origin = SkillOrigin {
                origin_type: "github".into(),
                repo,
                r#ref: ref_name,
                subpath,
                ..Default::default()
            };
            install_skills_from_zip(&zip_bytes, origin, &req.selected, &req.agents, req.overwrite)
        }
        "local" => {
            install_skills_from_local(&req.input, &req.selected, &req.agents, req.overwrite)
        }
        _ => return json_error(400, "unsupported source_type"),
    };
    match res {
        Ok(r) => Json(json!({
            "ok": true,
            "installed": r.installed,
            "skipped": r.skipped,
            "agent_errors": r.agent_errors,
        }))
        .into_response(),
        Err(e) => json_error(400, &e),
    }
}

/// Handles POST `/api/skills/update`.
pub async fn handle_api_skills_update(method: Method, body: Bytes) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    #[derive(Deserialize)]
    struct Req {
        name: String,
    }
    let req: Req = match decode_json(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    if !is_valid_skill_name(&req.name) {
        return json_error(400, &format!("invalid skill name {:?}", req.name));
    }
    let dst = lapwing_skills_dir().join(&req.name);
    let Some(mut origin) = read_skill_origin(&dst) else {
        return json_error(
            400,
            &format!(
                "skill {:?} was not installed from GitHub and cannot be auto-updated",
                req.name
            ),
        );
    };
    if origin.origin_type != "github" || origin.repo.is_empty() {
        return json_error(
            400,
            &format!(
                "skill {:?} was not installed from GitHub and cannot be auto-updated",
                req.name
            ),
        );
    }
    let zip_bytes = match fetch_github_zipball(&origin.repo, &origin.r#ref).await {
        Ok(b) => b,
        Err(e) => return json_error(400, &e),
    };
    let raw_entries = match parse_zip_directory(&zip_bytes) {
        Ok(e) => e,
        Err(e) => return json_error(400, &e),
    };
    let (entries, _) = match scan_zip_for_skills(&zip_bytes, &raw_entries, &origin.subpath) {
        Ok(x) => x,
        Err(e) => return json_error(400, &e),
    };
    let chosen = entries
        .iter()
        .find(|e| {
            e.disc.subpath == origin.subpath || e.disc.name.eq_ignore_ascii_case(&req.name)
        })
        .or_else(|| if entries.len() == 1 { entries.first() } else { None });
    let Some(chosen) = chosen else {
        return json_error(
            400,
            &format!("skill {:?} no longer found in {}", req.name, origin.repo),
        );
    };
    let tmp = lapwing_skills_dir().join(format!("{}.upd-{}", req.name, now_nanos()));
    if let Err(e) = extract_zip_skill_entry(&zip_bytes, chosen, &tmp, MAX_SKILL_UNPACKED_BYTES) {
        let _ = std::fs::remove_dir_all(&tmp);
        return json_error(400, &e);
    }
    origin.updated_at = now_unix();
    if let Err(e) = write_skill_origin(&tmp, &origin) {
        let _ = std::fs::remove_dir_all(&tmp);
        return json_error(400, &format!("failed to write skill origin metadata: {e}"));
    }
    let res = (|| -> Result<(), String> {
        let _g = skill_lock().lock().unwrap_or_else(|e| e.into_inner());
        backup_skill_to_archive(&dst, &format!("lapwing-update-{}", req.name))?;
        std::fs::rename(&tmp, &dst).map_err(|e| e.to_string())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_dir_all(&tmp);
        return json_error(400, &e);
    }
    Json(json!({ "ok": true, "name": req.name })).into_response()
}

/// Handles POST `/api/skills/uninstall`.
pub async fn handle_api_skills_uninstall(method: Method, body: Bytes) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    #[derive(Deserialize)]
    struct Req {
        name: String,
    }
    let req: Req = match decode_json(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    match uninstall_lapwing_skill(&req.name) {
        Ok(()) => Json(json!({ "ok": true, "name": req.name })).into_response(),
        Err(e) => json_error(400, &e),
    }
}

// ---------------------------------------------------------------------------
// Tests (isolated temp dirs; never touch real user configs or live network)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "lapwing-skills-test-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn build_stored_zip(files: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data, ext_attr) in files {
            let local_off = out.len() as u32;
            let nb = name.as_bytes();
            // Local file header
            out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            out.extend_from_slice(&20u16.to_le_bytes()); // version
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // method = STORED
            out.extend_from_slice(&0u16.to_le_bytes()); // time
            out.extend_from_slice(&0u16.to_le_bytes()); // date
            out.extend_from_slice(&0u32.to_le_bytes()); // crc (unchecked in reader)
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(nb);
            out.extend_from_slice(data);

            // Central directory entry
            cd.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            cd.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes()); // unix
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // STORED
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // extra
            cd.extend_from_slice(&0u16.to_le_bytes()); // comment
            cd.extend_from_slice(&0u16.to_le_bytes()); // disk
            cd.extend_from_slice(&0u16.to_le_bytes()); // int attr
            cd.extend_from_slice(&ext_attr.to_le_bytes());
            cd.extend_from_slice(&local_off.to_le_bytes());
            cd.extend_from_slice(nb);
        }
        let cd_off = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        // EOCD
        out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn github_source_parsing_and_validation() {
        let (r, rf, sub) = parse_github_source("owner/repo@main/skills/foo").unwrap();
        assert_eq!(r, "owner/repo");
        assert_eq!(rf, "main");
        assert_eq!(sub, "skills/foo");

        let (r2, rf2, sub2) =
            parse_github_source("https://github.com/acme/tools/blob/v1/my-skill/SKILL.md").unwrap();
        assert_eq!(r2, "acme/tools");
        assert_eq!(rf2, "v1");
        assert_eq!(sub2, "my-skill");

        assert!(parse_github_source("https://evil.com/acme/tools").is_err());
        assert!(parse_github_source("open.feishu.cn/doc").is_err());
        assert!(!is_valid_skill_name("../escape"));
        assert!(!is_valid_skill_name(".hidden"));
        assert!(is_valid_skill_name("my-skill_1"));
    }

    #[test]
    fn zip_traversal_and_symlink_rejection() {
        let bad = build_stored_zip(&[("../../evil.txt", b"boom", 0o100644u32 << 16)]);
        assert!(preview_zip_skills(&bad).is_err());

        let md = b"---\nname: safe-skill\ndescription: A safe skill\n---\n# Hi\n";
        let with_sym = build_stored_zip(&[
            ("repo-main/safe-skill/SKILL.md", md, 0o100644u32 << 16),
            ("repo-main/safe-skill/link", b"/etc/passwd", 0o120777u32 << 16),
        ]);
        let found = preview_zip_skills(&with_sym).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "safe-skill");
        assert_eq!(found[0].file_count, 1, "symlink must be skipped");
    }

    #[test]
    fn builtin_install_toggle_relink_uninstall_isolated() {
        let _eg = crate::mcp::test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let root = temp_dir("lifecycle");
        let prev_home = std::env::var("HOME").ok();
        let prev_userprofile = std::env::var("USERPROFILE").ok();
        let prev_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        let prev_gw_home = std::env::var("GATEWAY_HOME").ok();
        let prev_data = std::env::var("GATEWAY_DATA_DIR").ok();
        let prev_codex = std::env::var("CODEX_HOME").ok();
        std::env::set_var("HOME", &root);
        std::env::set_var("USERPROFILE", &root);
        std::env::set_var("XDG_CONFIG_HOME", root.join(".config"));
        std::env::remove_var("GATEWAY_HOME");
        std::env::set_var("GATEWAY_DATA_DIR", root.join(".lapwing"));
        std::env::remove_var("CODEX_HOME");

        // Built-in skill pinned first without mutating disk.
        let (_, list) = scan_skills_with_builtin("http://127.0.0.1:8399", true);
        assert_eq!(list[0].name, BUILTIN_MULTIMODAL_SKILL_NAME);
        assert!(list[0].builtin);
        let md_text = render_builtin_multimodal_skill_md("http://127.0.0.1:8399", true);
        assert!(md_text.contains("$LAPWING_API_KEY"));
        assert!(!lapwing_skills_dir().join(BUILTIN_MULTIMODAL_SKILL_NAME).exists());

        // Install from ZIP and link to codex.
        let md = b"---\nname: zip-demo\ndescription: Demo skill\n---\n# Demo\n";
        let zip = build_stored_zip(&[("top/zip-demo/SKILL.md", md, 0o100644u32 << 16)]);
        let res = install_skills_from_zip(
            &zip,
            SkillOrigin {
                origin_type: "zip".into(),
                ..Default::default()
            },
            &[],
            &["codex".into()],
            false,
        )
        .unwrap();
        assert_eq!(res.installed, vec!["zip-demo"]);
        assert!(skills_dir("codex").unwrap().join("zip-demo").exists());

        // Disable symlink removes it cleanly.
        disable_skill("zip-demo", "codex", false).unwrap();
        assert!(!skills_dir("codex").unwrap().join("zip-demo").exists());

        // Uninstall archives to skill-backups.
        uninstall_lapwing_skill("zip-demo").unwrap();
        assert!(!lapwing_skills_dir().join("zip-demo").exists());
        assert!(root.join(".lapwing/skill-backups").is_dir());

        // Cannot uninstall built-in.
        assert!(uninstall_lapwing_skill(BUILTIN_MULTIMODAL_SKILL_NAME).is_err());

        for (k, v) in [
            ("HOME", prev_home),
            ("USERPROFILE", prev_userprofile),
            ("XDG_CONFIG_HOME", prev_xdg),
            ("GATEWAY_HOME", prev_gw_home),
            ("GATEWAY_DATA_DIR", prev_data),
            ("CODEX_HOME", prev_codex),
        ] {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
